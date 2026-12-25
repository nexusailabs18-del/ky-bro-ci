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

/// Prefix every global symbol in `archive` with `kyv_bsl_` (objcopy
/// `--redefine-syms`), so the vendored BoringSSL can coexist in one binary
/// with the system OpenSSL (duplicate `SSL_*`/`ASN1_*` symbols) and can never
/// satisfy another crate's `-lssl`/`-lcrypto` references.
///
/// The Rust FFI layer (`src/lib.rs`) declares the prefixed names, so the
/// rename is invisible to callers. Local (static) symbols are left alone —
/// only the archive's *global* symbol table is rewritten.
fn prefix_archive_symbols(archives: &[PathBuf]) {
    let objcopy = "objcopy";
    if !find_on_path(objcopy) {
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
        let nm_out = std::process::Command::new("nm")
            .arg(archive)
            .output()
            .expect("nm over the BoringSSL archive");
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
    println!(
        "cargo:warning=boringssl symbols prefixed: {} globals across {} archives",
        redefs.lines().count(),
        archives.len()
    );
}
