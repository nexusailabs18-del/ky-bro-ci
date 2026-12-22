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
pub fn apply_return_by_value(
    remote_obj: &mut RemoteObject,
    value_handle: &dyn JsValueHandle,
    return_by_value: bool,
) {
    if return_by_value {
        remote_obj.value = Some(value_handle.to_json());
    }
}
