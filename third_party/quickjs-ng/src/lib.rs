//! Raw FFI bindings to the vendored QuickJS-NG engine (v0.10.1).
//!
//! Hand-written from `csrc/quickjs.h` for the stable C API surface that the
//! `jsrt` crate needs. Assumes a 64-bit target with `JS_NAN_BOXING == 0`
//! (i.e. `JSValue` is `{ union { void* / i32 / f64 }, i64 tag }`).
//!
//! All items are verbatim C declarations — see the header for semantics.
//! Nothing here is safe; use the `jsrt` crate instead.

#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(clippy::missing_safety_doc)]

use core::ffi::{c_char, c_double, c_int, c_void};

// ---------------------------------------------------------------------------
// Opaque types
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct JSRuntime {
    _private: [u8; 0],
}

#[repr(C)]
pub struct JSContext {
    _private: [u8; 0],
}

#[repr(C)]
pub struct JSModuleDef {
    _private: [u8; 0],
}

pub type JSClassID = u32;
pub type JSAtom = u32;

// ---------------------------------------------------------------------------
// JSValue (non-NAN-boxing layout, 64-bit targets)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone)]
pub union JSValueUnion {
    pub int32: i32,
    pub float64: c_double,
    pub ptr: *mut c_void,
    pub short_big_int: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct JSValue {
    pub u: JSValueUnion,
    pub tag: i64,
}

pub type JSValueConst = JSValue;

// JS_TAG_* constants (enum in quickjs.h)
pub const JS_TAG_FIRST: i64 = -9;
pub const JS_TAG_BIG_INT: i64 = -9;
pub const JS_TAG_SYMBOL: i64 = -8;
pub const JS_TAG_STRING: i64 = -7;
pub const JS_TAG_MODULE: i64 = -3;
pub const JS_TAG_FUNCTION_BYTECODE: i64 = -2;
pub const JS_TAG_OBJECT: i64 = -1;
pub const JS_TAG_INT: i64 = 0;
pub const JS_TAG_BOOL: i64 = 1;
pub const JS_TAG_NULL: i64 = 2;
pub const JS_TAG_UNDEFINED: i64 = 3;
pub const JS_TAG_UNINITIALIZED: i64 = 4;
pub const JS_TAG_CATCH_OFFSET: i64 = 5;
pub const JS_TAG_EXCEPTION: i64 = 6;
pub const JS_TAG_SHORT_BIG_INT: i64 = 7;
pub const JS_TAG_FLOAT64: i64 = 8;

#[inline]
pub const fn js_mkval(tag: i64, val: i32) -> JSValue {
    JSValue {
        u: JSValueUnion { int32: val },
        tag,
    }
}

#[inline]
pub const fn js_mkptr(tag: i64, ptr: *mut c_void) -> JSValue {
    JSValue {
        u: JSValueUnion { ptr },
        tag,
    }
}

pub const JS_NULL: JSValue = js_mkval(JS_TAG_NULL, 0);
pub const JS_UNDEFINED: JSValue = js_mkval(JS_TAG_UNDEFINED, 0);
pub const JS_FALSE: JSValue = js_mkval(JS_TAG_BOOL, 0);
pub const JS_TRUE: JSValue = js_mkval(JS_TAG_BOOL, 1);
pub const JS_EXCEPTION: JSValue = js_mkval(JS_TAG_EXCEPTION, 0);
pub const JS_UNINITIALIZED: JSValue = js_mkval(JS_TAG_UNINITIALIZED, 0);

#[inline]
pub const fn js_new_float64(d: c_double) -> JSValue {
    JSValue {
        u: JSValueUnion { float64: d },
        tag: JS_TAG_FLOAT64,
    }
}

#[inline]
#[must_use]
pub fn js_value_get_tag(v: JSValue) -> i32 {
    v.tag as i32
}

#[inline]
#[must_use]
pub fn js_value_has_ref_count(v: JSValue) -> bool {
    (v.tag as u64 as u32) >= (JS_TAG_FIRST as u64 as u32)
}

#[inline]
#[must_use]
pub fn js_is_float64_tag(tag: i32) -> bool {
    tag == JS_TAG_FLOAT64 as i32
}

// ---------------------------------------------------------------------------
// Flags
// ---------------------------------------------------------------------------

// JS_PROP_* flags (JS_DefineProperty)
pub const JS_PROP_CONFIGURABLE: c_int = 1 << 0;
pub const JS_PROP_WRITABLE: c_int = 1 << 1;
pub const JS_PROP_ENUMERABLE: c_int = 1 << 2;
pub const JS_PROP_C_W_E: c_int = JS_PROP_CONFIGURABLE | JS_PROP_WRITABLE | JS_PROP_ENUMERABLE;
pub const JS_PROP_LENGTH: c_int = 1 << 3;
pub const JS_PROP_THROW: c_int = 1 << 14;

// JS_EVAL_* flags (JS_Eval)
pub const JS_EVAL_TYPE_GLOBAL: c_int = 0 << 0;
pub const JS_EVAL_TYPE_MODULE: c_int = 1 << 0;
pub const JS_EVAL_FLAG_STRICT: c_int = 1 << 3;
pub const JS_EVAL_FLAG_COMPILE_ONLY: c_int = 1 << 5;
pub const JS_EVAL_FLAG_BACKTRACE_BARRIER: c_int = 1 << 6;

// JS_WRITE_OBJ_* flags (JS_WriteObject) — KYVELIX-REALMS-PHASE4
pub const JS_WRITE_OBJ_BYTECODE: c_int = 1 << 0;
pub const JS_WRITE_OBJ_BSWAP: c_int = 0;
pub const JS_WRITE_OBJ_SAB: c_int = 1 << 2;
pub const JS_WRITE_OBJ_REFERENCE: c_int = 1 << 3;
pub const JS_WRITE_OBJ_STRIP_SOURCE: c_int = 1 << 4;
pub const JS_WRITE_OBJ_STRIP_DEBUG: c_int = 1 << 5;

// JS_READ_OBJ_* flags (JS_ReadObject) — KYVELIX-REALMS-PHASE4
pub const JS_READ_OBJ_BYTECODE: c_int = 1 << 0;
pub const JS_READ_OBJ_ROM_DATA: c_int = 0;
pub const JS_READ_OBJ_SAB: c_int = 1 << 2;
pub const JS_READ_OBJ_REFERENCE: c_int = 1 << 3;

// JS_GPN_* flags (JS_GetOwnPropertyNames)
pub const JS_GPN_STRING_MASK: c_int = 1 << 0;
pub const JS_GPN_SYMBOL_MASK: c_int = 1 << 1;
pub const JS_GPN_PRIVATE_MASK: c_int = 1 << 2;
pub const JS_GPN_ENUM_ONLY: c_int = 1 << 4;
pub const JS_GPN_SET_ENUM: c_int = 1 << 5;

// ---------------------------------------------------------------------------
// Callback typedefs
// ---------------------------------------------------------------------------

pub type JSCFunction = unsafe extern "C" fn(
    ctx: *mut JSContext,
    this_val: JSValueConst,
    argc: c_int,
    argv: *mut JSValueConst,
) -> JSValue;

pub type JSCFunctionData = unsafe extern "C" fn(
    ctx: *mut JSContext,
    this_val: JSValueConst,
    argc: c_int,
    argv: *mut JSValueConst,
    magic: c_int,
    func_data: *mut JSValueConst,
) -> JSValue;

pub type JSInterruptHandler = unsafe extern "C" fn(rt: *mut JSRuntime, opaque: *mut c_void) -> c_int;

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone)]
pub struct JSPropertyEnum {
    pub is_enumerable: bool,
    pub _padding: [u8; 3],
    pub atom: JSAtom,
}

/// Memory accounting snapshot (`JS_ComputeMemoryUsage`). KYVELIX-REALMS-PHASE4:
/// used to prove the bytecode cache does not cost more per world than the
/// direct-eval path it replaces (the 100-tab soak budget depends on it).
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct JSMemoryUsage {
    pub malloc_size: i64,
    pub malloc_limit: i64,
    pub memory_used_size: i64,
    pub malloc_count: i64,
    pub memory_used_count: i64,
    pub atom_count: i64,
    pub atom_size: i64,
    pub str_count: i64,
    pub str_size: i64,
    pub obj_count: i64,
    pub obj_size: i64,
    pub prop_count: i64,
    pub prop_size: i64,
    pub shape_count: i64,
    pub shape_size: i64,
    pub js_func_count: i64,
    pub js_func_size: i64,
    pub js_func_code_size: i64,
    pub js_func_pc2line_count: i64,
    pub js_func_pc2line_size: i64,
    pub c_func_count: i64,
    pub array_count: i64,
    pub fast_array_count: i64,
    pub fast_array_elements: i64,
    pub binary_object_count: i64,
    pub binary_object_size: i64,
}

// ---------------------------------------------------------------------------
// Extern functions (verbatim from quickjs.h, see header for docs)
// ---------------------------------------------------------------------------

unsafe extern "C" {
    // Version
    pub fn JS_GetVersion() -> *const c_char;

    // Runtime lifecycle
    pub fn JS_NewRuntime() -> *mut JSRuntime;
    pub fn JS_FreeRuntime(rt: *mut JSRuntime);
    pub fn JS_SetMemoryLimit(rt: *mut JSRuntime, limit: usize);
    pub fn JS_SetMaxStackSize(rt: *mut JSRuntime, stack_size: usize);
    pub fn JS_SetInterruptHandler(
        rt: *mut JSRuntime,
        cb: Option<JSInterruptHandler>,
        opaque: *mut c_void,
    );
    pub fn JS_SetCanBlock(rt: *mut JSRuntime, can_block: bool);

    // Context lifecycle
    pub fn JS_NewContext(rt: *mut JSRuntime) -> *mut JSContext;
    pub fn JS_FreeContext(ctx: *mut JSContext);
    pub fn JS_GetRuntime(ctx: *mut JSContext) -> *mut JSRuntime;

    // Values
    pub fn JS_FreeValue(ctx: *mut JSContext, v: JSValue);
    pub fn JS_DupValue(ctx: *mut JSContext, v: JSValueConst) -> JSValue;
    pub fn JS_Throw(ctx: *mut JSContext, obj: JSValue) -> JSValue;
    pub fn JS_GetException(ctx: *mut JSContext) -> JSValue;
    pub fn JS_IsError(ctx: *mut JSContext, val: JSValueConst) -> bool;
    pub fn JS_IsUncatchableError(ctx: *mut JSContext, val: JSValueConst) -> bool;
    pub fn JS_ResetUncatchableError(ctx: *mut JSContext);
    pub fn JS_ThrowInternalError(ctx: *mut JSContext, fmt: *const c_char, ...) -> JSValue;
    pub fn JS_ThrowTypeError(ctx: *mut JSContext, fmt: *const c_char, ...) -> JSValue;

    // Conversions
    pub fn JS_ToBool(ctx: *mut JSContext, val: JSValueConst) -> c_int;
    pub fn JS_ToInt32(ctx: *mut JSContext, pres: *mut i32, val: JSValueConst) -> c_int;
    pub fn JS_ToInt64(ctx: *mut JSContext, pres: *mut i64, val: JSValueConst) -> c_int;
    pub fn JS_ToFloat64(ctx: *mut JSContext, pres: *mut c_double, val: JSValueConst) -> c_int;
    pub fn JS_ToBigInt64(ctx: *mut JSContext, pres: *mut i64, val: JSValueConst) -> c_int;
    pub fn JS_NewStringLen(ctx: *mut JSContext, str_: *const c_char, len: usize) -> JSValue;
    pub fn JS_ToCStringLen2(
        ctx: *mut JSContext,
        plen: *mut usize,
        val1: JSValueConst,
        cesu8: bool,
    ) -> *const c_char;
    pub fn JS_FreeCString(ctx: *mut JSContext, ptr: *const c_char);

    // Type predicates
    pub fn JS_IsFunction(ctx: *mut JSContext, val: JSValueConst) -> bool;
    pub fn JS_IsArray(val: JSValueConst) -> bool;
    pub fn JS_IsArrayBuffer(obj: JSValueConst) -> bool;

    // Objects / properties
    pub fn JS_NewObject(ctx: *mut JSContext) -> JSValue;
    pub fn JS_NewArray(ctx: *mut JSContext) -> JSValue;
    pub fn JS_GetGlobalObject(ctx: *mut JSContext) -> JSValue;
    pub fn JS_GetProperty(ctx: *mut JSContext, this_obj: JSValueConst, prop: JSAtom) -> JSValue;
    pub fn JS_GetPropertyStr(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        prop: *const c_char,
    ) -> JSValue;
    pub fn JS_GetPropertyUint32(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        idx: u32,
    ) -> JSValue;
    pub fn JS_SetPropertyStr(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        prop: *const c_char,
        val: JSValue,
    ) -> c_int;
    pub fn JS_DefinePropertyValueUint32(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        idx: u32,
        val: JSValue,
        flags: c_int,
    ) -> c_int;
    pub fn JS_DefinePropertyValueStr(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        prop: *const c_char,
        val: JSValue,
        flags: c_int,
    ) -> c_int;
    pub fn JS_GetOwnPropertyNames(
        ctx: *mut JSContext,
        ptab: *mut *mut JSPropertyEnum,
        plen: *mut u32,
        obj: JSValueConst,
        flags: c_int,
    ) -> c_int;
    pub fn JS_FreePropertyEnum(ctx: *mut JSContext, tab: *mut JSPropertyEnum, len: u32);

    // Atoms
    pub fn JS_AtomToCString(ctx: *mut JSContext, atom: JSAtom) -> *const c_char;
    pub fn JS_FreeAtom(ctx: *mut JSContext, v: JSAtom);

    // Calling
    pub fn JS_Call(
        ctx: *mut JSContext,
        func_obj: JSValueConst,
        this_obj: JSValueConst,
        argc: c_int,
        argv: *mut JSValueConst,
    ) -> JSValue;
    pub fn JS_NewCFunctionData(
        ctx: *mut JSContext,
        func: JSCFunctionData,
        length: c_int,
        magic: c_int,
        data_len: c_int,
        data: *mut JSValueConst,
    ) -> JSValue;

    // Eval
    pub fn JS_Eval(
        ctx: *mut JSContext,
        input: *const c_char,
        input_len: usize,
        filename: *const c_char,
        eval_flags: c_int,
    ) -> JSValue;
    pub fn JS_EvalThis(
        ctx: *mut JSContext,
        this_obj: JSValueConst,
        input: *const c_char,
        input_len: usize,
        filename: *const c_char,
        eval_flags: c_int,
    ) -> JSValue;

    // Module support
    pub fn JS_ResolveModule(ctx: *mut JSContext, obj: JSValueConst) -> c_int;
    pub fn JS_EvalFunction(ctx: *mut JSContext, fun_obj: JSValue) -> JSValue;

    // Object serialization (bytecode cache) — KYVELIX-REALMS-PHASE4.
    // `JS_WriteObject` returns a buffer allocated through the runtime
    // allocator (free it with `js_free`); `JS_ReadObject` rebuilds the
    // value (a bytecode function when JS_READ_OBJ_BYTECODE is set) and
    // returns JS_EXCEPTION on a version/format mismatch.
    pub fn JS_WriteObject(ctx: *mut JSContext, psize: *mut usize, obj: JSValueConst, flags: c_int) -> *mut u8;
    pub fn JS_ReadObject(ctx: *mut JSContext, buf: *const u8, buf_len: usize, flags: c_int) -> JSValue;
    pub fn js_free(ctx: *mut JSContext, ptr: *mut c_void);

    // Jobs (microtasks / promises)
    pub fn JS_IsJobPending(rt: *mut JSRuntime) -> bool;
    pub fn JS_ExecutePendingJob(rt: *mut JSRuntime, pctx: *mut *mut JSContext) -> c_int;

    // Memory accounting — KYVELIX-REALMS-PHASE4
    pub fn JS_ComputeMemoryUsage(rt: *mut JSRuntime, s: *mut JSMemoryUsage);

    // JSON helper (quickjs-ng extension, handy for tests)
    pub fn JS_JSONStringify(
        ctx: *mut JSContext,
        obj: JSValueConst,
        replacer: JSValueConst,
        space: JSValueConst,
    ) -> JSValue;
}

/// Convenience: `JS_ToCStringLen` inline in the header.
///
/// # Safety
/// Same contract as `JS_ToCStringLen2`.
#[must_use]
pub unsafe fn js_to_cstring_len(
    ctx: *mut JSContext,
    plen: *mut usize,
    val: JSValueConst,
) -> *const c_char {
    unsafe { JS_ToCStringLen2(ctx, plen, val, false) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    #[test]
    fn version_and_smoke_eval() {
        unsafe {
            let ver = CStr::from_ptr(JS_GetVersion()).to_string_lossy().into_owned();
            assert!(ver.starts_with("0.10"), "unexpected version {ver}");

            let rt = JS_NewRuntime();
            assert!(!rt.is_null());
            let ctx = JS_NewContext(rt);
            assert!(!ctx.is_null());

            let code = CString::new("6 * 7").unwrap();
            let fname = CString::new("smoke.js").unwrap();
            let v = JS_Eval(
                ctx,
                code.as_ptr(),
                code.as_bytes().len(),
                fname.as_ptr(),
                JS_EVAL_TYPE_GLOBAL,
            );
            assert_eq!(js_value_get_tag(v), JS_TAG_INT as i32);
            assert_eq!(v.u.int32, 42);
            JS_FreeValue(ctx, v);
            JS_FreeContext(ctx);
            JS_FreeRuntime(rt);
        }
    }
}
