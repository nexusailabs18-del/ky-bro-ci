//! Runtime domain helpers (§5.0 seam: engine-agnostic, no prelude.js/dispatch.rs edits).
//!
//! W333A: provides the `Runtime.callFunctionOn` returnByValue serialization fix.
//! When `returnByValue: true`, CDP clients (Puppeteer `JSHandle.jsonValue()`)
//! expect `result.value` to hold the serialized value. Without it, objects
//! returned with `returnByValue: true` have no `value` field and Puppeteer
//! throws "Could not serialize referenced object".

use crate::protocol::RemoteObject;
use jsrt::engine::JsValueHandle;

/// When `return_by_value` is set, serialize the result by value into
/// `remote_obj.value` so CDP clients can read it.
///
/// KYVELIX-W669A: this is now the SINGLE place both `Runtime.evaluate` and
/// `Runtime.callFunctionOn` apply the by-value contract. Previously only
/// `callFunctionOn` called it, so `Runtime.evaluate {returnByValue:true}`
/// relied on whatever the backend's `to_remote_object()` happened to put in
/// `value`. QuickJS inlines JSON for objects there, but the JSC backend
/// deliberately omits `value` for objects (the Chrome shape for
/// handle-returning calls) — so under JSC every object/array result of
/// `Runtime.evaluate` lost its `value` entirely (W664A §5(f)).
pub fn apply_return_by_value(
    remote_obj: &mut RemoteObject,
    value_handle: &dyn JsValueHandle,
    return_by_value: bool,
) {
    if !return_by_value {
        return;
    }
    // CDP omits `value` for an `undefined` result (KYVELIX-W352A): a
    // serialized `{"type":"undefined"}` object is truthy and broke
    // Puppeteer's `assertConnectedElement`.
    if value_handle.type_tag() == "undefined" {
        remote_obj.value = None;
        return;
    }
    remote_obj.value = Some(value_handle.to_json());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A backend-shaped handle that mirrors the JSC `to_remote_object`
    /// contract: primitives carry `value`, objects/functions do not.
    struct ChromeShapedHandle {
        tag: &'static str,
        json: serde_json::Value,
    }

    impl JsValueHandle for ChromeShapedHandle {
        fn to_json(&self) -> serde_json::Value {
            self.json.clone()
        }
        fn to_display_string(&self) -> String {
            "[object Object]".to_string()
        }
        fn type_tag(&self) -> &'static str {
            self.tag
        }
        fn subtype(&self) -> Option<&'static str> {
            None
        }
        fn to_remote_object(&self) -> jsrt::RemoteObject {
            // JSC shape: no `value` for objects (KYVELIX-W669A repro).
            jsrt::RemoteObject {
                object_type: self.tag.to_string(),
                subtype: None,
                description: Some("[object Object]".to_string()),
                value: None,
                object_id: None,
            }
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// The CDP-side object the dispatcher hands to `apply_return_by_value`
    /// after `value_handle_to_remote_object` — value absent, as the JSC
    /// backend leaves it.
    fn remote_object_without_value(tag: &str) -> crate::protocol::RemoteObject {
        crate::protocol::RemoteObject {
            object_type: tag.to_string(),
            subtype: None,
            description: Some("[object Object]".to_string()),
            value: None,
            object_id: None,
        }
    }

    #[test]
    fn jsc_shaped_handle_omits_value_for_objects() {
        // Pins the precondition the fix compensates for: the JSC backend's
        // RemoteObject carries NO `value` for an object.
        let h = ChromeShapedHandle {
            tag: "object",
            json: json!({ "a": 1 }),
        };
        assert!(h.to_remote_object().value.is_none());
    }

    #[test]
    fn by_value_object_gets_its_json_even_when_backend_omits_value() {
        let h = ChromeShapedHandle {
            tag: "object",
            json: json!({ "a": 1, "b": [1, 2] }),
        };
        let mut ro = remote_object_without_value("object");
        assert!(ro.value.is_none(), "precondition: backend omitted value");
        apply_return_by_value(&mut ro, &h, true);
        assert_eq!(ro.value, Some(json!({ "a": 1, "b": [1, 2] })));
    }

    #[test]
    fn by_value_array_gets_its_json() {
        let h = ChromeShapedHandle {
            tag: "object",
            json: json!([1, 2, 3]),
        };
        let mut ro = remote_object_without_value("object");
        apply_return_by_value(&mut ro, &h, true);
        assert_eq!(ro.value, Some(json!([1, 2, 3])));
    }

    #[test]
    fn by_value_undefined_keeps_cdp_shape() {
        let h = ChromeShapedHandle {
            tag: "undefined",
            json: json!({ "type": "undefined" }),
        };
        let mut ro = remote_object_without_value("undefined");
        apply_return_by_value(&mut ro, &h, true);
        assert_eq!(ro.value, None);
    }

    #[test]
    fn not_by_value_leaves_value_untouched() {
        let h = ChromeShapedHandle {
            tag: "object",
            json: json!({ "a": 1 }),
        };
        let mut ro = remote_object_without_value("object");
        apply_return_by_value(&mut ro, &h, false);
        assert_eq!(ro.value, None);
    }

    #[test]
    fn primitives_are_unchanged() {
        let h = ChromeShapedHandle {
            tag: "number",
            json: json!(2),
        };
        let mut ro = remote_object_without_value("number");
        apply_return_by_value(&mut ro, &h, true);
        assert_eq!(ro.value, Some(json!(2)));
    }
}
