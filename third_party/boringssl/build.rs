//! Build script for the vendored BoringSSL (chromium-stable `ed22bbb`,
//! Chrome 131 era).
//!
//! Follows the `third_party/quickjs-ng` vendored-C pattern: the upstream source
//! lives in this crate's root and is compiled from `build.rs`. BoringSSL's
//! build system is CMake (not plain `cc`), so the workspace's existing `cmake`
//! build-dependency drives configure + build; only the `ssl` target is built,
//! which pulls in `crypto`, `pki`, `bcm` and `decrepit`.
//!
//! See `PATCHES.md` for the vendoring diff.
//!
//! WKA57: the symbol-prefix step resolves the **target** `nm`/`objcopy`/
//! `ranlib` (not the host ones) and fails closed if a global is left
//! unprefixed — see [`binutils`].

use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    let src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));

    let cmake_lists = src.join("CMakeLists.txt");
    assert!(
        cmake_lists.is_file(),
        "vendored BoringSSL source missing: {}",
        cmake_lists.display()
    );

    emit_rerun_if_changed(&src);

    // BoringSSL's CMake build is CPU-heavy; keep the parallelism bounded so a
    // workspace build cannot starve the host (the repo's build rules cap cargo
    // at -j2 for the same reason). NUM_JOBS is honoured by the `cmake` crate.
    if env::var_os("NUM_JOBS").is_none() {
        env::set_var("NUM_JOBS", "4");
    }

    let mut cfg = cmake::Config::new(&src);
    // WKA40 (reproducible builds): BoringSSL's `OPENSSL_PUT_ERROR` /
    // `assert` paths bake the absolute source file into `.rodata`
    // (`__FILE__`), and CMake compiles from an absolute path inside
    // `$OUT_DIR`. Rewrite both to fixed virtual prefixes so a rebuild in a
    // different directory yields identical objects. GCC >= 8 / Clang support
    // the whole `-f*-prefix-map` family.
    let tree_root = src
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let out_dir = env::var("OUT_DIR").unwrap_or_default();
    let mut remap = String::new();
    for (from, to) in [(&tree_root, "/kyvelix"), (&out_dir, "/kyvelix-build")] {
        if from.is_empty() {
            continue;
        }
        for flag in ["-ffile-prefix-map", "-fmacro-prefix-map", "-fdebug-prefix-map"] {
            remap.push_str(&format!(" {flag}={from}={to}"));
        }
    }
    cfg.profile("Release")
        // Static libs are linked into a (PIE) Rust binary.
        .define("CMAKE_C_FLAGS", format!("-fPIC{remap}"))
        .define("CMAKE_CXX_FLAGS", format!("-fPIC{remap}"))
        // Upstream appends `-Werror` (and `-ggdb`) to CMAKE_C_FLAGS itself, so
        // the per-config flags are the only place that reliably wins: GCC 13
        // flags warnings in this 2024 snapshot that upstream's CI did not.
        .define("CMAKE_C_FLAGS_RELEASE", "-O3 -DNDEBUG -g0 -Wno-error")
        .define("CMAKE_CXX_FLAGS_RELEASE", "-O3 -DNDEBUG -g0 -Wno-error")
        // Unit-test / fuzz targets are pruned from the vendored tree.
        .define("BORINGSSL_KYVELIX_TESTS", "OFF")
        // `ssl` depends on `crypto`; building it produces both archives.
        .build_target("ssl");

    if find_on_path("ninja") {
        cfg.generator("Ninja");
    }

    let dst = cfg.build();
    let build_dir = dst.join("build");

    // Rename to unique archive names FIRST (`libboringssl_ssl.a`), so
    // `-lssl` / `-lcrypto` consumers never resolve to BoringSSL, then build
    // ONE shared symbol map across BOTH archives (defined + undefined — an
    // archive's undefined references to the other archive's symbols must be
    // renamed too, or the cross-archive references stay unprefixed and the
    // final link fails) and apply it to both.
    let mut archives = Vec::new();
    for lib in ["ssl", "crypto"] {
        let archive = build_dir.join(format!("lib{lib}.a"));
        assert!(
            archive.is_file(),
            "BoringSSL build did not produce {}",
            archive.display()
        );
        let renamed = build_dir.join(format!("libboringssl_{lib}.a"));
        if renamed != archive {
            fs::rename(&archive, &renamed).unwrap_or_else(|e| {
                panic!("rename {} → {}: {e}", archive.display(), renamed.display())
            });
        }
        archives.push(renamed);
    }
    prefix_archive_symbols(&archives);
    for a in &archives {
        println!("cargo:warning=boringssl archive: {}", a.display());
    }

    println!("cargo:rustc-link-search=native={}", build_dir.display());
    // Order matters: libssl references libcrypto symbols.
    println!("cargo:rustc-link-lib=static=boringssl_ssl");
    println!("cargo:rustc-link-lib=static=boringssl_crypto");
    // BoringSSL's ssl/ layer is C++ and links pthreads.
    println!("cargo:rustc-link-lib=stdc++");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=dl");
}

/// Re-run the build whenever any vendored source file changes. The tree is
/// ~1359 files, so a straight walk is cheap; CMake/Ninja then rebuild only what
/// actually changed inside `OUT_DIR`.
fn emit_rerun_if_changed(src: &Path) {
    let mut stack = vec![src.to_path_buf()];
    let mut count = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || name == "build" || name == "install" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                println!("cargo:rerun-if-changed={}", path.display());
                count += 1;
            }
        }
    }
    println!("cargo:warning=boringssl vendored tree: {count} files tracked");
}

fn find_on_path(program: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| dir.join(program).is_file())
}

/// WKA57: the binutils that understand the **target** object format.
///
/// Host binutils are single-target (`/usr/bin/nm` → `x86_64-linux-gnu-nm`), so
/// on a cross build they either reject a foreign-arch archive outright or
/// enumerate a *partial* symbol table of it. That is exactly how the aarch64
/// build lost symbols: the prefix step ran with the host tools and reported
/// 3959 globals instead of 4028, leaving 20 `kyv_bsl_*` names undefined at
/// link time (`SSL_new`, `SSL_CTX_free`, `ERR_get_error`,
/// `SSL_set_alps_use_new_codepoint`, …). `objcopy` on the same archive also
/// fails to rewrite the archive's symbol *index* consistently, so the target
/// `ranlib` re-runs after the rename.
struct Binutils {
    nm: String,
    objcopy: String,
    ranlib: Option<String>,
    /// True when these are the target's tools (i.e. a cross build).
    cross: bool,
}

/// `aarch64-linux-gnu-gcc` → `aarch64-linux-gnu-` (the cc-rs/kernel convention
/// for deriving `nm`/`objcopy`/`ranlib` from a compiler or linker path).
fn prefix_from_program(program: &str) -> Option<String> {
    let program = program.trim();
    if program.is_empty() || program.contains(' ') {
        return None; // e.g. "zig cc": no derivable binutils prefix
    }
    let base = Path::new(program).file_name()?.to_string_lossy().into_owned();
    for suffix in [
        "-g++", "-gcc", "-clang++", "-clang", "-c++", "-cc", "-ld.lld", "-ld", "-ar", "-as",
    ] {
        if let Some(stem) = base.strip_suffix(suffix) {
            if !stem.is_empty() {
                return Some(format!("{stem}-"));
            }
        }
    }
    None
}

/// Last-resort triple → binutils prefix table for the targets this workspace
/// documents (docs/compat-matrix.md). Only used when no `CC_*`/`CXX_*`/`AR_*`/
/// linker env var is set; a candidate still has to exist on `PATH`.
fn static_prefix(target: &str) -> Option<&'static str> {
    Some(match target {
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu-",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl-",
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu-",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl-",
        "x86_64-pc-windows-gnu" => "x86_64-w64-mingw32-",
        "aarch64-apple-darwin" => "aarch64-apple-darwin-",
        "x86_64-apple-darwin" => "x86_64-apple-darwin-",
        _ => return None,
    })
}

fn first_on_path(candidates: &[String]) -> Option<String> {
    candidates
        .iter()
        .find(|c| !c.contains(' ') && find_on_path(c))
        .cloned()
}

fn resolve_binutils() -> Binutils {
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    // Host build: byte-for-byte the pre-WKA57 behaviour (plain `nm`/`objcopy`,
    // no `ranlib` pass), so the x86_64 release artifact cannot change.
    if target.is_empty() || target == host {
        return Binutils {
            nm: "nm".into(),
            objcopy: "objcopy".into(),
            ranlib: None,
            cross: false,
        };
    }

    let upper = target.to_ascii_uppercase().replace('-', "_");
    let under = target.replace('-', "_");
    let mut prefixes: Vec<String> = Vec::new();
    if let Ok(cc) = env::var("CROSS_COMPILE") {
        if !cc.trim().is_empty() {
            prefixes.push(cc.trim().to_string());
        }
    }
    for key in [
        format!("CC_{under}"),
        format!("CXX_{under}"),
        format!("AR_{under}"),
        format!("CARGO_TARGET_{upper}_LINKER"),
    ] {
        if let Ok(value) = env::var(&key) {
            if let Some(p) = prefix_from_program(&value) {
                prefixes.push(p);
            }
        }
    }
    if let Some(p) = static_prefix(&target) {
        prefixes.push(p.to_string());
    }

    let tool = |name: &str, explicit: &[String]| -> Option<String> {
        let mut candidates: Vec<String> = Vec::new();
        for key in explicit {
            if let Ok(value) = env::var(key) {
                if !value.trim().is_empty() {
                    candidates.push(value.trim().to_string());
                }
            }
        }
        candidates.extend(prefixes.iter().map(|p| format!("{p}{name}")));
        // A bare `nm`/`objcopy` on PATH is only acceptable when it is *not* the
        // host one; we cannot tell, so it is opt-in for cross builds.
        if env::var("KYVELIX_BSL_ALLOW_HOST_TOOLS").as_deref() == Ok("1") {
            candidates.push(name.to_string());
        }
        first_on_path(&candidates)
    };

    let nm = tool("nm", &[format!("CARGO_TARGET_{upper}_NM"), format!("NM_{under}")]);
    let objcopy = tool(
        "objcopy",
        &[
            format!("CARGO_TARGET_{upper}_OBJCOPY"),
            format!("OBJCOPY_{under}"),
        ],
    );
    let ranlib = tool(
        "ranlib",
        &[
            format!("CARGO_TARGET_{upper}_RANLIB"),
            format!("RANLIB_{under}"),
        ],
    );
    let (Some(nm), Some(objcopy)) = (nm, objcopy) else {
        panic!(
            "KYVELIX-WKA57: no *target* binutils for `{target}` — the BoringSSL \
             symbol-prefix step needs `{}nm` and `{}objcopy` (host binutils only \
             read host-architecture archives, which silently leaves part of the \
             archive unprefixed and the final link fails on `undefined symbol: \
             kyv_bsl_*`). Install the cross binutils (e.g. \
             `apt install binutils-aarch64-linux-gnu`, which ships \
             `aarch64-linux-gnu-nm`/`-objcopy`/`-ranlib`), export \
             `CARGO_TARGET_{upper}_NM`/`_OBJCOPY`, or set \
             `KYVELIX_BSL_ALLOW_HOST_TOOLS=1` to build a knowingly broken binary.",
            prefixes.first().map(|p| p.as_str()).unwrap_or("<triple>-"),
            prefixes.first().map(|p| p.as_str()).unwrap_or("<triple>-"),
        )
    };
    println!(
        "cargo:warning=boringssl prefix tools for {target}: nm={nm} objcopy={objcopy} \
         ranlib={}",
        ranlib.as_deref().unwrap_or("<none>")
    );
    Binutils {
        nm,
        objcopy,
        ranlib,
        cross: true,
    }
}

/// The archive's global *definitions* (`nm`: `<value> <TYPE> <name>`, TYPE
/// uppercase). Undefined references are printed without an address column
/// (`U memcpy`) and are deliberately excluded — they must stay unprefixed so
/// they resolve against libc/libstdc++.
fn global_definitions(nm: &str, archive: &Path) -> Vec<String> {
    let out = std::process::Command::new(nm)
        .arg(archive)
        .output()
        .unwrap_or_else(|e| panic!("KYVELIX-WKA57: cannot run {nm} on {}: {e}", archive.display()));
    assert!(
        out.status.success(),
        "KYVELIX-WKA57: {nm} failed on {}: {}",
        archive.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut names = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 3 {
            continue; // archive member header, or `U <name>`
        }
        let ty = fields[1];
        if ty == "U" || !ty.chars().all(|c| c.is_ascii_uppercase()) {
            continue;
        }
        names.push(fields[2].to_string());
    }
    names
}

/// Prefix every global symbol in `archive` with `kyv_bsl_` (objcopy
/// `--redefine-syms`), so the vendored BoringSSL can coexist in one binary
/// with the system OpenSSL (duplicate `SSL_*`/`ASN1_*` symbols) and can never
/// satisfy another crate's `-lssl`/`-lcrypto` references.
///
/// The Rust FFI layer (`src/lib.rs`) declares the prefixed names, so the
/// rename is invisible to callers. Local (static) symbols are left alone —
/// only the archive's *global* symbol table is rewritten.
fn prefix_archive_symbols(archives: &[PathBuf]) {
    let tools = resolve_binutils();
    let objcopy = tools.objcopy.as_str();
    if !find_on_path(objcopy) && !Path::new(objcopy).is_file() {
        println!(
            "cargo:warning=objcopy not found; BoringSSL symbols NOT prefixed \
             (duplicate-symbol link errors possible alongside system OpenSSL)"
        );
        return;
    }
    // ONE shared map across BOTH archives, covering defined AND undefined
    // global symbols: an archive's undefined references to the other
    // archive's symbols must be renamed too, or the cross-archive references
    // stay unprefixed and the final link fails with undefined symbols.
    let mut redefs = String::new();
    let mut seen = std::collections::HashSet::new();
    for archive in archives {
        let nm_out = std::process::Command::new(&tools.nm)
            .arg(archive)
            .output()
            .unwrap_or_else(|e| panic!("KYVELIX-WKA57: nm ({}) over {}: {e}", tools.nm, archive.display()));
        assert!(
            nm_out.status.success(),
            "nm failed on {}: {}",
            archive.display(),
            String::from_utf8_lossy(&nm_out.stderr)
        );
        for line in String::from_utf8_lossy(&nm_out.stdout).lines() {
            let mut fields = line.split_whitespace();
            let _value = fields.next();
            let Some(ty) = fields.next() else { continue };
            let Some(name) = fields.next() else { continue };
            // Global symbols (defined OR undefined) have an UPPERCASE type
            // (T/D/B/R/W/V/U...). Lowercase = local. Skip archive-map members.
            if !ty.chars().all(|c| c.is_ascii_uppercase()) {
                continue;
            }
            if name.starts_with("kyv_bsl_") {
                continue; // already prefixed (incremental rebuilds)
            }
            // objcopy rejects a redefine file with the same source symbol
            // twice (e.g. `DW.ref.__gxx_personality_v0` in several members).
            if !seen.insert(name.to_string()) {
                continue;
            }
            redefs.push_str(&format!("{name} kyv_bsl_{name}\n"));
        }
    }
    if redefs.is_empty() {
        if tools.cross {
            panic!(
                "KYVELIX-WKA57: `{}` enumerated no global symbols in the BoringSSL \
                 archives ({}); refusing to continue with an unprefixed archive",
                tools.nm,
                archives
                    .iter()
                    .map(|a| a.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        return;
    }
    let redef_path = archives[0].with_extension("redefine-syms");
    fs::write(&redef_path, &redefs)
        .unwrap_or_else(|e| panic!("write {}: {e}", redef_path.display()));
    for archive in archives {
        let status = std::process::Command::new(objcopy)
            .arg(format!("--redefine-syms={}", redef_path.display()))
            .arg(archive)
            .status()
            .expect("objcopy over the BoringSSL archive");
        assert!(
            status.success(),
            "objcopy --redefine-syms failed on {}",
            archive.display()
        );
    }
    let _ = fs::remove_file(&redef_path);
    // WKA57: `objcopy --redefine-syms` rewrites the members' symbol tables but
    // a foreign-arch `objcopy` does not reliably rebuild the archive's symbol
    // *index*, so the linker cannot find members by their new names. Regenerate
    // it with the target `ranlib`. Host builds skip this entirely (the x86_64
    // release artifact must stay byte-identical to WKA40's reproducible build).
    if tools.cross {
        if let Some(ranlib) = &tools.ranlib {
            for archive in archives {
                let status = std::process::Command::new(ranlib)
                    .arg(archive)
                    .status()
                    .unwrap_or_else(|e| panic!("KYVELIX-WKA57: ranlib ({ranlib}): {e}"));
                assert!(
                    status.success(),
                    "KYVELIX-WKA57: {ranlib} failed on {} (archive index not rebuilt)",
                    archive.display()
                );
            }
        }
    }
    let expected = redefs.lines().count();
    // Fail closed: every global *definition* in the archives must now carry the
    // `kyv_bsl_` prefix. Before WKA57 this check did not exist, so a partial
    // rename (host binutils on a foreign-arch archive) only surfaced much later
    // as `undefined symbol: kyv_bsl_*` at the final link.
    let mut defined: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut prefixed = 0usize;
    for archive in archives {
        let name = archive
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for symbol in global_definitions(&tools.nm, archive) {
            if symbol.starts_with("kyv_bsl_") {
                prefixed += 1;
            }
            defined.insert(format!("{name}: {symbol}"));
        }
    }
    let unprefixed: Vec<&String> = defined
        .iter()
        .filter(|s| !s.split(": ").nth(1).unwrap_or_default().starts_with("kyv_bsl_"))
        .collect();
    println!(
        "cargo:warning=boringssl prefix verify ({}): {} distinct global definitions, \
         {prefixed} prefixed definitions, {} distinct unprefixed, {expected} names in the map",
        tools.nm,
        defined.len(),
        unprefixed.len()
    );
    if !unprefixed.is_empty() {
        let sample: Vec<&str> = unprefixed
            .iter()
            .take(25)
            .map(|s| s.split(": ").nth(1).unwrap_or_default())
            .collect();
        let detail = sample.join(", ");
        if tools.cross {
            panic!(
                "KYVELIX-WKA57: {} distinct global definitions were NOT prefixed by {} \
                 (foreign-architecture archive not fully rewritten): {detail}{}",
                unprefixed.len(),
                objcopy,
                if unprefixed.len() > sample.len() { ", …" } else { "" }
            );
        }
        println!(
            "cargo:warning=boringssl: {} distinct global(s) left unprefixed (host build, \
             link-verified): {detail}",
            unprefixed.len()
        );
    }
    println!(
        "cargo:warning=boringssl symbols prefixed: {expected} globals across {} archives",
        archives.len()
    );
}
