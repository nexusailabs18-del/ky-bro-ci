//! KYVELIX-W553A: media lifecycle retention plateau + cache-bound tests.

use media::canvas2d::{
    Canvas2d, CanvasManager, MAX_CANVASES, MAX_CANVAS_BYTES, MAX_GRADIENTS, MAX_IMAGES,
    MAX_PATTERNS,
};
use media::gl::{GlContext, GlManager, MAX_CONTEXTS, MAX_CONTEXT_BYTES, MAX_RESOURCE_BYTES};
use media::{MediaStateRegistry, MAX_MEDIA_STATES};
use serde_json::json;

fn rss_kb() -> i64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: i64 = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4
}

#[test]
fn w553a_media_state_registry_owner_teardown_and_cap() {
    let mut reg = MediaStateRegistry::new();
    assert_eq!(reg.cap(), MAX_MEDIA_STATES);
    // 200 open/close cycles: every owner's states are freed at close.
    for cycle in 0..200u64 {
        let owner = cycle + 1;
        let mut ids = Vec::new();
        for _ in 0..8 {
            let id = reg.create(owner);
            reg.get_mut(id).unwrap().load_start();
            ids.push(id);
        }
        assert_eq!(reg.owner_len(owner), 8);
        assert!(reg.free(ids[0]));
        assert_eq!(reg.free_owner(owner), 7);
        assert_eq!(reg.owner_len(owner), 0);
        assert!(reg.is_empty());
    }
    assert_eq!(reg.clear(), 0);

    // Bounded even when nothing is ever freed.
    let mut reg = MediaStateRegistry::with_cap(64);
    for owner in 0..1000u64 {
        reg.create(owner);
    }
    assert_eq!(reg.len(), 64);
    assert!(reg.get(1).is_none());
    assert_eq!(reg.owner_len(999), 1);
    assert!(reg.close_owner(999) == 1);
    assert_eq!(reg.len(), 63);
}

#[test]
fn w553a_canvas_manager_owner_close_plateau() {
    let mut cm = CanvasManager::new();
    for owner in 0..300u64 {
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(cm.create_for(owner, 64, 64));
        }
        assert_eq!(cm.owner_len(owner), 4);
        assert_eq!(cm.close_owner(owner), 4);
        assert!(cm.is_empty());
        assert_eq!(cm.total_pixel_bytes(), 0);
    }

    // RSS plateau: repeated open/fill/close cycles with 300x150 canvases.
    let mut run = |cm: &mut CanvasManager| {
        for owner in 0..8u64 {
            let id = cm.create_for(owner, 300, 150);
            cm.call(id, "setFillStyle", &json!({"color": "#ff0000"}));
            cm.call(id, "fillRect", &json!({"x": 0, "y": 0, "w": 300, "h": 150}));
        }
        for owner in 0..8u64 {
            cm.close_owner(owner);
        }
        assert!(cm.is_empty());
    };
    for _ in 0..5 {
        run(&mut cm);
    }
    let r1 = rss_kb();
    for _ in 0..120 {
        run(&mut cm);
    }
    let r2 = rss_kb();
    eprintln!(
        "W553A_AFTER canvas owner-close: len={} rss_after_warm_kb={} rss_after_120_cycles_kb={} delta_kb={}",
        cm.len(),
        r1,
        r2,
        r2 - r1
    );
    assert!(
        r2 - r1 < 8192,
        "canvas open/close RSS did not plateau: {} -> {} kB",
        r1,
        r2
    );
}

#[test]
fn w553a_canvas_manager_bounds_leaked_canvases() {
    let mut cm = CanvasManager::new();
    for i in 0..(MAX_CANVASES as u64 + 50) {
        cm.call(0, "create", &json!({"w": 64, "h": 64, "owner": i}));
    }
    assert_eq!(cm.len(), MAX_CANVASES);
    assert_eq!(cm.call(0, "stats", &json!({}))["len"], MAX_CANVASES);
    assert!(cm.total_pixel_bytes() <= MAX_CANVAS_BYTES);

    // Byte budget: 2048x2048 = 16 MiB each; only 4 fit under 64 MiB.
    let mut cm = CanvasManager::new();
    let mut ids = Vec::new();
    for _ in 0..7 {
        ids.push(cm.call(0, "create", &json!({"w": 2048, "h": 2048}))["id"]
            .as_u64()
            .unwrap() as u32);
    }
    assert!(cm.len() <= 4, "len={}", cm.len());
    assert!(cm.total_pixel_bytes() <= MAX_CANVAS_BYTES);
    assert!(cm.get(ids[0]).is_none(), "oldest canvas must be evicted");
    assert!(cm.get(*ids.last().unwrap()).is_some());
    eprintln!(
        "W553A_AFTER canvas leaked-create cap: len={} bytes={} cap_bytes={}",
        cm.len(),
        cm.total_pixel_bytes(),
        MAX_CANVAS_BYTES
    );
    let before_clear = cm.len();
    assert_eq!(cm.clear(), before_clear);
    assert!(cm.is_empty());
}

#[test]
fn w553a_canvas2d_resource_caps() {
    let mut c = Canvas2d::new(64, 64);
    let px = vec![255u8; 16]; // 2x2 RGBA
    for _ in 0..(MAX_IMAGES * 3) {
        assert!(c.add_image(2, 2, &px).is_some());
    }
    assert_eq!(c.image_count(), MAX_IMAGES);
    assert!(c.image_bytes() <= media::canvas2d::MAX_IMAGE_BYTES);

    let img = c.add_image(2, 2, &px).unwrap();
    for _ in 0..(MAX_GRADIENTS * 2) {
        let h = match c.exec(media::canvas2d::CanvasOp::CreateLinearGradient(
            0.0, 0.0, 10.0, 0.0,
        )) {
            media::canvas2d::OpResult::Handle(h) => h,
            _ => panic!("expected gradient handle"),
        };
        c.exec(media::canvas2d::CanvasOp::AddColorStop(h, 0.0, "red".into()));
    }
    // Need a valid image handle for patterns (oldest image may be evicted).
    let handle = c.add_image(2, 2, &px).unwrap();
    let _ = img;
    for _ in 0..(MAX_PATTERNS * 2) {
        let h = match c.exec(media::canvas2d::CanvasOp::CreatePattern(
            handle,
            "repeat".into(),
        )) {
            media::canvas2d::OpResult::Handle(h) => h,
            _ => panic!("expected pattern handle"),
        };
        assert_ne!(h, 0);
    }
    let (images, gradients, patterns) = c.resource_counts();
    assert_eq!(images, MAX_IMAGES);
    assert_eq!(gradients, MAX_GRADIENTS);
    assert_eq!(patterns, MAX_PATTERNS);
    eprintln!(
        "W553A_AFTER canvas2d caps: images={images} image_bytes={} gradients={gradients} patterns={patterns}",
        c.image_bytes()
    );
}

#[test]
fn w553a_gl_manager_owner_close_plateau() {
    let mut gm = GlManager::new();
    for owner in 0..300u64 {
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(gm.create_for(owner, 64, 64));
        }
        assert_eq!(gm.owner_len(owner), 4);
        assert_eq!(gm.close_owner(owner), 4);
        assert!(gm.is_empty());
        assert_eq!(gm.total_bytes(), 0);
    }

    let mut run = |gm: &mut GlManager| {
        for owner in 0..8u64 {
            let id = gm.create_for(owner, 300, 150);
            gm.call(id, "clearColor", &json!({"v": [1.0, 0.0, 0.0, 1.0]}));
            gm.call(id, "clear", &json!({"mask": 0x4000}));
        }
        for owner in 0..8u64 {
            gm.close_owner(owner);
        }
        assert!(gm.is_empty());
    };
    for _ in 0..5 {
        run(&mut gm);
    }
    let r1 = rss_kb();
    for _ in 0..120 {
        run(&mut gm);
    }
    let r2 = rss_kb();
    eprintln!(
        "W553A_AFTER gl owner-close: len={} rss_after_warm_kb={} rss_after_120_cycles_kb={} delta_kb={}",
        gm.len(),
        r1,
        r2,
        r2 - r1
    );
    assert!(
        r2 - r1 < 8192,
        "gl open/close RSS did not plateau: {} -> {} kB",
        r1,
        r2
    );
}

#[test]
fn w553a_gl_manager_and_context_bounds() {
    let mut gm = GlManager::new();
    for i in 0..(MAX_CONTEXTS as u64 + 20) {
        gm.call(0, "create", &json!({"w": 64, "h": 64, "owner": i}));
    }
    assert_eq!(gm.len(), MAX_CONTEXTS);
    assert!(gm.total_bytes() <= MAX_CONTEXT_BYTES);
    assert_eq!(gm.call(0, "closeOwner", &json!({"owner": MAX_CONTEXTS as u64 + 19}))["freed"], 1);
    let before_clear = gm.len();
    assert_eq!(gm.clear(), before_clear);
    assert!(gm.is_empty());

    // Byte budget: 2048x2048 = 16 MiB each; 7 fit under 128 MiB, 9th evicts.
    let mut gm = GlManager::new();
    for _ in 0..9 {
        gm.call(0, "create", &json!({"w": 2048, "h": 2048}));
    }
    assert!(gm.len() <= 8, "len={}", gm.len());
    assert!(gm.total_bytes() <= MAX_CONTEXT_BYTES);
    eprintln!(
        "W553A_AFTER gl leaked-create cap: len={} bytes={} cap_bytes={}",
        gm.len(),
        gm.total_bytes(),
        MAX_CONTEXT_BYTES
    );

    // Per-context object-table caps (oldest evicted, no unbounded growth).
    let mut c = GlContext::new(64, 64);
    for _ in 0..700 {
        c.call("createBuffer", &json!({}));
    }
    for _ in 0..700 {
        c.call("createTexture", &json!({}));
    }
    for _ in 0..1100 {
        c.call("createProgram", &json!({}));
    }
    let (buffers, textures, programs) = c.object_counts();
    assert_eq!(buffers, media::gl::MAX_BUFFERS);
    assert_eq!(textures, media::gl::MAX_TEXTURES);
    assert_eq!(programs, media::gl::MAX_OBJECTS);

    // Resource byte cap: upload 1024x1024 (4 MiB) textures until OOM.
    let mut c = GlContext::new(64, 64);
    let mut saw_oom = false;
    for _ in 0..40 {
        let tex = c.call("createTexture", &json!({}))["id"].as_u64().unwrap() as u32;
        c.call("bindTexture", &json!({"target": 0x0DE1, "id": tex}));
        c.call(
            "texImage2D",
            &json!({"target": 0x0DE1, "width": 1024, "height": 1024}),
        );
        let e = c.call("getError", &json!({})).as_u64().unwrap_or(0);
        if e == 0x0505 {
            saw_oom = true;
            break;
        }
    }
    assert!(saw_oom, "expected OUT_OF_MEMORY once resource budget filled");
    assert!(c.resource_bytes() <= MAX_RESOURCE_BYTES);
    let oom_buf_ok = {
        // 1x1 context + 33 MiB single buffer upload is rejected.
        let mut c2 = GlContext::new(16, 16);
        let b = c2.call("createBuffer", &json!({}))["id"].as_u64().unwrap() as u32;
        c2.call("bindBuffer", &json!({"target": 0x8892, "id": b}));
        let big = vec![0u8; media::gl::MAX_BUFFER_BYTES + 1];
        c2.call(
            "bufferData",
            &json!({"target": 0x8892, "data": media::gl::b64::encode(&big)}),
        );
        c2.call("getError", &json!({})).as_u64().unwrap_or(0) == 0x0505
    };
    assert!(oom_buf_ok, "oversized buffer upload must be rejected");
    eprintln!(
        "W553A_AFTER gl context caps: buffers={buffers} textures={textures} programs={programs} resource_bytes={} cap={}",
        c.resource_bytes(),
        MAX_RESOURCE_BYTES
    );
}
