//! Owned `JSValue` wrapper and CDP `RemoteObject` / JSON conversion.

use std::collections::HashSet;
use std::ptr::NonNull;

use crate::ffi;
use crate::protocol::RemoteObject;

/// Maximum recursion depth when converting JS objects to JSON (cycle guard).
pub const MAX_JSON_DEPTH: u32 = 4;

/// An owned JS value tied to a context. Frees itself on `Drop` via
/// `JS_FreeValue`. Not `Send`/`Sync` (raw pointers; QuickJS is
/// single-threaded per runtime).
pub struct JsValue {
    ctx: NonNull<ffi::JSContext>,
    raw: ffi::JSValue,
    /// KYVELIX-W272A: generation of the owning context, captured at
    /// creation. Debug-only liveness guard — `Drop` asserts the context is
    /// still alive before `JS_FreeValue` (see [`crate::liveness`]).
    /// Absent in release builds (zero cost).
    #[cfg(debug_assertions)]
    gen: u64,
}

impl Clone for JsValue {
    /// Reference-counting clone (`JS_DupValue`) — a shallow bitwise copy
    /// would double-free on Drop.
    fn clone(&self) -> Self {
        let dup = unsafe { ffi::JS_DupValue(self.ctx.as_ptr(), self.raw) };
        Self {
            ctx: self.ctx,
            raw: dup,
            #[cfg(debug_assertions)]
            gen: self.gen,
        }
    }
}

impl JsValue {
    /// Take ownership of a raw `JSValue` (caller transfers ownership).
    pub(crate) fn from_raw(ctx: NonNull<ffi::JSContext>, raw: ffi::JSValue) -> Self {
        Self {
            ctx,
            raw,
            #[cfg(debug_assertions)]
            gen: crate::liveness::generation_of(ctx.as_ptr()),
        }
    }

    /// Borrowed raw value (for FFI calls that don't consume).
    pub(crate) fn raw(&self) -> ffi::JSValue {
        self.raw
    }

    /// Owning context, borrowed.
    pub(crate) fn ctx(&self) -> *mut ffi::JSContext {
        self.ctx.as_ptr()
    }

    /// Native context pointer (public form of [`Self::ctx`]).
    ///
    /// KYVELIX-REALMS-PHASE4: used by the prelude bytecode cache to recover
    /// a native context through the engine-agnostic seam. Valid while the
    /// owning `Context` is alive.
    pub fn raw_ctx(&self) -> *mut ffi::JSContext {
        self.ctx.as_ptr()
    }

    /// QuickJS tag (`JS_TAG_*`).
    pub fn tag(&self) -> i32 {
        ffi::js_value_get_tag(self.raw)
    }

    pub fn is_undefined(&self) -> bool {
        self.tag() == ffi::JS_TAG_UNDEFINED as i32
    }

    pub fn is_null(&self) -> bool {
        self.tag() == ffi::JS_TAG_NULL as i32
    }

    pub fn is_function(&self) -> bool {
        matches!(self.tag(), t if t == ffi::JS_TAG_OBJECT as i32)
            && unsafe { ffi::JS_IsFunction(self.ctx(), self.raw) }
    }

    /// Stringify via `JS_ToCStringLen` (invokes `ToString`; may trigger
    /// user code). Falls back to a placeholder on exception.
    pub fn to_display_string(&self) -> String {
        match self.tag() {
            t if t == ffi::JS_TAG_UNDEFINED as i32 => "undefined".to_string(),
            t if t == ffi::JS_TAG_NULL as i32 => "null".to_string(),
            t if t == ffi::JS_TAG_EXCEPTION as i32 => "exception".to_string(),
            // KYVELIX-W470A: primitive fast paths (no FFI/ToString round-trip).
            t if t == ffi::JS_TAG_BOOL as i32 => {
                if unsafe { self.raw.u.int32 } != 0 { "true".to_string() } else { "false".to_string() }
            }
            t if t == ffi::JS_TAG_INT as i32 => unsafe { self.raw.u.int32 }.to_string(),
            _ => {
                let mut len: usize = 0;
                let p = unsafe { ffi::js_to_cstring_len(self.ctx(), &mut len, self.raw) };
                if p.is_null() {
                    // ToString threw (bad Symbol.toPrimitive etc.)
                    unsafe {
                        let e = ffi::JS_GetException(self.ctx());
                        ffi::JS_FreeValue(self.ctx(), e);
                    }
                    return "[jsrt: ToString threw]".to_string();
                }
                let s = unsafe {
                    std::str::from_utf8_unchecked(std::slice::from_raw_parts(p.cast::<u8>(), len))
                        .to_string()
                };
                unsafe { ffi::JS_FreeCString(self.ctx(), p) };
                s
            }
        }
    }

    /// Convert to `serde_json::Value` (best effort, depth-limited at 4,
    /// cycle-guarded). Functions/symbols/bigints/undefined map to tagged
    /// string descriptions since JSON cannot represent them.
    pub fn to_json(&self) -> serde_json::Value {
        crate::profile::inc(&crate::profile::TO_JSON_CALLS);
        let t = crate::profile::start();
        let mut seen = HashSet::new();
        let v = self.to_json_inner(0, &mut seen);
        crate::profile::add(&crate::profile::TO_JSON_NS, t);
        v
    }

    fn to_json_inner(&self, depth: u32, seen: &mut HashSet<usize>) -> serde_json::Value {
        use serde_json::{json, Value};
        match self.tag() {
            t if t == ffi::JS_TAG_NULL as i32 => Value::Null,
            t if t == ffi::JS_TAG_UNDEFINED as i32 => json!({ "type": "undefined" }),
            t if t == ffi::JS_TAG_BOOL as i32 => Value::Bool(unsafe { self.raw.u.int32 } != 0),
            t if t == ffi::JS_TAG_INT as i32 => Value::from(unsafe { self.raw.u.int32 }),
            t if t == ffi::JS_TAG_FLOAT64 as i32 => {
                let d = unsafe { self.raw.u.float64 };
                serde_json::Number::from_f64(d).map_or_else(
                    || json!({ "type": "number", "unrepresentable": d.to_string() }),
                    Value::Number,
                )
            }
            t if t == ffi::JS_TAG_STRING as i32 => Value::String(self.to_display_string()),
            t if t == ffi::JS_TAG_BIG_INT as i32 || t == ffi::JS_TAG_SHORT_BIG_INT as i32 => {
                let mut v: i64 = 0;
                let _ = unsafe { ffi::JS_ToBigInt64(self.ctx(), &mut v, self.raw) };
                json!({ "type": "bigint", "value": v.to_string() })
            }
            t if t == ffi::JS_TAG_SYMBOL as i32 => {
                json!({ "type": "symbol", "description": self.to_display_string() })
            }
            t if t == ffi::JS_TAG_MODULE as i32
                || t == ffi::JS_TAG_FUNCTION_BYTECODE as i32 =>
            {
                Value::String(self.to_display_string())
            }
            _ => {
                // Object or function.
                let ptr = unsafe { self.raw.u.ptr } as usize;
                if self.is_function() {
                    return json!({ "type": "function", "description": self.to_display_string() });
                }
                if depth >= MAX_JSON_DEPTH {
                    return json!({ "type": "object", "depth_limited": true });
                }
                if !seen.insert(ptr) {
                    return json!({ "type": "object", "circular": true });
                }
                let out = if unsafe { ffi::JS_IsArray(self.raw) } {
                    let len = self.get_length().unwrap_or(0);
                    let mut arr = Vec::with_capacity(len.min(10_000));
                    for i in 0..len.min(10_000) {
                        let elem = unsafe {
                            ffi::JS_GetPropertyUint32(self.ctx(), self.raw, i as u32)
                        };
                        if ffi::js_value_get_tag(elem) == ffi::JS_TAG_EXCEPTION as i32 {
                            unsafe {
                                let e = ffi::JS_GetException(self.ctx());
                                ffi::JS_FreeValue(self.ctx(), e);
                            }
                            arr.push(Value::Null);
                        } else {
                            let v = JsValue::from_raw(self.ctx, elem);
                            arr.push(v.to_json_inner(depth + 1, seen));
                        }
                    }
                    Value::Array(arr)
                } else {
                    let mut map = serde_json::Map::new();
                    self.own_enumerable_into_map(depth, seen, &mut map);
                    Value::Object(map)
                };
                seen.remove(&ptr);
                out
            }
        }
    }

    fn get_length(&self) -> Option<usize> {
        let v = unsafe { ffi::JS_GetPropertyStr(self.ctx(), self.raw, c"length".as_ptr()) };
        if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
            unsafe {
                let e = ffi::JS_GetException(self.ctx());
                ffi::JS_FreeValue(self.ctx(), e);
            }
            return None;
        }
        let jv = JsValue::from_raw(self.ctx, v);
        let mut n: i64 = 0;
        if unsafe { ffi::JS_ToInt64(self.ctx(), &mut n, jv.raw) } < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.ctx());
                ffi::JS_FreeValue(self.ctx(), e);
            }
            None
        } else {
            Some(n.max(0) as usize)
        }
    }

    /// Own enumerable string-keyed properties (best effort).
    /// KYVELIX-W452A: stream own enumerable properties straight into the
    /// serde_json map (no intermediate Vec<(String, JsValue)> allocation).
    fn own_enumerable_into_map(
        &self,
        depth: u32,
        seen: &mut HashSet<usize>,
        map: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        let mut tab: *mut ffi::JSPropertyEnum = std::ptr::null_mut();
        let mut len: u32 = 0;
        let rc = unsafe {
            ffi::JS_GetOwnPropertyNames(
                self.ctx(),
                &mut tab,
                &mut len,
                self.raw,
                ffi::JS_GPN_STRING_MASK | ffi::JS_GPN_ENUM_ONLY,
            )
        };
        if rc < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.ctx());
                ffi::JS_FreeValue(self.ctx(), e);
            }
            return;
        }
        for i in 0..len as usize {
            let entry = unsafe { &*tab.add(i) };
            let key_c = unsafe { ffi::JS_AtomToCString(self.ctx(), entry.atom) };
            if key_c.is_null() {
                continue;
            }
            let key = unsafe { std::ffi::CStr::from_ptr(key_c) }
                .to_string_lossy()
                .into_owned();
            unsafe { ffi::JS_FreeCString(self.ctx(), key_c) };
            let v = unsafe { ffi::JS_GetProperty(self.ctx(), self.raw, entry.atom) };
            if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
                unsafe {
                    let e = ffi::JS_GetException(self.ctx());
                    ffi::JS_FreeValue(self.ctx(), e);
                }
                continue; // getter threw; skip the property
            }
            let val = JsValue::from_raw(self.ctx, v);
            map.insert(key, val.to_json_inner(depth + 1, seen));
        }
        if !tab.is_null() {
            unsafe { ffi::JS_FreePropertyEnum(self.ctx(), tab, len) };
        }
    }

    /// V8-shaped CDP `Runtime.RemoteObject` best-effort serialization.
    ///
    /// Without debugger-side `objectId` handles (M3 has no debugger agent
    /// yet), objects are inlined as JSON up to depth 4; an `objectId` field
    /// is deliberately omitted (added when `Debugger`/`Runtime` domains land).
    pub fn to_remote_object(&self) -> RemoteObject {
        crate::profile::inc(&crate::profile::REMOTE_CALLS);
        let t = crate::profile::start();
        let r = self.to_protocol_remote_object();
        crate::profile::add(&crate::profile::REMOTE_NS, t);
        r
    }

    fn to_protocol_remote_object(&self) -> RemoteObject {
        use serde_json::json;
        let mk = |object_type: &str, subtype: Option<&str>, desc: Option<String>, value: Option<serde_json::Value>| {
            RemoteObject {
                object_type: object_type.to_string(),
                subtype: subtype.map(str::to_string),
                description: desc,
                value,
                object_id: None,
            }
        };
        match self.tag() {
            t if t == ffi::JS_TAG_UNDEFINED as i32 => {
                mk("undefined", None, Some("undefined".into()), None)
            }
            t if t == ffi::JS_TAG_NULL as i32 => {
                mk("object", Some("null"), Some("null".into()), Some(serde_json::Value::Null))
            }
            t if t == ffi::JS_TAG_BOOL as i32 => {
                let b = unsafe { self.raw.u.int32 } != 0;
                mk("boolean", None, Some(b.to_string()), Some(serde_json::Value::Bool(b)))
            }
            t if t == ffi::JS_TAG_INT as i32 => {
                let n = unsafe { self.raw.u.int32 };
                mk("number", None, Some(n.to_string()), Some(serde_json::Value::from(n)))
            }
            t if t == ffi::JS_TAG_FLOAT64 as i32 => {
                let d = unsafe { self.raw.u.float64 };
                let value = if d.is_finite() {
                    serde_json::Number::from_f64(d).map(serde_json::Value::Number)
                } else {
                    None
                };
                mk("number", None, Some(d.to_string()), value)
            }
            t if t == ffi::JS_TAG_STRING as i32 => {
                let s = self.to_display_string();
                mk("string", None, None, Some(serde_json::Value::String(s)))
            }
            t if t == ffi::JS_TAG_BIG_INT as i32 || t == ffi::JS_TAG_SHORT_BIG_INT as i32 => {
                let mut n: i64 = 0;
                let _ = unsafe { ffi::JS_ToBigInt64(self.ctx(), &mut n, self.raw) };
                mk("bigint", None, Some(format!("{n}n")), Some(json!(format!("{n}n"))))
            }
            t if t == ffi::JS_TAG_SYMBOL as i32 => {
                mk("symbol", None, Some(self.to_display_string()), None)
            }
            _ => {
                if self.is_function() {
                    return mk("function", None, Some(self.to_display_string()), None);
                }
                let subtype = if unsafe { ffi::JS_IsArray(self.raw) } {
                    Some("array")
                } else if unsafe { ffi::JS_IsError(self.ctx(), self.raw) } {
                    Some("error")
                } else if unsafe { ffi::JS_IsArrayBuffer(self.raw) } {
                    Some("arraybuffer")
                } else {
                    let then = unsafe {
                        ffi::JS_GetPropertyStr(self.ctx(), self.raw, c"then".as_ptr())
                    };
                    let is_promise = ffi::js_value_get_tag(then) != ffi::JS_TAG_EXCEPTION as i32
                        && ffi::js_value_get_tag(then) == ffi::JS_TAG_OBJECT as i32
                        && unsafe { ffi::JS_IsFunction(self.ctx(), then) };
                    if is_promise {
                        unsafe { ffi::JS_FreeValue(self.ctx(), then) };
                        Some("promise")
                    } else {
                        if ffi::js_value_get_tag(then) == ffi::JS_TAG_EXCEPTION as i32 {
                            unsafe {
                                let e = ffi::JS_GetException(self.ctx());
                                ffi::JS_FreeValue(self.ctx(), e);
                            }
                        } else {
                            unsafe { ffi::JS_FreeValue(self.ctx(), then) };
                        }
                        None
                    }
                 };
                 mk("object", subtype, Some(self.to_display_string()), Some(self.to_json()))
            }
        }
    }
}

impl Drop for JsValue {
    fn drop(&mut self) {
        // KYVELIX-W272A: debug-only generation guard. W269A found a
        // deterministic SIGSEGV when a `JsValue` is dropped after its
        // `Context`: `JS_FreeValue` then runs drop glue against a freed
        // QuickJS heap — silent on a fresh process, fatal after heap
        // churn. The check runs BEFORE the free, so the panic replaces
        // the corruption instead of following it. Release builds omit the
        // field and this check entirely (zero cost).
        #[cfg(debug_assertions)]
        debug_assert!(
            crate::liveness::is_alive(self.gen),
            "KYVELIX-W272A: JsValue dropped after its Context was freed \
             (context generation {}). JS_FreeValue would run against a \
             freed QuickJS heap — use-after-free (the W269A SIGSEGV). Keep \
             the value owned by code that outlives the context, or convert \
             it (`to_json` / `to_remote_object`) before the context dies.",
            self.gen
        );
        // SAFETY: context outlives its values — Context::drop frees values
        // registered in its value table first; values must not outlive their
        // Context (enforced by ownership in jsrt's safe API, and asserted
        // above in debug builds).
        unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), self.raw) };
    }
}

impl std::fmt::Debug for JsValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JsValue(tag={}, {})", self.tag(), self.to_display_string())
    }
}
