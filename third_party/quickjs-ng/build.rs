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
