//! `Runtime.getProperties` — objectId enumeration (KYVELIX-WKA94).
//!
//! The Runtime handle registry (`__kyvelix_handles`, see `dispatch.rs`'s
//! evaluate / callFunctionOn arms) stores live page objects under numeric ids
//! that CDP exposes as `objectId = {"injectedScriptId":1,"id":N}`. Until WKA94
//! `Runtime.getProperties` was a **stub returning `{"result": []}`**, so no
//! client could enumerate a handle.
//!
//! That is not cosmetic. Puppeteer collects element handles for
//! `page.$$`/`$$eval` by `Runtime.getProperties` (cdp/JSHandle.js
//! `getProperties`, `ownProperties: true`), keeps every entry with
//! `enumerable: true` **and** a `value`, and then calls
//! `HandleIterator.transposeIterableHandle`, which stops as soon as
//! `properties.size === 0`. With the stub every collection iterated to `[]`,
//! so `page.$$eval('.item', els => els.length)` answered `0` → "Expected 2
//! items, got 0" (the last puppeteer failure on all three arms).
//!
//! Design: the enumeration runs **in the page realm** (a handle lives in the
//! realm that created it; `dispatch.rs` resolves that realm), and returns a
//! JSON string of *descriptors*. Everything here is engine-agnostic — the JS
//! only uses ES2020 + `Object.getOwnPropertyDescriptor`, and the Rust side is
//! a pure JSON→CDP shape conversion, so both the QuickJS and JSC backends and
//! every frame realm take the same path. Object-valued properties are
//! registered in the SAME registry the evaluate/callFunctionOn arms use, so a
//! client can hand them straight back to `Runtime.callFunctionOn` — that is
//! how `$$eval` feeds the collected elements to the page function.

use serde_json::{json, Map, Value};

/// Page-realm enumerator. `$ID$` = handle id, `$OPTS$` = JSON options
/// (`{own, accessorOnly, nonIndexed}`).
///
/// Returns a JSON **string** (never a live object) so the result crosses the
/// engine boundary identically under every backend; `{"missing":true}` means
/// "this realm does not know that handle" and lets `dispatch.rs` try another
/// realm.
const ENUMERATE_JS: &str = r#"(function(){
try {
  var I = globalThis[Symbol.for('kyvelix.internal')] || Object.create(null);
  var H = I.__kyvelix_handles;
  var ID = $ID$;
  if (!H || !(ID in H)) return '{"missing":true}';
  var OPTS = $OPTS$;
  var o = H[ID];
  function cls(v){ try { var s = Object.prototype.toString.call(v); return s.slice(8, -1) || 'Object'; } catch (e) { return 'Object'; } }
  function short(v){
    try {
      if (v === null) return 'null';
      if (typeof v === 'string') return v.length > 120 ? JSON.stringify(v.slice(0, 120)) : JSON.stringify(v);
      if (typeof v === 'function') return 'function ' + (v.name || '') + '() { [native code] }';
      if (typeof v !== 'object') return String(v);
      var nt = v.nodeType;
      if (typeof nt === 'number' && nt >= 1 && nt <= 12) {
        var s = '';
        try { s = (v.tagName ? String(v.tagName) : (v.nodeName ? String(v.nodeName) : '')).toLowerCase(); } catch (e) {}
        if (nt === 9) s = '#document';
        else if (nt === 11) s = '#document-fragment';
        else if (!s) s = 'node';
        try { if (v.id) s += '#' + v.id; } catch (e) {}
        try { var c = v.className; if (typeof c === 'string' && c) s += '.' + c.split(/\s+/).filter(Boolean).join('.'); } catch (e) {}
        return s;
      }
      if (Array.isArray(v)) return 'Array(' + v.length + ')';
      return cls(v);
    } catch (e) { return ''; }
  }
  function register(v){
    var id = (I.__kyvelix_next_handle || 0) + 1;
    I.__kyvelix_next_handle = id;
    if (id > 8192) { try { delete H[id - 8192]; } catch (e) {} }
    H[id] = v;
    return id;
  }
  function sub(v){
    try {
      var nt = v.nodeType;
      if (typeof nt === 'number' && nt >= 1 && nt <= 12) return 'node';
      if (Array.isArray(v)) return 'array';
      var c = cls(v);
      if (c === 'Array') return 'array';
      if (c === 'Date') return 'date';
      if (c === 'RegExp') return 'regexp';
      if (c === 'Map') return 'map';
      if (c === 'Set') return 'set';
      if (c === 'WeakMap') return 'weakmap';
      if (c === 'WeakSet') return 'weakset';
      if (c === 'Promise') return 'promise';
      if (c === 'ArrayBuffer') return 'arraybuffer';
      if (c === 'SharedArrayBuffer') return 'sharedarraybuffer';
      if (c === 'DataView') return 'dataview';
      if (c === 'Error') return 'error';
    } catch (e) {}
    return null;
  }
  function desc(v){
    if (v === null) return { type: 'object', subtype: 'null', value: null };
    var t = typeof v;
    if (t === 'undefined') return { type: 'undefined' };
    if (t === 'string') return { type: 'string', value: v };
    if (t === 'boolean') return { type: 'boolean', value: v };
    if (t === 'number') {
      if (v !== v) return { type: 'number', unserializableValue: 'NaN' };
      if (v === Infinity) return { type: 'number', unserializableValue: 'Infinity' };
      if (v === -Infinity) return { type: 'number', unserializableValue: '-Infinity' };
      if (v === 0 && 1 / v < 0) return { type: 'number', unserializableValue: '-0' };
      return { type: 'number', value: v };
    }
    if (t === 'bigint') return { type: 'bigint', unserializableValue: String(v) + 'n' };
    if (t === 'symbol') return { type: 'symbol', description: (v && typeof v.description === 'string') ? v.description : String(v) };
    var d = { type: (t === 'function') ? 'function' : 'object', className: (t === 'function') ? 'Function' : cls(v), description: short(v) };
    if (t !== 'function') { var s = sub(v); if (s) d.subtype = s; }
    d.__h = register(v);
    return d;
  }
  var out = [];
  var internal = [];
  var seen = Object.create(null);
  var MAX = 4096;
  var maxLevel = OPTS.own ? 0 : 8;
  var cur = o;
  var level = 0;
  var numericSeen = false;
  while (cur !== null && cur !== undefined && level <= maxLevel && out.length < MAX) {
    var isOwn = (level === 0);
    var keys;
    try { keys = Object.getOwnPropertyNames(cur); } catch (e) { keys = []; }
    for (var i = 0; i < keys.length && out.length < MAX; i++) {
      var k = keys[i];
      if (!isOwn && (k in seen)) continue;
      if (typeof k === 'string' && /^(0|[1-9][0-9]*)$/.test(k)) {
        numericSeen = true;
        if (OPTS.nonIndexed) { seen[k] = true; continue; }
      }
      var pd;
      try { pd = Object.getOwnPropertyDescriptor(cur, k); } catch (e) { pd = null; }
      if (!pd) continue;
      var isAcc = (pd.get !== undefined) || (pd.set !== undefined);
      if (OPTS.accessorOnly && !isAcc) continue;
      seen[k] = true;
      var e = { name: k, enumerable: !!pd.enumerable, configurable: !!pd.configurable, isOwn: isOwn };
      if (isAcc) {
        e.get = pd.get ? desc(pd.get) : { type: 'undefined' };
        e.set = pd.set ? desc(pd.set) : { type: 'undefined' };
      } else {
        e.writable = !!pd.writable;
        e.value = desc(pd.value);
      }
      out.push(e);
    }
    if (OPTS.own) break;
    try { cur = Object.getPrototypeOf(cur); } catch (e) { cur = null; }
    level++;
  }
  // Array-likes: WebIDL collections expose `length` (Chrome reports it as an
  // own accessor on the NodeList/HTMLCollection wrapper). Report the same
  // when the object has indices but no own `length` of its own.
  if (numericSeen && !('length' in seen)) {
    try {
      var n = o.length;
      if (typeof n === 'number' && n >= 0 && n < 4294967296) {
        out.push({ name: 'length', enumerable: false, configurable: true, isOwn: true, writable: false, value: { type: 'number', value: n } });
      }
    } catch (e) {}
  }
  try {
    var proto = Object.getPrototypeOf(o);
    internal.push({ name: '[[Prototype]]', value: proto === null ? { type: 'object', subtype: 'null', value: null } : desc(proto) });
  } catch (e) {}
  // Map/Set contents live in internal slots (not own properties). Chrome
  // surfaces them as `[[Entries]]`; the entries are described by value and the
  // array itself gets a handle so a client can expand it.
  try {
    var cn = cls(o);
    if (cn === 'Map' || cn === 'Set') {
      var proto2 = cn === 'Map' ? Map.prototype : Set.prototype;
      var ents = [];
      proto2.forEach.call(o, function (val, key) {
        if (ents.length >= 100) return;
        if (cn === 'Set') ents.push({ value: desc(val) });
        else ents.push({ key: desc(key), value: desc(val) });
      });
      internal.push({ name: '[[Entries]]', value: { type: 'object', subtype: 'array', className: 'Array', description: 'Array(' + ents.length + ')', __h: register(ents) } });
    }
  } catch (e) {}
  return JSON.stringify({ result: out, internalProperties: internal });
} catch (e) {
  return JSON.stringify({ error: String((e && e.message) ? e.message : e) });
}
})()"#;

/// Build the enumerator source for one `Runtime.getProperties` call.
pub fn build_enumerate_js(
    handle: i64,
    own: bool,
    accessor_only: bool,
    non_indexed: bool,
) -> String {
    let opts = json!({ "own": own, "accessorOnly": accessor_only, "nonIndexed": non_indexed });
    ENUMERATE_JS
        .replace("$ID$", &handle.to_string())
        .replace("$OPTS$", &opts.to_string())
}

/// CDP `objectId` for a registry handle (same shape the evaluate /
/// callFunctionOn arms hand out).
fn object_id(handle: i64) -> String {
    format!("{{\"injectedScriptId\":1,\"id\":{handle}}}")
}

/// Convert one page-side descriptor into a CDP `Runtime.RemoteObject`.
fn remote(d: &Value) -> Value {
    let mut out = Map::new();
    let ty = d.get("type").and_then(Value::as_str).unwrap_or("undefined");
    out.insert("type".to_string(), json!(ty));
    if let Some(s) = d.get("subtype").and_then(Value::as_str) {
        out.insert("subtype".to_string(), json!(s));
    }
    if let Some(c) = d.get("className").and_then(Value::as_str) {
        out.insert("className".to_string(), json!(c));
    }
    if let Some(desc) = d.get("description").and_then(Value::as_str) {
        out.insert("description".to_string(), json!(desc));
    }
    if let Some(u) = d.get("unserializableValue").and_then(Value::as_str) {
        out.insert("unserializableValue".to_string(), json!(u));
    }
    if let Some(v) = d.get("value") {
        out.insert("value".to_string(), v.clone());
    }
    if let Some(h) = d.get("__h").and_then(Value::as_i64) {
        out.insert("objectId".to_string(), json!(object_id(h)));
    }
    Value::Object(out)
}

/// Convert the enumerator's JSON string into the CDP reply body
/// (`{result, internalProperties}`).
///
/// `None` = the handle is unknown in the realm that was tried (the caller may
/// retry elsewhere) or the enumerator threw; the dispatcher then answers with
/// a valid empty reply rather than a protocol error.
pub fn parse_reply(js_json: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(js_json).ok()?;
    if v.get("missing").and_then(Value::as_bool) == Some(true) || v.get("error").is_some() {
        return None;
    }
    let empty = Vec::new();
    let mut result = Vec::new();
    for e in v.get("result").and_then(Value::as_array).unwrap_or(&empty) {
        let mut m = Map::new();
        m.insert(
            "name".to_string(),
            e.get("name").cloned().unwrap_or_else(|| json!("")),
        );
        m.insert(
            "enumerable".to_string(),
            e.get("enumerable").cloned().unwrap_or_else(|| json!(false)),
        );
        m.insert(
            "configurable".to_string(),
            e.get("configurable")
                .cloned()
                .unwrap_or_else(|| json!(false)),
        );
        m.insert(
            "isOwn".to_string(),
            e.get("isOwn").cloned().unwrap_or_else(|| json!(true)),
        );
        if let Some(w) = e.get("writable") {
            m.insert("writable".to_string(), w.clone());
        }
        if let Some(val) = e.get("value") {
            m.insert("value".to_string(), remote(val));
        }
        if let Some(g) = e.get("get") {
            m.insert("get".to_string(), remote(g));
        }
        if let Some(s) = e.get("set") {
            m.insert("set".to_string(), remote(s));
        }
        result.push(Value::Object(m));
    }
    let mut internal = Vec::new();
    for e in v
        .get("internalProperties")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let mut m = Map::new();
        m.insert(
            "name".to_string(),
            e.get("name").cloned().unwrap_or_else(|| json!("")),
        );
        if let Some(val) = e.get("value") {
            m.insert("value".to_string(), remote(val));
        }
        internal.push(Value::Object(m));
    }
    Some(json!({ "result": result, "internalProperties": internal }))
}

/// The reply for an unresolvable objectId: valid empty (never a protocol
/// error — readme.md §9 stub-OK spirit, and Puppeteer's `getProperties` does
/// not catch errors).
pub fn empty_reply() -> Value {
    json!({ "result": [], "internalProperties": [] })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn js_for(handle: i64) -> String {
        build_enumerate_js(handle, true, false, false)
    }

    #[test]
    fn enumerate_js_substitutes_handle_and_options() {
        let s = js_for(42);
        assert!(s.contains("var ID = 42;"), "handle id must be inlined");
        assert!(s.contains(r#""own":true"#), "ownProperties must be inlined");
        assert!(
            !s.contains("$ID$") && !s.contains("$OPTS$"),
            "no placeholders left"
        );
        // Non-indexed variant flips only the option.
        let s2 = build_enumerate_js(7, false, true, true);
        assert!(s2.contains("var ID = 7;"));
        assert!(s2.contains(r#""accessorOnly":true"#));
        assert!(s2.contains(r#""nonIndexed":true"#));
    }

    #[test]
    fn array_descriptors_become_chrome_shaped_properties() {
        // [1,2,3]: indices are enumerable data props with `value`; `length` is
        // a non-enumerable data prop (Puppeteer filters it, DevTools shows it).
        let js = r#"{"result":[
            {"name":"0","enumerable":true,"configurable":true,"isOwn":true,"writable":true,"value":{"type":"number","value":1}},
            {"name":"1","enumerable":true,"configurable":true,"isOwn":true,"writable":true,"value":{"type":"number","value":2}},
            {"name":"length","enumerable":false,"configurable":false,"isOwn":true,"writable":true,"value":{"type":"number","value":3}}
        ],"internalProperties":[{"name":"[[Prototype]]","value":{"type":"object","className":"Array","description":"Array","__h":9}}]}"#;
        let r = parse_reply(js).expect("reply");
        let props = r["result"].as_array().unwrap();
        assert_eq!(props.len(), 3);
        assert_eq!(props[0]["name"], json!("0"));
        assert_eq!(props[0]["enumerable"], json!(true));
        assert_eq!(props[0]["value"]["type"], json!("number"));
        assert_eq!(props[0]["value"]["value"], json!(1));
        assert_eq!(props[2]["name"], json!("length"));
        assert_eq!(props[2]["enumerable"], json!(false));
        assert_eq!(props[2]["value"]["value"], json!(3));
        // internalProperties keep the remote object shape + objectId.
        let internal = r["internalProperties"].as_array().unwrap();
        assert_eq!(internal[0]["name"], json!("[[Prototype]]"));
        assert_eq!(
            internal[0]["value"]["objectId"],
            json!("{\"injectedScriptId\":1,\"id\":9}")
        );
    }

    #[test]
    fn node_valued_property_carries_node_subtype_and_object_id() {
        // The `$$` lane: each collection entry must be a *node* handle.
        let js = r#"{"result":[
            {"name":"0","enumerable":true,"configurable":true,"isOwn":true,"writable":false,
             "value":{"type":"object","subtype":"node","className":"HTMLSpanElement","description":"span.item","__h":11}}
        ],"internalProperties":[]}"#;
        let r = parse_reply(js).expect("reply");
        let p = &r["result"][0]["value"];
        assert_eq!(p["subtype"], json!("node"));
        assert_eq!(p["className"], json!("HTMLSpanElement"));
        assert_eq!(
            p["objectId"],
            json!("{\"injectedScriptId\":1,\"id\":11}"),
            "Puppeteer needs objectId to call back into the element"
        );
        assert!(
            p.get("__h").is_none(),
            "internal handle marker must not leak"
        );
    }

    #[test]
    fn accessor_property_reports_get_and_set_objects() {
        let js = r#"{"result":[
            {"name":"innerWidth","enumerable":true,"configurable":true,"isOwn":false,
             "get":{"type":"function","className":"Function","description":"function get innerWidth() { [native code] }","__h":3},
             "set":{"type":"undefined"}}
        ],"internalProperties":[]}"#;
        let r = parse_reply(js).expect("reply");
        let p = &r["result"][0];
        assert!(
            p.get("value").is_none(),
            "accessors carry get/set, not value"
        );
        assert_eq!(p["get"]["type"], json!("function"));
        assert!(p["get"]["objectId"].as_str().is_some());
        assert_eq!(p["set"]["type"], json!("undefined"));
        assert_eq!(p["isOwn"], json!(false));
    }

    #[test]
    fn unserializable_numbers_keep_the_cdp_field() {
        let js = r#"{"result":[
            {"name":"0","enumerable":true,"configurable":true,"isOwn":true,"writable":true,
             "value":{"type":"number","unserializableValue":"-0"}},
            {"name":"1","enumerable":true,"configurable":true,"isOwn":true,"writable":true,
             "value":{"type":"object","subtype":"null","value":null}}
        ],"internalProperties":[]}"#;
        let r = parse_reply(js).expect("reply");
        assert_eq!(r["result"][0]["value"]["unserializableValue"], json!("-0"));
        assert!(r["result"][0]["value"].get("value").is_none());
        assert_eq!(r["result"][1]["value"]["subtype"], json!("null"));
        assert!(r["result"][1]["value"]["value"].is_null());
    }

    #[test]
    fn missing_and_error_replies_are_not_properties() {
        assert!(parse_reply(r#"{"missing":true}"#).is_none());
        assert!(parse_reply(r#"{"error":"boom"}"#).is_none());
        assert!(parse_reply("not json").is_none());
        assert_eq!(
            empty_reply(),
            json!({"result": [], "internalProperties": []})
        );
    }

    #[test]
    fn empty_result_is_a_valid_reply_not_a_missing_handle() {
        // An object with no own properties (e.g. `Object.create(proto)` with
        // ownProperties) must answer an EMPTY LIST, not `missing`.
        let r = parse_reply(r#"{"result":[],"internalProperties":[]}"#).expect("valid reply");
        assert_eq!(r["result"].as_array().unwrap().len(), 0);
    }
}
