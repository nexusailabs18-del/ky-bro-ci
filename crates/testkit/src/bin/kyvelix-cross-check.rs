//! kyvelix-cross-check — per-crate cross-target `cargo check` measurement
//! (KYVELIX-W284A).
//!
//! W280A/W282A are the porting windows: the ipc shmem half already builds for
//! `x86_64-pc-windows-gnu`, the cdp pipe half is still pending, and the
//! aarch64 story is measured ad hoc. This bin answers "which workspace crates
//! compile for the port triples today?" in one command: it discovers the
//! workspace members from the root `Cargo.toml`, runs
//! `cargo check -p <crate> --target <triple>` per crate×target (target-major
//! so one target's dependency builds stay warm), and prints a greppable
//! per-crate PASS/FAIL report with a bounded output tail on every failure.
//!
//! Usage (from anywhere; the workspace root is auto-detected):
//!   kyvelix-cross-check [--workspace-root PATH] [--crate NAME]...
//!                      [--target LABEL]... [--jobs N] [--timeout-secs N]
//!                      [--list] [--quiet] [--help]
//!
//! The report goes to stdout; per-check progress goes to stderr (suppress it
//! with `--quiet`). Exit codes: 0 = every selected crate×target passed,
//! 1 = at least one FAIL, 2 = setup error (bad args, no workspace root,
//! empty crate selection).

use std::path::Path;
use std::process::exit;

use testkit::cross_check::{
    discover_workspace_crates, filter_crates, find_workspace_root, format_report, overall_passed,
    parse_cli_args, run_cross_check, CargoCheckExecutor, CrossCheckConfig, CrossTarget, CLI_USAGE,
};

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli_args(&argv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cross-check: {:#}", e);
            exit(2);
        }
    };
    if cli.help {
        print!("{}", CLI_USAGE);
        exit(0);
    }

    // Workspace root: explicit flag, else walk up from the cwd.
    let root = match cli.workspace_root.clone() {
        Some(p) => p,
        None => {
            match find_workspace_root(&std::env::current_dir().unwrap_or_else(|_| ".".into())) {
                Some(p) => p,
                None => {
                    eprintln!(
                        "cross-check: no workspace root (a dir with Cargo.toml + crates/) \
                     found above the cwd — pass --workspace-root"
                    );
                    exit(2);
                }
            }
        }
    };

    let all = match discover_workspace_crates(&root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cross-check: {:#}", e);
            exit(2);
        }
    };
    let crates = match filter_crates(&all, &cli.crates) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cross-check: {:#}", e);
            exit(2);
        }
    };
    if crates.is_empty() {
        eprintln!("cross-check: empty crate selection");
        exit(2);
    }
    let targets = if cli.targets.is_empty() {
        CrossTarget::ALL.to_vec()
    } else {
        cli.targets.clone()
    };

    if cli.list {
        println!("targets:");
        for t in &targets {
            println!("  {:<20} {} — {}", t.label(), t.triple(), t.description());
        }
        println!("crates ({}):", crates.len());
        for c in &crates {
            println!("  {}", c);
        }
        exit(0);
    }

    if !cli.quiet {
        eprintln!(
            "cross-check: {} crate(s) x {} target(s) in {}",
            crates.len(),
            targets.len(),
            root.display()
        );
    }
    let cfg = CrossCheckConfig {
        workspace_root: root.clone(),
        crates,
        targets,
        timeout: cli.timeout,
        jobs: cli.jobs,
    };
    let total = cfg.crates.len() * cfg.targets.len();
    let mut done = 0usize;
    let results = run_cross_check(&cfg, &CargoCheckExecutor, |o| {
        done += 1;
        if !cli.quiet {
            eprintln!(
                "[{:>2}/{:>2}] {:<12} {:<24} {} ({:.1}s)",
                done,
                total,
                o.crate_name,
                o.target.triple(),
                o.status(),
                o.duration.as_secs_f64()
            );
        }
    });
    print!("{}", format_report(Path::new(&root), &results));
    exit(if overall_passed(&results) { 0 } else { 1 });
}
