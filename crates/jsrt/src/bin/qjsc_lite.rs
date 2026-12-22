//! qjsc-lite — compile a `.js` file to QuickJS bytecode and emit a Rust static.
//!
//! ```text
//! qjsc-lite <input.js> [-o <output.rs>]
//! ```
//!
//! Prints (or writes to `-o`) a Rust source file containing
//! `pub static <NAME>_BC: &[u8] = &[...];`, where `<NAME>` is derived from
//! the input file name. Feed the bytes back at runtime with
//! `Context::eval_bytecode` / `JsContextHandle::eval_bytecode` — the
//! round-trip (identical result, identical side effects) is proven by
//! `tests/bytecode.rs`.
//!
//! This is the qjsc half of the wave-62 precompile story: internal scripts
//! (dom prelude, fingerprint prelude, …) can be compiled ahead of time and
//! shipped as bytecode, so a world pays deserialize + execute instead of
//! parse + compile. Bytecode is engine-version-specific: regenerate it
//! whenever the vendored quickjs-ng changes.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use jsrt::Runtime;

/// Bytes per emitted source line.
const BYTES_PER_LINE: usize = 16;

fn main() -> ExitCode {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            print_usage();
            return ExitCode::SUCCESS;
        }
        if arg == "-o" || arg == "--output" {
            match args.next() {
                Some(path) => output = Some(PathBuf::from(path)),
                None => {
                    eprintln!("qjsc-lite: {arg:?} needs a path");
                    return ExitCode::FAILURE;
                }
            }
        } else if arg.to_string_lossy().starts_with('-') {
            eprintln!("qjsc-lite: unknown flag {arg:?}");
            return ExitCode::FAILURE;
        } else if input.is_none() {
            input = Some(PathBuf::from(arg));
        } else {
            eprintln!("qjsc-lite: unexpected extra argument {arg:?}");
            return ExitCode::FAILURE;
        }
    }
    let Some(input) = input else {
        print_usage();
        return ExitCode::FAILURE;
    };

    match compile(&input) {
        Ok(generated) => {
            match output {
                Some(path) => {
                    if let Err(e) = std::fs::write(&path, &generated.source) {
                        eprintln!("qjsc-lite: cannot write {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                    eprintln!(
                        "qjsc-lite: {} -> {} ({})",
                        input.display(),
                        path.display(),
                        generated.summary
                    );
                }
                None => {
                    print!("{}", generated.source);
                    eprintln!("qjsc-lite: {} ({})", input.display(), generated.summary);
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("qjsc-lite: {}: {e}", input.display());
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!("usage: qjsc-lite <input.js> [-o <output.rs>]");
    eprintln!("  compiles the script to QuickJS bytecode and emits a Rust static");
    eprintln!("  `pub static <NAME>_BC: &[u8] = &[...];` (stdout without -o)");
}

/// One generated artifact.
struct Generated {
    /// The Rust source text.
    source: String,
    /// Human-readable size summary for the log line.
    summary: String,
}

fn compile(input: &Path) -> Result<Generated, String> {
    let source = std::fs::read_to_string(input).map_err(|e| e.to_string())?;
    let filename = input.to_string_lossy().into_owned();
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    let mut ctx = rt.new_context().map_err(|e| e.to_string())?;
    let bytecode = ctx.compile_bytecode(&source, &filename).map_err(|e| e.to_string())?;
    let name = static_name(input);
    Ok(Generated {
        source: render(&name, &filename, &bytecode),
        summary: format!(
            "{} bytes of bytecode from {} bytes of source",
            bytecode.len(),
            source.len()
        ),
    })
}

/// Rust static name for `input`: file stem upper-cased, non-identifier
/// characters folded to `_`, suffixed `_BC` (`dom_prelude.js` →
/// `DOM_PRELUDE_BC`).
fn static_name(input: &Path) -> String {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("script");
    let mut name: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    format!("{name}_BC")
}

/// Render the Rust source file.
fn render(name: &str, filename: &str, bytecode: &[u8]) -> String {
    let mut out = String::with_capacity(bytecode.len() * 6 + 256);
    out.push_str(&format!(
        "// @generated by qjsc-lite from {filename} — QuickJS-NG {} bytecode.\n",
        jsrt::Runtime::engine_version()
    ));
    out.push_str("// Engine-version-specific: regenerate when the vendored quickjs-ng changes.\n");
    out.push_str(&format!("pub static {name}: &[u8] = &[\n"));
    for chunk in bytecode.chunks(BYTES_PER_LINE) {
        out.push_str("    ");
        for (i, byte) in chunk.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&format!("0x{byte:02x},"));
        }
        out.push('\n');
    }
    out.push_str("];\n");
    out
}
