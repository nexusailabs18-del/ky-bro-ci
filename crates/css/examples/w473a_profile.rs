//! KYVELIX-W473A: css crate memory + startup profile.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w473a_profile -- \
//!       <hn.css> <hn.html> <1mb.css> <1mb.html> <gh.css> <gh.html>

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

#[repr(C)]
struct Timespec { tv_sec: i64, tv_nsec: i64 }
extern "C" { fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32; }
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(2, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

const NB: usize = 256;

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static LIVE_COUNT: AtomicI64 = AtomicI64::new(0);
static BUCKET_BYTES: [AtomicI64; NB] = [const { AtomicI64::new(0) }; NB];
static BUCKET_COUNT: [AtomicI64; NB] = [const { AtomicI64::new(0) }; NB];
const NE: usize = 513;
static EXACT_BYTES: [AtomicI64; NE] = [const { AtomicI64::new(0) }; NE];
static EXACT_COUNT: [AtomicI64; NE] = [const { AtomicI64::new(0) }; NE];
#[inline]
fn ebucket(size: usize) -> usize { if size <= 512 { size } else { 512 } }

#[inline]
fn bucket(size: usize) -> usize {
    if size <= 64 {
        size
    } else if size <= 512 {
        64 + (size - 1) / 16
    } else if size <= 4096 {
        96 + (size - 1) / 64
    } else {
        let b = 160 + (size - 1) / 256;
        if b >= NB { NB - 1 } else { b }
    }
}

#[inline]
fn bucket_label(b: usize) -> String {
    if b <= 64 {
        format!("{b}B")
    } else if b < 96 {
        format!("{}..{}B", 16 * (b - 64) + 1, 16 * (b - 64) + 16)
    } else if b < 160 {
        format!("{}..{}B", 64 * (b - 96) + 1, 64 * (b - 96) + 64)
    } else if b == NB - 1 {
        ">64K".to_string()
    } else {
        format!("{}..{}B", 256 * (b - 160) + 1, 256 * (b - 160) + 256)
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        LIVE_COUNT.fetch_add(1, Ordering::Relaxed);
        let b = bucket(layout.size());
        BUCKET_BYTES[b].fetch_add(layout.size() as i64, Ordering::Relaxed);
        BUCKET_COUNT[b].fetch_add(1, Ordering::Relaxed);
        let e = ebucket(layout.size());
        EXACT_BYTES[e].fetch_add(layout.size() as i64, Ordering::Relaxed);
        EXACT_COUNT[e].fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        LIVE_COUNT.fetch_sub(1, Ordering::Relaxed);
        let b = bucket(layout.size());
        BUCKET_BYTES[b].fetch_sub(layout.size() as i64, Ordering::Relaxed);
        BUCKET_COUNT[b].fetch_sub(1, Ordering::Relaxed);
        let e = ebucket(layout.size());
        EXACT_BYTES[e].fetch_sub(layout.size() as i64, Ordering::Relaxed);
        EXACT_COUNT[e].fetch_sub(1, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size.saturating_sub(layout.size()) as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        let ob = bucket(layout.size());
        let nb = bucket(new_size);
        BUCKET_BYTES[ob].fetch_sub(layout.size() as i64, Ordering::Relaxed);
        BUCKET_COUNT[ob].fetch_sub(1, Ordering::Relaxed);
        BUCKET_BYTES[nb].fetch_add(new_size as i64, Ordering::Relaxed);
        BUCKET_COUNT[nb].fetch_add(1, Ordering::Relaxed);
        let oe = ebucket(layout.size());
        let ne = ebucket(new_size);
        EXACT_BYTES[oe].fetch_sub(layout.size() as i64, Ordering::Relaxed);
        EXACT_COUNT[oe].fetch_sub(1, Ordering::Relaxed);
        EXACT_BYTES[ne].fetch_add(new_size as i64, Ordering::Relaxed);
        EXACT_COUNT[ne].fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        LIVE_COUNT.fetch_add(1, Ordering::Relaxed);
        let b = bucket(layout.size());
        BUCKET_BYTES[b].fetch_add(layout.size() as i64, Ordering::Relaxed);
        BUCKET_COUNT[b].fetch_add(1, Ordering::Relaxed);
        let e = ebucket(layout.size());
        EXACT_BYTES[e].fetch_add(layout.size() as i64, Ordering::Relaxed);
        EXACT_COUNT[e].fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Default)]
struct Snap {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    live: i64,
    live_count: i64,
}
fn snap() -> Snap {
    Snap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
        live: LIVE_BYTES.load(Ordering::Relaxed),
        live_count: LIVE_COUNT.load(Ordering::Relaxed),
    }
}
fn diff(a: Snap, b: Snap) -> Snap {
    Snap {
        calls: b.calls.saturating_sub(a.calls),
        bytes: b.bytes.saturating_sub(a.bytes),
        reallocs: b.reallocs.saturating_sub(a.reallocs),
        live: b.live - a.live,
        live_count: b.live_count - a.live_count,
    }
}

fn bucket_snap() -> ([i64; NB], [i64; NB]) {
    let mut b = [0i64; NB];
    let mut c = [0i64; NB];
    for i in 0..NB {
        b[i] = BUCKET_BYTES[i].load(Ordering::Relaxed);
        c[i] = BUCKET_COUNT[i].load(Ordering::Relaxed);
    }
    (b, c)
}

fn exact_snap() -> ([i64; NE], [i64; NE]) {
    let mut b = [0i64; NE];
    let mut c = [0i64; NE];
    for i in 0..NE {
        b[i] = EXACT_BYTES[i].load(Ordering::Relaxed);
        c[i] = EXACT_COUNT[i].load(Ordering::Relaxed);
    }
    (b, c)
}

fn print_exact(before: &([i64; NE], [i64; NE]), top: usize) {
    let after = exact_snap();
    let mut rows: Vec<(usize, i64, i64)> = Vec::new();
    for i in 0..NE {
        let db = after.0[i] - before.0[i];
        let dc = after.1[i] - before.1[i];
        if db > 0 || dc > 0 {
            rows.push((i, db, dc));
        }
    }
    rows.sort_by_key(|r| -r.1);
    for (i, db, dc) in rows.into_iter().take(top) {
        let label = if i == 512 { ">512B".to_string() } else { format!("{i}B") };
        println!("    exact {:>7}: {:>9} B / {:>6} live", label, db, dc);
    }
}

fn print_buckets(before: &([i64; NB], [i64; NB]), top: usize) {
    let after = bucket_snap();
    let mut rows: Vec<(usize, i64, i64)> = Vec::new();
    for i in 0..NB {
        let db = after.0[i] - before.0[i];
        let dc = after.1[i] - before.1[i];
        if db > 0 || dc > 0 {
            rows.push((i, db, dc));
        }
    }
    rows.sort_by_key(|r| -r.1);
    for (i, db, dc) in rows.into_iter().take(top) {
        println!("    bucket {:>10}: {:>9} B / {:>6} live", bucket_label(i), db, dc);
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}
fn fnv_u64(h: &mut u64, v: u64) {
    fnv(h, &v.to_le_bytes());
}

fn digest_sheet(sheet: &css::StyleSheet) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for r in sheet.rules() {
        fnv_u64(&mut h, r.order as u64);
        fnv_u64(&mut h, r.selectors.len() as u64);
        for s in &r.selectors {
            fnv_u64(&mut h, s.parts.len() as u64);
            for (comb, c) in &s.parts {
                fnv_u64(&mut h, match comb { None => 0, Some(css::Combinator::Descendant) => 1, Some(css::Combinator::Child) => 2, Some(css::Combinator::NextSibling) => 3, Some(css::Combinator::SubsequentSibling) => 4 });
                fnv_u64(&mut h, c.universal as u64);
                fnv_u64(&mut h, c.parent as u64);
                fnv_u64(&mut h, c.scope as u64);
                if let Some(t) = &c.tag { fnv(&mut h, t.as_bytes()); }
                if let Some(t) = &c.id { fnv(&mut h, t.as_bytes()); }
                if let Some(t) = &c.pseudo_element { fnv(&mut h, t.as_bytes()); }
                fnv_u64(&mut h, c.classes.len() as u64);
                for cl in &c.classes { fnv(&mut h, cl.as_bytes()); }
                fnv_u64(&mut h, c.attrs.len() as u64);
                for a in &c.attrs {
                    fnv(&mut h, a.name.as_bytes());
                    fnv(&mut h, a.value.as_bytes());
                    fnv_u64(&mut h, match a.op { None => 0, Some(css::AttrOp::Equals) => 1, Some(css::AttrOp::Includes) => 2, Some(css::AttrOp::DashMatch) => 3, Some(css::AttrOp::Prefix) => 4, Some(css::AttrOp::Suffix) => 5, Some(css::AttrOp::Substring) => 6 });
                    fnv_u64(&mut h, a.case_insensitive as u64);
                }
                fnv_u64(&mut h, c.pseudos.len() as u64);
                for p in &c.pseudos {
                    fnv(&mut h, format!("{p:?}").as_bytes());
                }
            }
        }
        fnv_u64(&mut h, r.declarations.len() as u64);
        for d in &r.declarations {
            fnv(&mut h, d.property.as_bytes());
            fnv(&mut h, d.value.as_bytes());
            fnv_u64(&mut h, d.important as u64);
        }
    }
    h
}

fn digest_styles(styles: &[css::ComputedStyle]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for s in styles {
        for (k, v) in s.iter() {
            fnv(&mut h, k.as_bytes());
            fnv(&mut h, b"=");
            fnv(&mut h, v.as_bytes());
            fnv(&mut h, b";");
        }
        fnv(&mut h, b"|");
    }
    h
}

fn digest_vis(res: &css::scrape::VisScanResult<'_>) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for r in &res.rules {
        for s in &r.selectors {
            fnv(&mut h, s.selector.as_bytes());
            fnv(&mut h, s.compound.as_bytes());
            fnv(&mut h, format!("{:?}", s.subject).as_bytes());
        }
        if let Some(d) = r.display { fnv(&mut h, d.value.as_bytes()); fnv_u64(&mut h, d.important as u64); }
        if let Some(d) = r.visibility { fnv(&mut h, d.value.as_bytes()); fnv_u64(&mut h, d.important as u64); }
    }
    for i in &res.imports {
        fnv(&mut h, i.url.as_bytes());
        fnv(&mut h, i.resolved.as_bytes());
        fnv(&mut h, i.media.as_bytes());
        fnv_u64(&mut h, i.media_matches as u64);
    }
    fnv_u64(&mut h, res.nested_unresolved as u64);
    h
}

struct CapStat {
    vecs: usize,
    cap: usize,
    len: usize,
    str_cap: usize,
    str_len: usize,
    str_count: usize,
    // category: (vecs, cap, len, elem_size)
    cat: [usize; 9 * 4],
}

impl CapStat {
    fn new() -> Self {
        Self { vecs: 0, cap: 0, len: 0, str_cap: 0, str_len: 0, str_count: 0, cat: [0; 36] }
    }
    fn vec<T>(&mut self, v: &Vec<T>) {
        self.vecs += 1;
        self.cap += v.capacity();
        self.len += v.len();
    }
    fn cat<T>(&mut self, c: usize, v: &Vec<T>) {
        let b = c * 4;
        self.cat[b] += 1;
        self.cat[b + 1] += v.capacity();
        self.cat[b + 2] += v.len();
        self.cat[b + 3] = std::mem::size_of::<T>();
    }
    fn s(&mut self, s: &String) {
        self.str_count += 1;
        self.str_cap += s.capacity();
        self.str_len += s.len();
    }
    fn print(&self) {
        let names = ["rules", "selectors", "decls", "parts", "classes", "attrs", "pseudos", "pseudo_lists", "media_q"];
        for (i, n) in names.iter().enumerate() {
            let b = i * 4;
            if self.cat[b] > 0 {
                let slack = self.cat[b + 1] - self.cat[b + 2];
                println!("    vec {:<12}: {} vecs cap {} len {} slack {} elems = {} B",
                    n, self.cat[b], self.cat[b + 1], self.cat[b + 2], slack, slack * self.cat[b + 3]);
            }
        }
    }
}

fn sheet_caps(sheet: &css::StyleSheet) -> CapStat {
    let mut st = CapStat::new();
    st.vec(&sheet.rules);
    st.cat(0, &sheet.rules);
    for r in &sheet.rules {
        st.vec(&r.selectors);
        st.cat(1, &r.selectors);
        st.vec(&r.declarations);
        st.cat(2, &r.declarations);
        for d in &r.declarations {
            st.s(&d.property);
            st.s(&d.value);
        }
        for s in &r.selectors {
            st.vec(&s.parts);
            st.cat(3, &s.parts);
            for (_, c) in &s.parts {
                if let Some(t) = &c.tag { st.s(t); }
                if let Some(t) = &c.id { st.s(t); }
                if let Some(t) = &c.pseudo_element { st.s(t); }
                st.vec(&c.classes);
                st.cat(4, &c.classes);
                for cl in &c.classes { st.s(cl); }
                st.vec(&c.attrs);
                st.cat(5, &c.attrs);
                for a in &c.attrs { st.s(&a.name); st.s(&a.value); }
                st.vec(&c.pseudos);
                st.cat(6, &c.pseudos);
                for p in &c.pseudos {
                    match p {
                        css::Pseudo::Is(v) | css::Pseudo::Where(v) | css::Pseudo::Not(v) | css::Pseudo::Has(v) => { st.vec(v); st.cat(7, v); }
                        css::Pseudo::Dynamic(s) => st.s(s),
                        _ => {}
                    }
                }
            }
        }
    }
    st
}


fn rule_index_stats(sheet: &css::StyleSheet) -> (usize, usize, usize, usize, usize, usize, usize, usize, usize, usize) {
    let mut tag = 0usize; let mut id = 0usize; let mut class = 0usize; let mut attr = 0usize;
    let mut ptag = 0usize; let mut pid = 0usize; let mut pclass = 0usize; let mut pattr = 0usize;
    let mut any = 0usize; let mut never = 0usize;
    for r in &sheet.rules {
        for sel in &r.selectors {
            let Some((_, subj)) = sel.parts.last() else { any += 1; continue; };
            if subj.pseudo_element.is_some() || subj.parent { never += 1; continue; }
            if subj.tag.is_some() { tag += 1; }
            else if subj.id.is_some() { id += 1; }
            else if !subj.classes.is_empty() { class += 1; }
            else if let Some(a) = subj.attrs.first() {
                if a.name.bytes().all(|b| !b.is_ascii_uppercase()) { attr += 1; } else { any += 1; }
            } else {
                let last = sel.parts.len() - 1;
                let mut keyed = false;
                if last > 0 && sel.parts[last].0 == Some(css::Combinator::Child) {
                    let left = &sel.parts[last - 1].1;
                    if left.pseudo_element.is_none() && !left.parent {
                        if left.tag.is_some() { ptag += 1; keyed = true; }
                        else if left.id.is_some() { pid += 1; keyed = true; }
                        else if !left.classes.is_empty() { pclass += 1; keyed = true; }
                        else if let Some(a) = left.attrs.first() {
                            if a.name.bytes().all(|b| !b.is_ascii_uppercase()) { pattr += 1; keyed = true; }
                        }
                    }
                }
                if !keyed { any += 1; }
            }
        }
    }
    (tag, id, class, attr, ptag, pid, pclass, pattr, any, never)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 7 {
        eprintln!("usage: w473a_profile <hn.css> <hn.html> <1mb.css> <1mb.html> <gh.css> <gh.html>");
        std::process::exit(2);
    }
    let fixtures = [
        ("HN", &args[1], &args[2]),
        ("1MB", &args[3], &args[4]),
        ("GITHUB", &args[5], &args[6]),
    ];

    println!("## struct sizes");
    println!(
        "Declaration={} StyleRule={} Selector={} Compound={} AttrSelector={} Pseudo={} MediaQuery={} ComputedStyle={} VisRule={} VisSelector={} VisDecl={} VisImport={} VisScanResult={}",
        std::mem::size_of::<css::Declaration>(),
        std::mem::size_of::<css::StyleRule>(),
        std::mem::size_of::<css::Selector>(),
        std::mem::size_of::<css::Compound>(),
        std::mem::size_of::<css::AttrSelector>(),
        std::mem::size_of::<css::Pseudo>(),
        std::mem::size_of::<css::MediaQuery>(),
        std::mem::size_of::<css::ComputedStyle>(),
        std::mem::size_of::<css::scrape::VisRule>(),
        std::mem::size_of::<css::scrape::VisSelector>(),
        std::mem::size_of::<css::scrape::VisDecl>(),
        std::mem::size_of::<css::scrape::VisImport>(),
        std::mem::size_of::<css::scrape::VisScanResult>(),
    );
    println!("StyleSheet={} WritingMode={} Option<VisDecl>={}",
        std::mem::size_of::<css::StyleSheet>(),
        std::mem::size_of::<css::logical::WritingMode>(),
        std::mem::size_of::<Option<css::scrape::VisDecl>>());

    // ---- startup: first cascade with an author property initializes the interner ----
    {
        let doc = dom::parse_html("<div style='--w473a-author: 1; color: red'>x</div>");
        let sheet = css::StyleSheet::parse("div { --w473a-author: 2; display: block }").unwrap();
        let s0 = snap();
        let t0 = Instant::now();
        let st = css::compute_document_styles(&doc, &[sheet]);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        let s1 = snap();
        let d = diff(s0, s1);
        println!(
            "## startup: first cascade (author prop -> interner init) {:.4} ms, alloc {} calls / {} B / {} reallocs, live {} B ({} allocs)",
            dt, d.calls, d.bytes, d.reallocs, d.live, d.live_count
        );
        std::hint::black_box(&st);
        let sheet2 = css::StyleSheet::parse("div { --w473a-author: 3; display: block }").unwrap();
        let t0 = Instant::now();
        let st2 = css::compute_document_styles(&doc, &[sheet2]);
        let dt2 = t0.elapsed().as_secs_f64() * 1000.0;
        println!("## startup: second cascade (interner warm) {:.4} ms", dt2);
        std::hint::black_box(&st2);
    }

    for (name, css_path, html_path) in fixtures {
        let css_text = std::fs::read_to_string(css_path).expect("css");
        let html = std::fs::read_to_string(html_path).expect("html");
        println!("\n## fixture {name}: css {} B, html {} B", css_text.len(), html.len());

        // ---- eager parse ----
        let b0 = exact_snap();
        let mut parse_ms = f64::MAX;
        let mut d = Snap::default();
        let mut sheet_opt = None;
        for it in 0..5 {
            let s0 = snap();
            let t0 = cpu_ns();
            let sh = css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager).0;
            let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
            let s1 = snap();
            if it == 0 { d = diff(s0, s1); sheet_opt = Some(sh); } else { drop(sh); }
            if dt < parse_ms { parse_ms = dt; }
        }
        let sheet = sheet_opt.unwrap();
        let caps = sheet_caps(&sheet);
        let mut rules = 0usize;
        let mut sels = 0usize;
        let mut decls = 0usize;
        let mut parts = 0usize;
        let mut compounds = 0usize;
        let mut attrs = 0usize;
        let mut pseudos = 0usize;
        let mut str_bytes = 0usize;
        let mut max_decls = 0usize;
        let mut over8 = 0usize;
        let mut over16 = 0usize;
        let mut over32 = 0usize;
        let mut max_sels = 0usize;
        let mut max_parts = 0usize;
        let mut max_classes = 0usize;
        let mut max_plist = 0usize;
        for r in &sheet.rules {
            rules += 1;
            sels += r.selectors.len();
            decls += r.declarations.len();
            max_decls = max_decls.max(r.declarations.len());
            if r.declarations.len() > 8 { over8 += 1; }
            if r.declarations.len() > 16 { over16 += 1; }
            if r.declarations.len() > 32 { over32 += 1; }
            max_sels = max_sels.max(r.selectors.len());
            for d in &r.declarations {
                str_bytes += d.property.len() + d.value.len();
            }
            for s in &r.selectors {
                parts += s.parts.len();
                max_parts = max_parts.max(s.parts.len());
                for (_, c) in &s.parts {
                    compounds += 1;
                    attrs += c.attrs.len();
                    pseudos += c.pseudos.len();
                    max_classes = max_classes.max(c.classes.len());
                    for p in &c.pseudos {
                        match p {
                            css::Pseudo::Is(v) | css::Pseudo::Where(v) | css::Pseudo::Not(v) | css::Pseudo::Has(v) => max_plist = max_plist.max(v.len()),
                            _ => {}
                        }
                    }
                    if let Some(t) = &c.tag { str_bytes += t.len(); }
                    if let Some(t) = &c.id { str_bytes += t.len(); }
                    if let Some(t) = &c.pseudo_element { str_bytes += t.len(); }
                    for cl in &c.classes { str_bytes += cl.len(); }
                    for a in &c.attrs { str_bytes += a.name.len() + a.value.len(); }
                    for p in &c.pseudos {
                        if let css::Pseudo::Dynamic(s) = p { str_bytes += s.len(); }
                    }
                }
            }
        }
        println!(
            "parse eager: {:.3} ms; {} rules / {} sel / {} decl / {} parts / {} compounds / {} attrs / {} pseudos; alloc {} calls / {} B / {} reallocs; live {} B ({} allocs)",
            parse_ms, rules, sels, decls, parts, compounds, attrs, pseudos,
            d.calls, d.bytes, d.reallocs, d.live, d.live_count
        );
        println!("  max decls/rule {} (rules >8: {}, >16: {}, >32: {}), max sels/rule {}, max parts {}, max classes {}, max pseudo-list {}",
            max_decls, over8, over16, over32, max_sels, max_parts, max_classes, max_plist);
        println!(
            "  retained strings {} B; vec cap/len {}/{} ({} vecs, slack {} elems); string cap/len {}/{} ({} strings, slack {} B)",
            str_bytes, caps.cap, caps.len, caps.vecs, caps.cap - caps.len,
            caps.str_cap, caps.str_len, caps.str_count, caps.str_cap - caps.str_len
        );
        caps.print();
        let (rt, ri, rc, ra, rpt, rpi, rpc, rpa, rany, rnever) = rule_index_stats(&sheet);
        let ri_bytes = (rt + ri + rc + ra + rpt + rpi + rpc + rpa) * 24 + rany * 4;
        println!("  rule index: tag {} id {} class {} attr {} parent_tag {} parent_id {} parent_class {} parent_attr {} any {} never {}; entries {} B (any heap if >4: {} B)",
            rt, ri, rc, ra, rpt, rpi, rpc, rpa, rany, rnever, ri_bytes, if rany > 4 { rany * 4 } else { 0 });
        println!("  digest sheet {:016x}", digest_sheet(&sheet));
        print_exact(&b0, 12);

        // ---- visibility scan ----
        let opts = css::scrape::VisScanOptions::default();
        let vb0 = exact_snap();
        let mut vis_ms = f64::MAX;
        let mut vd = Snap::default();
        let mut vis_opt = None;
        for it in 0..5 {
            let vs0 = snap();
            let vt0 = cpu_ns();
            let vr = css::scrape::scan_visibility_rules_with(&css_text, &opts);
            let dt = (cpu_ns() - vt0) as f64 / 1_000_000.0;
            let vs1 = snap();
            if it == 0 { vd = diff(vs0, vs1); vis_opt = Some(vr); } else { drop(vr); }
            if dt < vis_ms { vis_ms = dt; }
        }
        let vis = vis_opt.unwrap();
        let vis_sels: usize = vis.rules.iter().map(|r| r.selectors.len()).sum();
        println!(
            "vis scan: {:.3} ms; {} rules / {} sel / {} imports; alloc {} calls / {} B / {} reallocs; live {} B ({} allocs); digest {:016x}",
            vis_ms, vis.rules.len(), vis_sels, vis.imports.len(),
            vd.calls, vd.bytes, vd.reallocs, vd.live, vd.live_count, digest_vis(&vis)
        );
        print_exact(&vb0, 6);

        // ---- cascade / computed styles ----
        let doc = dom::parse_html(&html);
        let elems = (0..doc.arena.len() as u32)
            .filter(|&i| doc.node(dom::node::NodeId(i)).is_some_and(|n| n.is_element()))
            .count();
        let cb0 = exact_snap();
        let mut comp_ms = f64::MAX;
        let mut cd = Snap::default();
        let mut styles_opt = None;
        for it in 0..5 {
            let cs0 = snap();
            let ct0 = cpu_ns();
            let st = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            let dt = (cpu_ns() - ct0) as f64 / 1_000_000.0;
            let cs1 = snap();
            if it == 0 { cd = diff(cs0, cs1); styles_opt = Some(st); } else { drop(st); }
            if dt < comp_ms { comp_ms = dt; }
        }
        let styles = styles_opt.unwrap();
        let mut entries = 0usize;
        let mut nonempty = 0usize;
        let mut vlen = [0usize; 5]; // <=14, 15..22, 23..32, 33..64, >64
        for s in &styles {
            let n = s.iter().count();
            entries += n;
            if n > 0 { nonempty += 1; }
            for (_, v) in s.iter() {
                let l = v.len();
                if l <= 14 { vlen[0] += 1; }
                else if l <= 22 { vlen[1] += 1; }
                else if l <= 32 { vlen[2] += 1; }
                else if l <= 64 { vlen[3] += 1; }
                else { vlen[4] += 1; }
            }
        }
        println!(
            "cascade: {:.3} ms; {} nodes / {} elems / {} nonempty styles / {} entries; alloc {} calls / {} B / {} reallocs; live {} B ({} allocs); digest {:016x}",
            comp_ms, doc.arena.len(), elems, nonempty, entries,
            cd.calls, cd.bytes, cd.reallocs, cd.live, cd.live_count, digest_styles(&styles)
        );
        println!("  value len <=14:{} 15..22:{} 23..32:{} 33..64:{} >64:{}", vlen[0], vlen[1], vlen[2], vlen[3], vlen[4]);
        print_exact(&cb0, 12);

        // ---- baseline cascade with no sheets (isolates cascade overhead) ----
        let bb0 = exact_snap();
        let mut base_ms = f64::MAX;
        let mut bd = Snap::default();
        let mut base_opt = None;
        for it in 0..5 {
            let bs0 = snap();
            let bt0 = cpu_ns();
            let b = css::compute_document_styles(&doc, &[]);
            let dt = (cpu_ns() - bt0) as f64 / 1_000_000.0;
            let bs1 = snap();
            if it == 0 { bd = diff(bs0, bs1); base_opt = Some(b); } else { drop(b); }
            if dt < base_ms { base_ms = dt; }
        }
        let base = base_opt.unwrap();
        println!(
            "cascade baseline (no sheets): {:.3} ms; alloc {} calls / {} B / {} reallocs; live {} B",
            base_ms, bd.calls, bd.bytes, bd.reallocs, bd.live
        );
        print_exact(&bb0, 8);
        std::hint::black_box(&base);
        std::hint::black_box(&styles);
        std::hint::black_box(&sheet);
        std::hint::black_box(&vis);
    }
}
