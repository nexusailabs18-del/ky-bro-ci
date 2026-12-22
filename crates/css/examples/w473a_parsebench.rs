use std::time::Instant;
#[repr(C)]
struct Timespec { tv_sec: i64, tv_nsec: i64 }
extern "C" { fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32; }
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(2, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}
fn main() {
    let path = std::env::args().nth(1).expect("css path");
    let input = std::fs::read_to_string(&path).expect("read");
    let mut times = Vec::new();
    for _ in 0..20 {
        let t0 = cpu_ns();
        let sh = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Eager).0;
        let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
        times.push(dt);
        std::hint::black_box(&sh);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("min {:.3} med {:.3} p90 {:.3} ms", times[0], times[10], times[18]);
}
