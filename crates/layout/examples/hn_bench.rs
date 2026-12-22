//! W395A: layout micro-bench on a saved real document (HN).
//! Usage: hn_bench <html-path> <css-path> [iters]
use std::time::Instant;

fn med(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html = std::fs::read_to_string(&args[1]).expect("html");
    let css_text = std::fs::read_to_string(&args[2]).unwrap_or_default();
    let iters: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(31);

    let t = Instant::now();
    let doc = dom::parse_html(&html);
    let parse_html_ms = t.elapsed().as_secs_f64() * 1e3;

    let t = Instant::now();
    let sheet = css::StyleSheet::parse(&css_text).unwrap();
    let parse_css_ms = t.elapsed().as_secs_f64() * 1e3;

    let mut cascade_ms = Vec::new();
    let mut layout_ms = Vec::new();
    let mut total_ms = Vec::new();
    let mut offset_ms = Vec::new();
    let mut first_ms = Vec::new();
    let mut styles;
    let mut tree = None;
    for it in 0..iters + 3 {
        let t = Instant::now();
        styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let c = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        let tr = layout::layout_with_viewport(&doc, &styles, 1280.0, 720.0);
        let l = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        let target = doc.document_element().unwrap();
        let _ = layout::offset::offset_geometry_for_node(target, &tr);
        let _ = layout::offset::bounding_client_rect_for_node(target, &tr);
        let o = t.elapsed().as_secs_f64() * 1e3;
        tree = Some(tr);
        if it >= 3 {
            cascade_ms.push(c);
            layout_ms.push(l);
            total_ms.push(c + l);
            offset_ms.push(o);
            first_ms.push(c + l + o);
        }
    }
    let tree = tree.unwrap();
    let nodes = doc.arena.len();
    let elems = (0..nodes as u32)
        .filter(|&i| doc.node(dom::node::NodeId(i)).is_some_and(|n| n.is_element()))
        .count();
    let boxes = tree.boxes.len();
    println!("nodes={} elems={} boxes={} rules={}", nodes, elems, boxes, sheet.rules.len());
    println!("parse_html={:.2}ms parse_css={:.2}ms", parse_html_ms, parse_css_ms);
    let mn = |v: Vec<f64>| v.iter().copied().fold(f64::INFINITY, f64::min);
    println!(
        "cascade med={:.2}min={:.2}ms layout med={:.2}min={:.2}ms total med={:.2}min={:.2}ms offset med={:.4}ms bridge-first med={:.2}min={:.2}ms",
        med(cascade_ms.clone()), mn(cascade_ms),
        med(layout_ms.clone()), mn(layout_ms.clone()),
        med(total_ms.clone()), mn(total_ms),
        med(offset_ms),
        med(first_ms.clone()), mn(first_ms)
    );

    // 20-node mutation: flip inline style on 20 elements, then cascade+layout.
    let mut ids: Vec<u32> = (0..nodes as u32)
        .filter(|&i| doc.node(dom::node::NodeId(i)).is_some_and(|n| n.is_element()))
        .take(20)
        .collect();
    let mut t_total = Vec::new();
    let mut t_c = Vec::new();
    let mut t_l = Vec::new();
    for k in 0..iters + 3 {
        {
            let mut d2 = dom::parse_html(&html);
            for (j, id) in ids.iter_mut().enumerate() {
                if let Some(n) = d2.node_mut(dom::node::NodeId(*id)) {
                    let _ = j;
                    n.set_attr("style", &format!("margin-left:{}px", (k + j) % 7));
                }
            }
            let t = Instant::now();
            let s2 = css::compute_document_styles(&d2, std::slice::from_ref(&sheet));
            let c = t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now();
            let _tr = layout::layout_with_viewport(&d2, &s2, 1280.0, 720.0);
            let l = t.elapsed().as_secs_f64() * 1e3;
            if k >= 3 {
                t_c.push(c);
                t_l.push(l);
                t_total.push(c + l);
            }
        }
        let _ = &ids;
    }
    println!(
        "20-node mutation: cascade={:.2}ms layout={:.2}ms total={:.2}ms",
        med(t_c),
        med(t_l),
        med(t_total)
    );
    let _ = ids.len();
}
