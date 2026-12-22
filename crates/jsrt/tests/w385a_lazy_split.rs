//! KYVELIX-W385A — lazy encoding/IDNA/entity tables through the engine seam.
//!
//! The prelude splitter lifts the eight tables into a separate chunk that is
//! compiled/installed only on the first table read. This pins the complete
//! path: compile (transformed main blob) -> install (host fn registered) ->
//! registry empty before use -> table functions work -> chunk loaded once.

use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeBytecode;

const FIXTURE: &str = r#"'use strict';
globalThis.__w385 = (function () {
  const __kyEncSingle = { 'IBM866': 'A0=FF' };
  const __kyEncDouble = { 'Big5': 'A2-A3=A246' };
  const __kyIdnaMapStr = '41-5a:m+20;80-9f:x';
  const __kyIdnaBidiStr = '41-5a:L';
  const __kyIdnaMarkStr = '300-36f';
  const __kyIdnaViramaStr = '94d-94d';
  const __kyIdnaJoinStr = 'ad-ad:T';
  const NAMED_ENTITIES = { "amp": "&", "notin": "\u2209" };
  let __kyIdnaMapT = null, __kyIdnaBidiT = null, __kyIdnaMarkT = null, __kyIdnaViramaT = null, __kyIdnaJoinT = null;
  function __kyIdnaRanges(str) { return str.split(';'); }
  function encProbe(enc) {
    const wide = Object.prototype.hasOwnProperty.call(__kyEncDouble, enc);
    const src = wide ? __kyEncDouble[enc] : __kyEncSingle[enc];
    return src;
  }
  function idnaProbe() {
    if (!__kyIdnaMapT) __kyIdnaMapT = __kyIdnaRanges(__kyIdnaMapStr);
    if (!__kyIdnaBidiT) __kyIdnaBidiT = __kyIdnaRanges(__kyIdnaBidiStr);
    if (!__kyIdnaMarkT) __kyIdnaMarkT = __kyIdnaRanges(__kyIdnaMarkStr);
    if (!__kyIdnaViramaT) __kyIdnaViramaT = __kyIdnaRanges(__kyIdnaViramaStr);
    if (!__kyIdnaJoinT) __kyIdnaJoinT = __kyIdnaRanges(__kyIdnaJoinStr);
    return [__kyIdnaMapT.length, __kyIdnaBidiT.length, __kyIdnaMarkT.length,
            __kyIdnaViramaT.length, __kyIdnaJoinT.length].join(',');
  }
  function entProbe() {
    const has = Object.prototype.hasOwnProperty;
    const body = 'notin', semi = true;
    if (semi && has.call(NAMED_ENTITIES, body)) return NAMED_ENTITIES[body];
    return 'none';
  }
  return { encProbe: encProbe, idnaProbe: idnaProbe, entProbe: entProbe };
})();"#;

#[test]
fn w385a_lazy_tables_load_on_first_use_and_preserve_values() {
    let rt = Runtime::with_options(RuntimeOptions::default()).expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    // The prelude's own sweep moves the host fn into the internal registry.
    let _ = ctx
        .eval_value(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'",
            "setup.js",
        )
        .expect("setup");
    let bc = PreludeBytecode::compile(&mut ctx, FIXTURE, "w385a-fixture.js").expect("compile");
    bc.install(&mut ctx).expect("install");

    let lazy_before = ctx
        .eval_value(
            "String(globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables === undefined)",
            "probe.js",
        )
        .expect("before probe")
        .to_display_string();
    assert_eq!(lazy_before, "true", "tables must not load at world init");

    // First table read loads the chunk; IDNA/entity readers all see values.
    let out = ctx
        .eval_value(
            "(function(){ return globalThis.__w385.encProbe('IBM866') + '|' + globalThis.__w385.encProbe('Big5') + '|' + globalThis.__w385.idnaProbe() + '|' + globalThis.__w385.entProbe(); })()",
            "use.js",
        )
        .expect("use")
        .to_display_string();
    assert_eq!(out, "A0=FF|A2-A3=A246|2,1,1,1,1|\u{2209}");

    let lazy_after = ctx
        .eval_value(
            "String(typeof globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables)",
            "probe-after.js",
        )
        .expect("after probe")
        .to_display_string();
    assert_eq!(lazy_after, "object", "chunk materialized once on first use");
}
