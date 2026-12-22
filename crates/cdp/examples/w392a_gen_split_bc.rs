//! KYVELIX-W392A — generate the checked-in W385A split prelude bytecode
//! artifact (`src/prelude_split_bc.bin`).
//!
//! The artifact carries the transformed main script bytecode plus the lazy
//! encoding/IDNA/entity table chunk bytecode (both produced through the real
//! jsrt compiler path: `PreludeBytecode::compile`, which applies W385A
//! `split_with_strip` and the production write flags), followed by a footer
//! with the original prelude.js length and fast content hash so a stale
//! artifact is detected at build time and at runtime.
//!
//! Regenerate after ANY prelude.js edit (or a jsrt prelude-split/write-flags
//! change):
//!
//! ```text
//! cd crates/cdp
//! cargo run --release -p cdp --example w392a_gen_split_bc
//! ```
//!
//! The artifact format is parsed by `crates/cdp/build.rs`; the drift guard
//! `crates/cdp/tests/prelude_split_bc.rs` recompiles prelude.js and compares
//! both blobs byte-for-byte.

use std::io::Write;

use jsrt::{prelude_source_hash, PreludeBytecode, Runtime};

const MAGIC: &[u8; 8] = b"KYSB392A";
const VERSION: u32 = 2;
const FILENAME: &str = "src/prelude.js";
const LAZY_FILENAME: &str = "<kyvelix-lazy-tables>";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let source_path = manifest.join("src/prelude.js");
    let out_path = manifest.join("src/prelude_split_bc.bin");
    let source = std::fs::read_to_string(&source_path)?;

    let rt = Runtime::new()?;
    let mut ctx = rt.new_context()?;

    // Main transformed blob (W385A split + compat trim, strip-source default).
    let main = PreludeBytecode::compile(&mut ctx, &source, FILENAME)?;
    // Lazy table chunk, exactly what the splitter lifted out of `source`.
    let chunk_src = PreludeBytecode::prelude_split_lazy_tables_source(&source)
        .ok_or("prelude.js is not a W385A split shape (no lazy table chunk)")?;
    let chunk = PreludeBytecode::compile(&mut ctx, &chunk_src, LAZY_FILENAME)?;

    let main_bytes = main.as_bytes();
    let chunk_bytes = chunk.as_bytes();
    let source_len = source.len() as u64;
    let source_hash = prelude_source_hash(&source);
    let split_flags = PreludeBytecode::prelude_split_flags() as u32;
    let write_flags = jsrt::snapshot::effective_write_flags();
    let engine_version = jsrt::Runtime::engine_version();

    let mut buf = Vec::with_capacity(
        24 + main_bytes.len() + chunk_bytes.len() + 16 + 12 + engine_version.len(),
    );
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&(main_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(chunk_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(main_bytes);
    buf.extend_from_slice(chunk_bytes);
    buf.extend_from_slice(&source_len.to_le_bytes());
    buf.extend_from_slice(&source_hash.to_le_bytes());
    buf.extend_from_slice(&split_flags.to_le_bytes());
    buf.extend_from_slice(&(write_flags as u32).to_le_bytes());
    buf.extend_from_slice(&(engine_version.len() as u32).to_le_bytes());
    buf.extend_from_slice(engine_version.as_bytes());

    let mut f = std::fs::File::create(&out_path)?;
    f.write_all(&buf)?;
    eprintln!(
        "w392a_gen_split_bc: {} -> {} ({} B): source={} B hash={:#018x}, main={} B, chunk={} B, split_flags={:#x}, write_flags={:#x}, engine={}",
        source_path.display(),
        out_path.display(),
        buf.len(),
        source_len,
        source_hash,
        main_bytes.len(),
        chunk_bytes.len(),
        split_flags,
        write_flags,
        engine_version
    );
    Ok(())
}
