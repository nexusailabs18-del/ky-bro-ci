//! KYVELIX-REALMS-PHASE4 — world-creation cost benchmark.
//!
//! Measures the cost the Phase-4 bytecode cache targets: the shim preludes
//! are ~1.55 MB of JS (dom prelude alone is 1.36 MB / 22.2K lines), and
//! every world — the main context plus every per-frame realm — used to
//! re-parse, re-compile and re-evaluate all of it.
//!
//! The synthetic prelude below is generated deterministically at the same
//! order of magnitude and with the same construct mix (function
//! declarations, classes, object literals, regexes, template strings,
//! try/catch, getters) so the numbers transfer to the real shim.
//!
//! Run with: `cargo bench -p jsrt --bench prelude_bytecode`

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use jsrt::snapshot::PreludeBytecode;
use jsrt::Runtime;

/// Deterministic pseudo-random generator (no dependency; stable output).
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next_u32() % n
    }
}

/// Build a synthetic prelude of roughly `target_bytes` with a construct mix
/// modelled on the real DOM shim.
fn synthetic_prelude(target_bytes: usize) -> String {
    let mut rng = Lcg::new(0x5EED_1234);
    let mut out = String::with_capacity(target_bytes + 4096);
    out.push_str("(function() {\n'use strict';\n");
    out.push_str("const __kyHost = globalThis.__kyvelix_probe;\n");
    // A guaranteed base set so cross-references below always resolve.
    out.push_str("function __kyBase(a, b) { return a + b; }\n");
    out.push_str("const __kyBaseObj = { a: 0, b: 'base', c: [1, 2, 3] };\n");
    out.push_str("class __kyBaseCls { constructor(v) { this.v = v; } get d() { return this.v * 2; } }\n");
    let mut i = 0usize;
    while out.len() < target_bytes {
        let rep = i % 9;
        match rng.below(6) {
            0 => {
                out.push_str(&format!(
                    "function __kyFn{i}(a, b) {{ let s = 0; for (let j = 0; j < 10; j++) {{ s += a * j + b; }} if (s > 100) {{ try {{ s /= 2; }} catch (e) {{ s = 0; }} }} return s; }}\n"
                ));
            }
            1 => {
                out.push_str(&format!(
                    "class __kyCls{i} extends Object {{ constructor(v) {{ super(); this.v = v; }} get doubled() {{ return this.v * 2; }} static make(v) {{ return new __kyCls{i}(v); }} }}\n"
                ));
            }
            2 => {
                out.push_str(&format!(
                    "const __kyObj{i} = {{ a: {i}, b: 'str{i}', c: [1, 2, 3, {i}], d: {{ nested: true, n: null }}, e: function(x) {{ return x + {i}; }} }};\n"
                ));
            }
            3 => {
                out.push_str(&format!(
                    "const __kyRe{i} = /^__ky-[a-z]{{{rep}}}\\s+(\\d+)$/gi;\n"
                ));
            }
            4 => {
                out.push_str(&format!(
                    "const __kyTpl{i} = `pre-${{__kyBaseObj.a}}-mid-${{__kyBase(2, 3)}}-post-${{new __kyBaseCls({i}).d}}`;\n"
                ));
            }
            _ => {
                out.push_str(&format!(
                    "globalThis.__kySurf{i} = function(...rest) {{ if (typeof __kyHost === 'function') {{ __kyHost(rest.length); }} return rest.map(r => r + {i}); }};\n"
                ));
            }
        }
        i += 1;
    }
    out.push_str("globalThis.__kyPreludeReady = true;\n})();\n");
    out
}

/// One runtime + a scratch context used as the bytecode compiler.
struct Fixture {
    rt: Runtime,
    source: String,
    bytecode: PreludeBytecode,
}

fn setup(target_bytes: usize) -> Fixture {
    let rt = Runtime::new().expect("runtime");
    let source = synthetic_prelude(target_bytes);
    let mut compiler = rt.new_context().expect("compiler ctx");
    let bytecode =
        PreludeBytecode::compile(&mut compiler, &source, "synthetic-prelude.js").expect("compile");
    Fixture {
        rt,
        source,
        bytecode,
    }
}

fn bench_world_creation(c: &mut Criterion) {
    let mut group = c.benchmark_group("phase4_world_creation");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(10));

    // A bare context: the floor any prelude install adds to.
    group.bench_function("context_only", |b| {
        let rt = Runtime::new().expect("runtime");
        b.iter(|| {
            let mut ctx = rt.new_context().expect("ctx");
            black_box(ctx.eval_value("1+1", "probe.js").expect("eval").to_json());
        });
    });

    // The legacy path: parse + compile + eval the whole prelude per world.
    for &(label, size) in &[
        ("prelude_1.4MB", 1_400_000usize),
        ("prelude_64KB", 64_000usize),
    ] {
        let fx = setup(size);
        group.throughput(Throughput::Bytes(fx.source.len() as u64));
        group.bench_with_input(
            BenchmarkId::new("direct_eval", label),
            &fx.source,
            |b, source| {
                b.iter(|| {
                    let mut ctx = fx.rt.new_context().expect("ctx");
                    ctx.eval_value(source, "synthetic-prelude.js").expect("eval");
                    ctx.run_jobs().expect("jobs");
                    black_box(
                        ctx.eval_value("globalThis.__kyPreludeReady", "probe.js")
                            .expect("eval")
                            .to_json(),
                    );
                });
            },
        );
        // The Phase-4 path: deserialize + run cached bytecode per world.
        group.bench_with_input(
            BenchmarkId::new("bytecode_install", label),
            &fx.bytecode,
            |b, bytecode| {
                b.iter(|| {
                    let mut ctx = fx.rt.new_context().expect("ctx");
                    bytecode.install(&mut ctx).expect("install");
                    ctx.run_jobs().expect("jobs");
                    black_box(
                        ctx.eval_value("globalThis.__kyPreludeReady", "probe.js")
                            .expect("eval")
                            .to_json(),
                    );
                });
            },
        );
    }

    group.finish();
}

fn bench_compile_once(c: &mut Criterion) {
    let mut group = c.benchmark_group("phase4_compile_once");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(10));

    let fx = setup(1_400_000);
    group.throughput(Throughput::Bytes(fx.source.len() as u64));
    group.bench_function("compile_and_serialize", |b| {
        b.iter(|| {
            let mut ctx = fx.rt.new_context().expect("ctx");
            let bc = PreludeBytecode::compile(&mut ctx, &fx.source, "synthetic-prelude.js")
                .expect("compile");
            black_box(bc.bytecode_len());
        });
    });

    group.finish();
}

fn bench_cache_lookup(c: &mut Criterion) {
    let mut group = c.benchmark_group("phase4_cache");
    let fx = setup(1_400_000);
    let cache = jsrt::snapshot::PreludeCache::with_disk_dir(None);
    cache.insert(std::sync::Arc::new(
        PreludeBytecode::compile(
            &mut fx.rt.new_context().expect("ctx"),
            &fx.source,
            "synthetic-prelude.js",
        )
        .expect("compile"),
    ));
    group.bench_function("memory_lookup_1.4MB", |b| {
        b.iter(|| black_box(cache.lookup(&fx.source).map(|p| p.bytecode_len())));
    });
    group.finish();
}

fn bench_install_split(c: &mut Criterion) {
    // Diagnostic: how much of the remaining per-world cost is
    // `JS_ReadObject` (rebuilding the bytecode object) versus
    // `JS_EvalFunction` (actually running the prelude)?
    let mut group = c.benchmark_group("phase4_install_split");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(10));
    let fx = setup(1_400_000);
    group.bench_function("deserialize_only", |b| {
        b.iter(|| {
            let mut ctx = fx.rt.new_context().expect("ctx");
            black_box(fx.bytecode.deserialize_only(&mut ctx).expect("read"));
        });
    });
    group.bench_function("read_plus_exec", |b| {
        b.iter(|| {
            let mut ctx = fx.rt.new_context().expect("ctx");
            let (read_us, exec_us) = fx.bytecode.install_timed(&mut ctx).expect("install");
            black_box((read_us, exec_us));
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_world_creation,
    bench_compile_once,
    bench_cache_lookup,
    bench_install_split
);
criterion_main!(benches);
