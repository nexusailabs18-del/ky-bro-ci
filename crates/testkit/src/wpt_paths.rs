//! KYVELIX-WKA105 — the WPT corpus root is the ONLY anchor for every WPT path.
//!
//! ## The bug this module exists for
//!
//! WKA92 (measurement-integrity audit) found that
//! [`crate::wpt_server`]'s `any_js_wrapper()` harvested `// META: script=`
//! dependencies through `format!("third_party/wpt/{}", test)` — a path
//! relative to the **process CWD**, not to the `--wpt-root` the run was
//! given. With a correct absolute `--wpt-root`, a run launched from anywhere
//! other than the workspace root still silently dropped **every** support
//! script: the generated wrapper carried no `<script src=…>` lines, so every
//! `.any.js`/`.window.js` that needs `../resources/utils.js` ran zero
//! sub-tests and reported
//!
//! ```text
//! testharness ran zero sub-tests (missing resources or harness gap)
//! Can't find variable: RESOURCES_DIR | token | validate | garbageCollect
//! ```
//!
//! That produced **138 fake Pass→fail flips** in one full run (fetch
//! 287/129/72 REG instead of 422/66/0 REG) — with a plausible-looking
//! summary, a zero exit code, and no hint that the harness was broken.
//!
//! ## The rule
//!
//! 1. `--wpt-root` when given is canonicalised once and is the anchor for
//!    META deps, support scripts, resource paths and the expectations /
//!    baseline defaults.
//! 2. Without `--wpt-root` the root is derived from the **runner binary's own
//!    location** (ascending to a `third_party/wpt` dir) and, failing that,
//!    from the compile-time `CARGO_MANIFEST_DIR`. **The CWD is never
//!    consulted** — a corpus that happens to sit under the CWD is not
//!    evidence that the run measures the vendored corpus.
//! 3. Neither source available ⇒ a **named setup error** (non-zero), never a
//!    silent fallback to a relative path.
//! 4. A selected test whose body or META dependency cannot be resolved under
//!    the resolved root is a **setup error**, never a test failure: the
//!    runner stops before scoring anything.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Corpus-relative files every vendored WPT root must contain. Deliberately
/// taken from four different subsets and from the shared `resources/` +
/// `common/` support trees, so a root that is present-but-wrong (an empty
/// directory, a different project's `third_party/wpt`, a partially-synced
/// copy) fails the preflight instead of producing plausible garbage.
pub const PREFLIGHT_REQUIRED: &[&str] = &[
    "resources/idlharness.js",
    "resources/testharnessreport.js",
    "common/subset-tests-by-key.js",
    "common/dummy.xml",
    "url/url-searchparams.any.js",
    "url/resources/urltestdata.json",
    "dom/nodes/Node-cloneNode.html",
    "html/dom/historical.html",
];

/// Where the resolved root came from — printed at startup so a run always
/// says which corpus it measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootSource {
    /// `--wpt-root PATH` (canonicalised).
    Explicit,
    /// Derived by ascending from the runner binary's own directory.
    ExeRelative(PathBuf),
    /// Compile-time fallback: `<CARGO_MANIFEST_DIR>/../../third_party/wpt`.
    BuildTree,
}

impl RootSource {
    pub fn label(&self) -> String {
        match self {
            RootSource::Explicit => "--wpt-root".to_string(),
            RootSource::ExeRelative(exe) => {
                format!("derived from the runner binary ({})", exe.display())
            }
            RootSource::BuildTree => {
                "derived from the build tree (CARGO_MANIFEST_DIR)".to_string()
            }
        }
    }
}

/// A resolved corpus root plus provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoot {
    pub root: PathBuf,
    pub source: RootSource,
}

/// How many directory levels above the runner binary are searched for
/// `third_party/wpt`. The release artifact lands in `<ws>/target/<triple>/release/`
/// (4 levels) and in a packaging dir next to the workspace (2 levels); 8 is
/// generous without ever walking to `/`.
const EXE_ASCENT_LEVELS: usize = 8;

/// True when `p` looks like a WPT corpus root: it is a directory and carries
/// at least the shared `resources/` support tree.
fn looks_like_corpus(p: &Path) -> bool {
    p.is_dir() && p.join("resources").is_dir()
}

/// Derive the corpus root from the running binary's location. Returns the
/// first `third_party/wpt` found while ascending, never the CWD.
fn root_from_exe() -> Option<ResolvedRoot> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();
    for _ in 0..EXE_ASCENT_LEVELS {
        let candidate = dir.join("third_party").join("wpt");
        if looks_like_corpus(&candidate) {
            let root = candidate.canonicalize().unwrap_or(candidate);
            return Some(ResolvedRoot {
                root,
                source: RootSource::ExeRelative(exe.clone()),
            });
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Compile-time fallback: the workspace the runner was built in.
fn root_from_build_tree() -> Option<ResolvedRoot> {
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/wpt");
    if looks_like_corpus(&candidate) {
        let root = candidate.canonicalize().unwrap_or(candidate);
        Some(ResolvedRoot {
            root,
            source: RootSource::BuildTree,
        })
    } else {
        None
    }
}

/// Resolve the WPT corpus root. `explicit` is the `--wpt-root` argument.
///
/// Order: explicit (must exist and be a directory) → runner-binary ascent →
/// build tree → **named setup error**. The CWD is never used.
pub fn resolve_wpt_root(explicit: Option<&Path>) -> Result<ResolvedRoot> {
    if let Some(p) = explicit {
        if !p.exists() {
            anyhow::bail!(
                "--wpt-root {} does not exist (setup error: the WPT corpus root must be an \
                 existing directory; the runner never falls back to the process CWD)",
                p.display()
            );
        }
        if !p.is_dir() {
            anyhow::bail!(
                "--wpt-root {} is not a directory (setup error)",
                p.display()
            );
        }
        let root = p.canonicalize().with_context(|| {
            format!(
                "--wpt-root {} could not be canonicalised (setup error)",
                p.display()
            )
        })?;
        return Ok(ResolvedRoot {
            root,
            source: RootSource::Explicit,
        });
    }
    if let Some(r) = root_from_exe() {
        return Ok(r);
    }
    if let Some(r) = root_from_build_tree() {
        return Ok(r);
    }
    anyhow::bail!(
        "cannot locate the vendored WPT corpus (setup error): no third_party/wpt within {} \
         levels of the runner binary{} and no build tree at {}. Pass --wpt-root PATH. The \
         process CWD is deliberately not searched — a corpus found relative to the CWD is \
         not evidence that the run measures the vendored corpus (WKA92: 138 fake failures).",
        EXE_ASCENT_LEVELS,
        std::env::current_exe()
            .map(|e| format!(" ({})", e.display()))
            .unwrap_or_default(),
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../third_party/wpt")
            .display()
    );
}

/// Best-effort variant for `Default::default()` constructors of the *other*
/// WPT-consuming binaries (soak / phases / .dat). It applies exactly the same
/// rule as [`resolve_wpt_root`] and only falls back to a relative path when
/// nothing can be derived — and then says so on stderr, loudly, because that
/// fallback is the WKA92 failure mode.
pub fn derive_wpt_root_lossy() -> PathBuf {
    match resolve_wpt_root(None) {
        Ok(r) => r.root,
        Err(e) => {
            eprintln!(
                "[wpt-paths] WARNING: {}\n[wpt-paths] WARNING: falling back to the \
                 CWD-relative \"third_party/wpt\" — pass --wpt-root to make this run \
                 reproducible from any directory.",
                e
            );
            PathBuf::from("third_party/wpt")
        }
    }
}

/// The workspace that owns `root`, when the root is `<ws>/third_party/wpt`.
/// For any other root layout the root's parent is used, so the derived
/// `tests/wpt/…` defaults stay useful for out-of-tree corpora.
pub fn workspace_root(root: &Path) -> PathBuf {
    let is_vendored = root
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "third_party")
        .unwrap_or(false)
        && root.file_name().map(|n| n == "wpt").unwrap_or(false);
    if is_vendored {
        root.parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| root.to_path_buf())
    } else {
        root.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| root.to_path_buf())
    }
}

/// `<ws>/tests/wpt/<name>` — the expectations/baseline/results home derived
/// from the resolved root instead of the CWD.
pub fn default_meta_path(root: &Path, name: &str) -> PathBuf {
    workspace_root(root).join("tests").join("wpt").join(name)
}

/// One line of the startup preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightCheck {
    pub rel: String,
    pub present: bool,
    pub path: PathBuf,
}

/// Check the [`PREFLIGHT_REQUIRED`] corpus files under `root`.
pub fn preflight(root: &Path, required: &[&str]) -> Vec<PreflightCheck> {
    required
        .iter()
        .map(|rel| {
            let path = root.join(rel);
            PreflightCheck {
                rel: (*rel).to_string(),
                present: path.is_file(),
                path,
            }
        })
        .collect()
}

/// Loud preflight: prints every resolved path and bails with a named setup
/// error when a required corpus file is missing.
pub fn preflight_or_fail(root: &Path, source: &RootSource) -> Result<Vec<PreflightCheck>> {
    let checks = preflight(root, PREFLIGHT_REQUIRED);
    let missing: Vec<&PreflightCheck> = checks.iter().filter(|c| !c.present).collect();
    println!("WPT root (resolved): {}", root.display());
    println!("WPT root source:     {}", source.label());
    println!(
        "WPT workspace:       {}",
        workspace_root(root).display()
    );
    println!(
        "WPT preflight:       {}/{} required corpus files present",
        checks.len() - missing.len(),
        checks.len()
    );
    if !missing.is_empty() {
        for c in &missing {
            println!("  MISSING: {} (looked for {})", c.rel, c.path.display());
        }
        anyhow::bail!(
            "WPT setup error: the resolved corpus root {} is missing {} of {} required files \
             ({}). This root is not the vendored WPT corpus — pass --wpt-root PATH pointing at \
             the checkout's third_party/wpt. Refusing to run: a partial corpus silently turns \
             support-script failures into test failures (WKA92).",
            root.display(),
            missing.len(),
            checks.len(),
            missing
                .iter()
                .map(|c| c.rel.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(checks)
}

/// Parse `// META: script=<path>` directives from a test body (first 30 lines,
/// the same window upstream's generator uses).
pub fn meta_script_deps(body: &str) -> Vec<String> {
    let mut deps = Vec::new();
    for line in body.lines().take(30) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("// META: script=") {
            let dep = rest.trim();
            if !dep.is_empty() {
                deps.push(dep.to_string());
            }
        }
    }
    deps
}

/// Normalise `.`/`..` segments without touching the filesystem.
fn normalize_rel(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

/// Corpus-relative path a META dependency is fetched from, given the
/// corpus-relative path of the test that declares it. Absolute (`/x/y.js`)
/// deps are root-relative; relative (`../resources/utils.js`) deps resolve
/// against the test's own directory, exactly as the browser resolves them.
pub fn meta_dep_corpus_path(test_rel: &str, dep: &str) -> String {
    if let Some(abs) = dep.strip_prefix('/') {
        return normalize_rel(abs);
    }
    let dir = test_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    normalize_rel(&format!("{}/{}", dir, dep))
}

/// Does `dep` (already corpus-relative) resolve under `root`?
///
/// Files on disk win; a handful of paths the fixture server answers as
/// built-ins are accepted too (`resources/testharness.js` is the embedded
/// mini harness, `resources/WebIDLParser.js` is mapped onto
/// `interfaces/WebIDLParser.js`, …) — see `wpt_server::resolve`.
pub fn meta_dep_resolves(root: &Path, dep_rel: &str) -> bool {
    if root.join(dep_rel).is_file() {
        return true;
    }
    match dep_rel {
        "resources/testharness.js"
        | "resources/testharnessreport.js"
        | "html/resources/common.js"
        | "resources/testdriver.js" => true,
        "resources/WebIDLParser.js" => root.join("interfaces/WebIDLParser.js").is_file(),
        _ => false,
    }
}

/// `.https.` fixtures: the runner serves no TLS, the vendored corpus is
/// sparse, and their service-worker helpers are absent by design. Their META
/// deps are therefore exempt from the (hard) resolution check — counted and
/// printed, never silently skipped.
pub fn is_https_fixture(test_rel: &str) -> bool {
    test_rel.split('/').any(|seg| {
        seg.split('.').any(|part| part == "https")
    })
}

/// One unresolvable support script / META dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupProblem {
    pub test: String,
    pub dep: String,
    pub corpus_path: String,
    pub detail: String,
}

impl std::fmt::Display for SetupProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: support script {:?} does not resolve to {} under the corpus root ({})",
            self.test, self.dep, self.corpus_path, self.detail
        )
    }
}

/// Validate the META dependencies (and bodies) of the tests about to run.
///
/// Returns `(problems, examined, exempt)`. A non-empty `problems` list MUST
/// abort the run: those tests would otherwise "run zero sub-tests" and be
/// scored as failures (WKA92).
pub fn validate_meta_deps<S: AsRef<str>>(
    root: &Path,
    tests: &[S],
) -> (Vec<SetupProblem>, usize, usize) {
    let mut problems = Vec::new();
    let mut examined = 0usize;
    let mut exempt = 0usize;
    for test in tests {
        let rel = test.as_ref();
        let is_js = rel.ends_with(".any.js") || rel.ends_with(".window.js");
        if !is_js {
            continue;
        }
        let body = match std::fs::read_to_string(root.join(rel)) {
            Ok(b) => b,
            Err(e) => {
                problems.push(SetupProblem {
                    test: rel.to_string(),
                    dep: "<test body>".to_string(),
                    corpus_path: rel.to_string(),
                    detail: format!("read failed: {}", e),
                });
                continue;
            }
        };
        let deps = meta_script_deps(&body);
        if deps.is_empty() {
            continue;
        }
        if is_https_fixture(rel) {
            exempt += 1;
            continue;
        }
        examined += 1;
        for dep in deps {
            let corpus_path = meta_dep_corpus_path(rel, &dep);
            if !meta_dep_resolves(root, &corpus_path) {
                problems.push(SetupProblem {
                    test: rel.to_string(),
                    dep,
                    corpus_path,
                    detail: "not a file in the resolved corpus".to_string(),
                });
            }
        }
    }
    (problems, examined, exempt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // WKA105: an explicit --wpt-root that does not exist is a NAMED setup
    // error — it must never degrade into a silent CWD-relative lookup.
    fn explicit_missing_root_fails_fast_with_a_clear_message() {
        let err = resolve_wpt_root(Some(Path::new("/nonexistent/wka105/wpt")))
            .expect_err("missing root must fail");
        let msg = err.to_string();
        assert!(msg.contains("--wpt-root"), "message names the flag: {msg}");
        assert!(
            msg.contains("/nonexistent/wka105/wpt"),
            "message names the path: {msg}"
        );
        assert!(
            msg.contains("does not exist"),
            "message says what is wrong: {msg}"
        );
        assert!(
            msg.contains("setup error"),
            "message classifies itself as a setup error: {msg}"
        );
    }

    #[test]
    fn explicit_root_that_is_a_file_fails_fast() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let err = resolve_wpt_root(Some(&file)).expect_err("a file is not a root");
        assert!(err.to_string().contains("not a directory"), "{err}");
    }

    #[test]
    // WKA105: with no --wpt-root the root comes from the binary/build tree and
    // is ABSOLUTE — never the CWD-relative "third_party/wpt" that produced the
    // WKA92 silent drops.
    fn derived_root_is_absolute_and_is_the_real_corpus() {
        let resolved = resolve_wpt_root(None).expect("derived root");
        assert!(
            resolved.root.is_absolute(),
            "derived root must be absolute, got {}",
            resolved.root.display()
        );
        assert_ne!(
            resolved.root,
            PathBuf::from("third_party/wpt"),
            "derived root must never be the CWD-relative default"
        );
        assert!(
            resolved.root.join("url/url-searchparams.any.js").is_file(),
            "derived root does not look like the vendored corpus: {}",
            resolved.root.display()
        );
        assert!(!matches!(resolved.source, RootSource::Explicit));
    }

    #[test]
    fn preflight_passes_on_the_vendored_corpus() {
        let resolved = resolve_wpt_root(None).unwrap();
        let checks = preflight_or_fail(&resolved.root, &resolved.source).expect("preflight");
        assert_eq!(checks.len(), PREFLIGHT_REQUIRED.len());
        assert!(checks.iter().all(|c| c.present), "{checks:?}");
    }

    #[test]
    // WKA105: a wrong-but-existing root (empty dir) is a loud setup error that
    // names every missing file, not a run that scores 0/0/0.
    fn preflight_on_an_empty_root_is_a_named_setup_error() {
        let dir = std::env::temp_dir().join(format!("wka105-empty-root-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = preflight_or_fail(&dir, &RootSource::Explicit)
            .expect_err("empty root must fail the preflight");
        let msg = err.to_string();
        assert!(msg.contains("setup error"), "{msg}");
        assert!(msg.contains("resources/idlharness.js"), "{msg}");
        assert!(msg.contains(&dir.display().to_string()), "{msg}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    // WKA105: expectations/baseline defaults hang off the RESOLVED root, so a
    // run from /tmp still reads the workspace's own databases.
    fn meta_paths_derive_from_the_root_not_the_cwd() {
        let root = Path::new("/ws/third_party/wpt");
        assert_eq!(workspace_root(root), PathBuf::from("/ws"));
        assert_eq!(
            default_meta_path(root, "expectations.json"),
            PathBuf::from("/ws/tests/wpt/expectations.json")
        );
        // An out-of-tree corpus keeps its own sibling layout.
        let other = Path::new("/corpora/wpt");
        assert_eq!(
            default_meta_path(other, "baseline.json"),
            PathBuf::from("/corpora/tests/wpt/baseline.json")
        );
    }

    #[test]
    // The exact WKA92 defect, reduced: the META parser + resolver the wrapper
    // uses must find the dependency under the given root.
    fn meta_deps_resolve_against_the_given_root() {
        let resolved = resolve_wpt_root(None).unwrap();
        let root = resolved.root.as_path();
        // relative dep (the fetch/api/basic shape)
        let rel = meta_dep_corpus_path("fetch/api/basic/accept-header.any.js", "../resources/utils.js");
        assert_eq!(rel, "fetch/api/resources/utils.js");
        assert!(meta_dep_resolves(root, &rel), "{rel} must resolve");
        // absolute dep
        let abs = meta_dep_corpus_path("url/url-setters.any.js", "/common/subset-tests-by-key.js");
        assert_eq!(abs, "common/subset-tests-by-key.js");
        assert!(meta_dep_resolves(root, &abs));
        // built-in routing
        assert!(meta_dep_resolves(root, "resources/WebIDLParser.js"));
        assert!(meta_dep_resolves(root, "resources/testharness.js"));
        // a dep that genuinely is not there must NOT resolve
        assert!(!meta_dep_resolves(root, "nope/absent.js"));
    }

    #[test]
    fn meta_dep_validation_flags_a_missing_support_script() {
        let dir = std::env::temp_dir().join(format!("wka105-baddep-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(
            dir.join("sub/t.any.js"),
            "// META: script=../resources/gone.js\ntest(function(){}, 'x');\n",
        )
        .unwrap();
        let (problems, examined, exempt) = validate_meta_deps(&dir, &["sub/t.any.js"]);
        assert_eq!(examined, 1);
        assert_eq!(exempt, 0);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].corpus_path, "resources/gone.js");
        let msg = problems[0].to_string();
        assert!(msg.contains("sub/t.any.js"), "{msg}");
        assert!(msg.contains("../resources/gone.js"), "{msg}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    // The 7 `.https.` fixtures (fetch/content-encoding/*, fetch/range/sw*.https
    // .window.js) reference service-worker helpers that the sparse corpus does
    // not vendor. They must be EXEMPT (and counted), not a hard setup error —
    // otherwise the whole `fetch` subset becomes unrunnable while teaching
    // nothing.
    fn https_fixtures_are_exempt_from_meta_validation() {
        let dir = std::env::temp_dir().join(format!("wka105-https-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("fetch/range")).unwrap();
        std::fs::write(
            dir.join("fetch/range/sw.https.window.js"),
            "// META: script=/service-workers/service-worker/resources/test-helpers.sub.js\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("fetch/range/plain.window.js"),
            "// META: script=/service-workers/service-worker/resources/test-helpers.sub.js\n",
        )
        .unwrap();
        let (problems, examined, exempt_excluded) =
            validate_meta_deps(&dir, &["fetch/range/sw.https.window.js"]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(exempt_excluded, 1);
        assert_eq!(examined, 0);
        // The same dependency on a non-https test IS a setup error.
        let (problems, examined, exempt_excluded) =
            validate_meta_deps(&dir, &["fetch/range/plain.window.js"]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(examined, 1);
        assert_eq!(exempt_excluded, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_test_body_is_a_setup_problem_not_a_silent_pass() {
        let dir = std::env::temp_dir().join(format!("wka105-nobody-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (problems, _, _) = validate_meta_deps(&dir, &["gone.any.js"]);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].to_string().contains("read failed"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    // The whole vendored corpus must validate clean once `.https.` fixtures are
    // exempted — that is what lets the preflight be a HARD gate instead of a
    // warning nobody reads.
    fn whole_corpus_meta_deps_validate_clean() {
        let resolved = resolve_wpt_root(None).unwrap();
        let mut tests = Vec::new();
        let subsets = ["url", "dom/nodes", "fetch/api/basic", "css/cssom", "html/dom"];
        for subset in subsets {
            let dir = resolved.root.join(subset);
            collect_js_tests(&resolved.root, &dir, &mut tests);
        }
        // 96 `.any.js`/`.window.js` tests live in these five subtrees, in the
        // working tree AND in the frozen CI corpus archive — assert enough of
        // them were found that "0 problems" cannot be vacuous.
        assert!(
            tests.len() >= 80,
            "expected a real corpus, got {} js tests",
            tests.len()
        );
        let (problems, examined, _exempt) = validate_meta_deps(&resolved.root, &tests);
        assert!(examined > 10, "expected META-dep tests, got {examined}");
        assert!(problems.is_empty(), "unexpected setup problems: {problems:#?}");
    }

    fn collect_js_tests(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_js_tests(root, &path, out);
            } else if let Ok(rel) = path.strip_prefix(root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel.ends_with(".any.js") || rel.ends_with(".window.js") {
                    out.push(rel);
                }
            }
        }
    }
}
