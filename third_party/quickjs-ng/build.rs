//! Build script for the vendored QuickJS-NG engine (v0.10.1).
//!
//! Compiles only the core engine sources (no quickjs-libc, no qjs CLI):
//! quickjs.c, cutils.c, libregexp.c, libunicode.c, xsum.c — matching the
//! `qjs` library target list in the upstream CMakeLists.txt.

use std::path::PathBuf;

fn main() {
    let csrc = PathBuf::from("csrc");

    let mut build = cc::Build::new();
    build
        .include(&csrc)
        .files([
            csrc.join("quickjs.c"),
            csrc.join("cutils.c"),
            csrc.join("libregexp.c"),
            csrc.join("libunicode.c"),
            csrc.join("xsum.c"),
        ])
        .define("_GNU_SOURCE", None)
        .opt_level(2)
        .warnings(false)
        // quickjs-ng relies on C11 atomics etc.
        .flag_if_supported("-std=c11")
        // Silence known-noisy warnings from upstream C code.
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-sign-compare")
        .flag_if_supported("-Wno-maybe-uninitialized")
        .flag_if_supported("-Wno-unused-but-set-variable");

    // WKA40 (reproducible builds): rewrite the absolute source/build paths the
    // C compiler bakes into `__FILE__` / `__BASE_FILE__` / debug info, so two
    // builds of the same tree in different directories produce identical
    // object code. `flag_if_supported` keeps this a no-op on MSVC, which does
    // not understand the GCC/Clang `-f*-prefix-map` family.
    let tree_root = std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok()
        .and_then(|p| p.parent().and_then(|p| p.parent()).map(|p| p.to_path_buf()))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
    for (from, to) in [(&tree_root, "/kyvelix"), (&out_dir, "/kyvelix-build")] {
        if from.is_empty() {
            continue;
        }
        for flag in ["-ffile-prefix-map", "-fmacro-prefix-map", "-fdebug-prefix-map"] {
            build.flag_if_supported(format!("{flag}={from}={to}"));
        }
    }

    // Dispatch (computed-goto) is used by default in quickjs-ng; keep it.
    build.compile("qjs");

    // Link against libm / libdl / pthread like upstream CMake does.
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=pthread");

    // Rerun if any C source changes.
    for entry in std::fs::read_dir(&csrc).expect("csrc missing") {
        let path = entry.expect("read_dir entry").path();
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
