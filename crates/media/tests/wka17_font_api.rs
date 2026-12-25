//! KYVELIX-WKA17: artifact-shaped Font Loading API lifecycle test.
//!
//! Reproduces, at the crate boundary, what a page does to the engine:
//!
//! 1. the document parses `@font-face` rules (registered as CSS-connected
//!    faces — extraction mode must NOT fetch here, W434),
//! 2. the page awaits `document.fonts.ready` (the explicit CSS trigger),
//! 3. the engine performs the planned requests and reports each result,
//! 4. `ready` settles, `loading`/`loadingdone` fire in order, and
//!    `document.fonts.check()` flips from false to true for the family.
//!
//! It also pins the two coherence rules: `check()` agrees with the persona
//! list (W770A — an unknown family is available, a shorthand without a size
//! throws), and a page that never loads a font never produces a request.

use media::fonts::{
    FontEvent, FontFace, FontFaceDescriptor, FontFaceSet, FontFaceStatus, FontLoadPlan, FontMode,
    FontPolicy, SettleOutcome, MAX_FONT_FACES_PER_BATCH,
};

fn stylesheet_face(family: &str, url: &str) -> FontFace {
    FontFace::from_stylesheet(
        family,
        &format!("url({url}) format('woff2')"),
        FontFaceDescriptor::default(),
    )
}

fn run_batch(set: &mut FontFaceSet, plan: &FontLoadPlan, bytes: usize) {
    for id in &plan.face_ids {
        assert!(set.settle(*id, SettleOutcome::Loaded, bytes));
    }
}

#[test]
fn wka17_page_awaiting_fonts_ready_proceeds_instead_of_hanging() {
    let mut set = FontFaceSet::new();
    assert_eq!(set.policy().mode, FontMode::Extraction);

    // 1. The parser hands the document's @font-face rules to the set.
    assert_eq!(
        set.register_stylesheet_faces(vec![
            stylesheet_face("Foo", "/foo.woff2"),
            stylesheet_face("Bar", "/bar-700.woff2"),
        ]),
        2
    );
    // Extraction mode: registration is not a fetch and does not start loading.
    assert!(set.take_pending_fetches().is_empty());
    assert_eq!(set.loading_count(), 0);
    assert_eq!(set.status(), "loading"); // the document is still loading
    assert!(set.drain_events().is_empty());

    // 2. The page awaits document.fonts.ready.
    let plan = set.request_ready();
    assert_eq!(plan.fetches.len(), 2);
    assert_eq!(plan.fetches[0].url, "/foo.woff2");
    assert_eq!(plan.fetches[1].url, "/bar-700.woff2");
    assert_eq!(set.drain_events(), vec![FontEvent::Loading]);
    assert!(!set.ready_settled());
    let pending = set.take_pending_fetches();
    assert_eq!(pending.len(), 2, "each started face yields one request");

    // 3. The caller performs the requests and reports the results.
    run_batch(&mut set, &plan, 4096);
    assert_eq!(set.drain_events(), vec![FontEvent::LoadingDone]);
    // `ready` waits for the document too: it settles once the load event has
    // fired and the batch has drained, so the page's await proceeds.
    assert!(!set.ready_settled());
    set.document_finished_loading();
    assert!(set.ready_settled(), "ready settles, the page proceeds");
    assert_eq!(set.status(), "loaded");
    assert_eq!(set.loading_count(), 0);

    // 4. The faces are visible and check() now agrees.
    assert_eq!(set.size(), 2);
    assert_eq!(set.families(), vec!["bar".to_string(), "foo".to_string()]);
    for face in set.iter() {
        assert_eq!(face.status(), FontFaceStatus::Loaded);
        assert_eq!(face.loaded_bytes(), 4096);
        assert_eq!(face.display().as_str(), "auto");
        assert_eq!(face.unicode_range(), "U+0-10FFFF");
    }
    assert!(set.check("14px Foo", None).unwrap());
    // A second ready await is a no-op: nothing is left to load.
    assert!(set.request_ready().is_empty());
    assert!(set.take_pending_fetches().is_empty());
}

#[test]
fn wka17_page_that_never_asks_never_fetches() {
    let mut set = FontFaceSet::new();
    set.set_system_families(vec!["Arial".to_string()]);
    set.register_stylesheet_faces(vec![stylesheet_face("Foo", "/foo.woff2")]);
    // Parsing, adding, and finishing the document: no request, no event.
    assert!(set.add(FontFace::new("Late", "url(/late.woff2)")));
    set.document_finished_loading();
    assert!(set.ready_settled());
    assert!(set.take_pending_fetches().is_empty());
    assert!(set.drain_events().is_empty());
    assert_eq!(set.loading_count(), 0);

    // check() stays coherent: the persona's family is available, the
    // registered-but-unloaded set family is not, an unknown one is.
    assert!(set.check("14px Arial", None).unwrap());
    assert!(!set.check("14px Foo", None).unwrap());
    assert!(set.check("14px NoSuchFontXYZQ", None).unwrap());
    assert!(set.check("14px sans-serif, Arial", None).unwrap());
    assert!(set.check("Arial", None).is_err());
    assert!(set.check("14px", None).is_err());
}

#[test]
fn wka17_explicit_font_face_load_is_bounded_and_fetches() {
    let mut set = FontFaceSet::new();
    let mut face = FontFace::new("User", "url(/user.woff2) format('woff2')");
    assert!(set.add(face.clone()));
    assert!(set.take_pending_fetches().is_empty());

    // The page calls FontFace.load() itself.
    let req = face.load().unwrap().expect("explicit load fetches");
    assert_eq!(req.url, "/user.woff2");
    assert_eq!(req.max_bytes, media::MAX_FONT_SOURCE_BYTES);
    face.settle_loaded(512);
    assert_eq!(face.status(), FontFaceStatus::Loaded);
    assert_eq!(face.loaded_state(), media::LoadedState::Fulfilled);

    // drive one batch through the set too, to prove the bound
    set.register_stylesheet_faces(
        (0..MAX_FONT_FACES_PER_BATCH + 4)
            .map(|i| stylesheet_face(&format!("F{i}"), &format!("/f{i}.woff2")))
            .collect::<Vec<_>>(),
    );
    let plan = set.request_ready();
    assert_eq!(plan.fetches.len(), MAX_FONT_FACES_PER_BATCH);
    assert_eq!(plan.skipped_by_cap, 4);
    assert_eq!(set.loading_count(), MAX_FONT_FACES_PER_BATCH);
}

#[test]
fn wka17_render_policy_is_opt_in_and_extraction_is_never_eager() {
    // Render policy is the full_compat arm: a stylesheet registration starts
    // the face without a page request.
    let mut set = FontFaceSet::with_policy(FontPolicy::render());
    assert!(set.policy().allows_implicit_load());
    assert_eq!(
        set.register_stylesheet_faces(vec![stylesheet_face("Eager", "/eager.woff2")]),
        1
    );
    let pending = set.take_pending_fetches();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].url, "/eager.woff2");
    let id = set.iter().next().unwrap().id();
    assert!(set.settle(id, SettleOutcome::Loaded, 128));
    assert!(!set.ready_settled(), "the document is still loading");
    set.document_finished_loading();
    assert!(set.ready_settled());

    // Extraction policy is the same call with zero requests.
    let mut lazy = FontFaceSet::new();
    lazy.register_stylesheet_faces(vec![stylesheet_face("Lazy", "/lazy.woff2")]);
    assert!(lazy.implicit_plan().is_empty());
    assert!(lazy.take_pending_fetches().is_empty());
    assert_eq!(lazy.loading_count(), 0);
    // ... while the explicit request still fetches it.
    assert_eq!(lazy.request_ready().fetches.len(), 1);
}
