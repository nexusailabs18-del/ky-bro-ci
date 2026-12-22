//! Build script for the `backend-jsc` feature (KYVELIX-W279A-FU).
//!
//! The JSC backend uses the **system** JavaScriptCore
//! (`libjavascriptcoregtk-4.1`, discovered through `pkg-config`). Since
//! KYVELIX-W439A the library is **not linked**: it is `dlopen`'d by
//! `backends::jsc::ffi::dl` on the first JSC runtime creation, so a
//! QuickJS-only process (the extraction default) never maps the 32 MB JSC +
//! ICU/GLib graph, and a JSC process pays for it only when it runs JS. This
//! script therefore only probes availability/version; it emits no link
//! directives.
//!
//! Discovery order: `javascriptcoregtk-4.1` → `javascriptcoregtk-4.0` →
//! `javascriptcoregtk-6.0`. A missing library fails the build with an
//! actionable message (the feature promises a JSC-capable runtime). The
//! runtime looks up the same sonames in the same order.
//!
//! ## Why `backend-jsc` still refuses to build under `+crt-static`
//!
//! A static-PIE binary has no `PT_INTERP`, so there is no dynamic loader to
//! run `dlopen`, and its glibc is `libc.a` while JavaScriptCore/GLib need a
//! dynamic glibc — two allocators in one process. No link argument can
//! reconcile that. The workspace default already dropped `+crt-static`
//! (`.cargo/config.toml`); this script fails fast with the exact override so
//! a static build cannot silently produce a binary that crashes before
//! `main`. Every other backend (QuickJS, AOT, Node, V8) links only
//! vendored/static code and is unaffected.

use std::process::Command;

/// Minimum acceptable JavaScriptCore version.
const MIN_VERSION: &str = "2.30";

/// pkg-config package names to try, in order.
const CANDIDATES: [&str; 3] = [
    "javascriptcoregtk-4.1",
    "javascriptcoregtk-4.0",
    "javascriptcoregtk-6.0",
];

/// Run `pkg-config <args> <pkg>` and return its stdout on success.
fn pkg_config(args: &[&str], pkg: &str) -> Option<String> {
    let output = Command::new("pkg-config").args(args).arg(pkg).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Split a pkg-config flag list into tokens, honouring backslash escapes
/// and quotes the way the pkg-config crate does.
fn split_flags(words: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut chars = words.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(&next) = chars.peek() {
                    chars.next();
                    current.push(next);
                    has_token = true;
                }
            }
            ' ' | '\t' | '\n' | '\r' => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            '\'' | '"' => {
                has_token = true;
                for next in chars.by_ref() {
                    if next == c {
                        break;
                    }
                    current.push(next);
                }
            }
            _ => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Features cargo resolved for this compilation, as reported to build
/// scripts through `CARGO_CFG_TARGET_FEATURE`.
fn target_features() -> Vec<String> {
    std::env::var("CARGO_CFG_TARGET_FEATURE")
        .unwrap_or_default()
        .split(',')
        .map(|feature| feature.trim().to_string())
        .filter(|feature| !feature.is_empty())
        .collect()
}

/// The non-crt-static subset of the workspace `[build] rustflags`, i.e.
/// everything `.cargo/config.toml` asks for except the flag that makes a
/// shared system library unlinkable. Used verbatim in the error message
/// so the override is copy-pasteable.
const RUSTFLAGS_WITHOUT_CRT_STATIC: &str = "-C link-arg=-fuse-ld=lld \
     -C target-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2";

/// Refuse to build when the link would be static.
///
/// See the module docs for the full rationale; the short version is that
/// a static link cannot load the shared system JavaScriptCore, and the
/// failure mode without this check is a `SIGSEGV` before `main` (or,
/// with the interpreter forced back in, silent heap corruption from
/// having two glibcs in one process).
fn reject_crt_static() {
    if !target_features().iter().any(|feature| feature == "crt-static") {
        return;
    }

    panic!(
        "backend-jsc: `-C target-feature=+crt-static` is set, which cannot link the shared \
         system JavaScriptCore.\n\
         \n\
         A crt-static link emits a static-PIE executable that has `DT_NEEDED \
         libjavascriptcoregtk-4.1.so.0` but no `PT_INTERP`, so the dynamic loader never runs and \
         the process dies with SIGSEGV before `main`. Forcing the interpreter back in is not a \
         fix either: libc still resolves to `libc.a`, leaving a static glibc next to the \
         dynamically loaded one — two allocators in one process, which corrupts the heap.\n\
         \n\
         Build with the crt-static flag dropped (the other workspace flags are preserved):\n\
         \n\
         \x20   RUSTFLAGS=\"{RUSTFLAGS_WITHOUT_CRT_STATIC}\" \\\n\
         \x20     cargo test -p jsrt --features backend-jsc\n\
         \n\
         or remove `-C target-feature=+crt-static` from `[build] rustflags` in \
         `.cargo/config.toml` (a workspace-level change, outside this crate).\n\
         \n\
         This only affects `backend-jsc`: the default QuickJS backend and the AOT/Node/V8 \
         backends link vendored code and keep building unchanged. A fully static `kyvelix` \
         binary and `backend-jsc` are mutually exclusive — pick one."
    );
}

fn main() {
    // Cargo sets `CARGO_FEATURE_<NAME>` (uppercased, `-` → `_`) for every
    // enabled feature. Without `backend-jsc` there is nothing to link.
    if std::env::var_os("CARGO_FEATURE_BACKEND_JSC").is_none() {
        return;
    }

    println!("cargo:rerun-if-changed=build.rs");

    // Fail before touching pkg-config: the library may well be installed,
    // but a static link can never use it.
    reject_crt_static();

    let mut last_err: Option<String> = None;
    for pkg in CANDIDATES {
        // Version gate first: a too-old (or absent) package must not be
        // linked even if pkg-config knows the name.
        let Some(version) = pkg_config(&["--modversion"], pkg) else {
            last_err = Some(format!("{pkg}: pkg-config does not know this package"));
            continue;
        };
        let version = version.trim().to_string();
        if !version_at_least(&version, MIN_VERSION) {
            last_err = Some(format!(
                "{pkg}: version {version} is older than the required {MIN_VERSION}"
            ));
            continue;
        }
        // Link flags must be resolvable too.
        if pkg_config(&["--libs"], pkg).is_none() {
            last_err = Some(format!("{pkg}: pkg-config cannot resolve its link flags"));
            continue;
        }

        // KYVELIX-W439A: do NOT emit rustc-link-lib here. Linking the shared
        // library makes it a DT_NEEDED dependency, so the dynamic loader maps
        // and relocates the 32 MB JSC + ICU/GLib graph at every process start
        // (~5.7 ms, ~8.8 MB RSS) even when extraction mode runs QuickJS. The
        // runtime dlopen()s the same library in ffi::dl only when the JSC
        // backend creates its first runtime (looked up by soname in the same
        // 4.1 -> 4.0 -> 6.0 order). The pkg-config/version probe stays as a
        // build-time availability check for the feature.
        let _ = pkg;
        println!(
            "cargo:warning=backend-jsc: system JavaScriptCore '{pkg}' (version {version}) will be dlopen'd lazily at first JSC runtime (not linked)"
        );
        return;
    }

    panic!(
        "backend-jsc: system JavaScriptCore not found (tried {}; need >= {MIN_VERSION}).\n\
         Install the development package, e.g. `apt-get install libjavascriptcoregtk-4.1-dev`,\n\
         or build without the `backend-jsc` feature.\n\
         Last pkg-config error: {}",
        CANDIDATES.join(", "),
        last_err.unwrap_or_else(|| "<none>".to_string()),
    );
}

/// Dotted-version comparison (`2.52.6` vs `2.30`).
fn version_at_least(version: &str, minimum: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let got = parse(version);
    let want = parse(minimum);
    for index in 0..want.len().max(got.len()) {
        let g = got.get(index).copied().unwrap_or(0);
        let w = want.get(index).copied().unwrap_or(0);
        match g.cmp(&w) {
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Equal => {}
        }
    }
    true
}