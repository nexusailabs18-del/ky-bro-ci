//! Raw FFI declarations for the system JavaScriptCore C API
//! (KYVELIX-W279A-FU).
//!
//! The declarations mirror the installed headers
//! (`/usr/include/webkitgtk-4.1/JavaScriptCore/*.h`) one-for-one. Since
//! KYVELIX-W439A the library is `dlopen`'d lazily (see [`dl`]) instead of
//! being a DT_NEEDED link, so the functions below are thin wrappers that
//! resolve their symbol on first call. Nothing in this module is safe to
//! call blindly — the wrappers in [`super`] own the lifetime rules
//! (protect/unprotect, exception out-params, single-thread-per-context).
//!
//! Two symbols are **not** in the installed headers (upstream ships them
//! in `JSContextRefPrivate.h`):
//!
//! * [`JSContextGroupSetExecutionTimeLimit`] /
//!   [`JSContextGroupClearExecutionTimeLimit`] — the deadline /
//!   interrupt mechanism (`eval_with_timeout`, `set_interrupt_handler`).
//!   Both are exported by `libjavascriptcoregtk-4.1.so` (verified with
//!   `nm -D`), and their behaviour was verified empirically on this box
//!   before use: the callback fires when the limit is exceeded, and
//!   re-arming from inside the callback keeps execution alive (a plain
//!   one-shot deadline terminates with "JavaScript execution
//!   terminated."). If a future system library drops them, the link
//!   fails loudly at build time rather than silently misbehaving.

#![allow(non_camel_case_types)]
// KYVELIX-W439A: the macro-generated JSC wrappers keep the C API's exact
// names (and mirrored parameter names) so call sites read like the header.
#![allow(non_snake_case)]
// The C API's constant names (`kJSPropertyAttributeNone`,
// `kJSTypedArrayTypeInt8Array`, …) are not Rust-style SCREAMING_CASE;
// mirroring the headers verbatim is worth more than renaming.
#![allow(non_upper_case_globals)]
// The FFI surface mirrors the installed C headers one-for-one, so some
// declarations are unused by the current backend (e.g. the private-data
// object API, `JSStringRetain`). They stay declared so the module reads as
// a complete mirror of the library's ABI.
#![allow(dead_code)]

use std::os::raw::c_char;

// -------------------------------------------------------------------
// Opaque handles (JSBase.h typedefs, mirrored exactly).
// -------------------------------------------------------------------

#[repr(C)]
pub struct OpaqueJSContextGroup {
    _private: [u8; 0],
}
#[repr(C)]
pub struct OpaqueJSContext {
    _private: [u8; 0],
}
#[repr(C)]
pub struct OpaqueJSString {
    _private: [u8; 0],
}
#[repr(C)]
pub struct OpaqueJSClass {
    _private: [u8; 0],
}
#[repr(C)]
pub struct OpaqueJSPropertyNameArray {
    _private: [u8; 0],
}
#[repr(C)]
pub struct OpaqueJSValue {
    _private: [u8; 0],
}

pub type JSContextGroupRef = *const OpaqueJSContextGroup;
pub type JSContextRef = *const OpaqueJSContext;
pub type JSGlobalContextRef = *mut OpaqueJSContext;
pub type JSStringRef = *mut OpaqueJSString;
pub type JSClassRef = *mut OpaqueJSClass;
pub type JSPropertyNameArrayRef = *mut OpaqueJSPropertyNameArray;
pub type JSValueRef = *const OpaqueJSValue;
pub type JSObjectRef = *mut OpaqueJSValue;

/// Opaque JSScript handle (for bytecode caching).
#[repr(C)]
pub struct OpaqueJSScript {
    _private: [u8; 0],
}
pub type JSScriptRef = *mut OpaqueJSScript;

/// `JSChar` is `unsigned short` (UTF-16 code unit).
pub type JSChar = u16;

/// `JSType` (JSValueRef.h). Values are part of the ABI.
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JSType {
    Undefined = 0,
    Null = 1,
    Boolean = 2,
    Number = 3,
    String = 4,
    Object = 5,
    Symbol = 6,
    BigInt = 7,
}

/// `JSTypedArrayType` (JSValueRef.h) — **the declaration order, not the
/// doc-comment order**, is the ABI (verified against the installed header
/// and empirically: `new Uint8Array(4)` → 3, a plain object → 10).
///
/// `JSValueGetTypedArrayType` returns this as a C `enum`, i.e. an `int`
/// in the ABI, so the Rust side reads it as `i32` and compares against
/// these constants.
pub const kJSTypedArrayTypeInt8Array: i32 = 0;
pub const kJSTypedArrayTypeInt16Array: i32 = 1;
pub const kJSTypedArrayTypeInt32Array: i32 = 2;
pub const kJSTypedArrayTypeUint8Array: i32 = 3;
pub const kJSTypedArrayTypeUint8ClampedArray: i32 = 4;
pub const kJSTypedArrayTypeUint16Array: i32 = 5;
pub const kJSTypedArrayTypeUint32Array: i32 = 6;
pub const kJSTypedArrayTypeFloat32Array: i32 = 7;
pub const kJSTypedArrayTypeFloat64Array: i32 = 8;
pub const kJSTypedArrayTypeArrayBuffer: i32 = 9;
pub const kJSTypedArrayTypeNone: i32 = 10;
pub const kJSTypedArrayTypeBigInt64Array: i32 = 11;
pub const kJSTypedArrayTypeBigUint64Array: i32 = 12;

/// `JSPropertyAttributes` (JSObjectRef.h).
pub type JSPropertyAttributes = std::os::raw::c_uint;
pub const kJSPropertyAttributeNone: JSPropertyAttributes = 0;
pub const kJSPropertyAttributeReadOnly: JSPropertyAttributes = 1 << 1;
pub const kJSPropertyAttributeDontEnum: JSPropertyAttributes = 1 << 2;
pub const kJSPropertyAttributeDontDelete: JSPropertyAttributes = 1 << 3;

/// `JSObjectCallAsFunctionCallback` (JSObjectRef.h).
pub type JSObjectCallAsFunctionCallback = extern "C" fn(
    ctx: JSContextRef,
    function: JSObjectRef,
    this_object: JSObjectRef,
    argument_count: usize,
    arguments: *const JSValueRef,
    exception: *mut JSValueRef,
) -> JSValueRef;

pub type JSClassAttributes = std::os::raw::c_uint;
pub type JSObjectInitializeCallback = extern "C" fn(ctx: JSContextRef, object: JSObjectRef);
pub type JSObjectFinalizeCallback = extern "C" fn(object: JSObjectRef);
pub type JSObjectHasPropertyCallback =
    extern "C" fn(ctx: JSContextRef, object: JSObjectRef, property_name: JSStringRef) -> bool;
pub type JSObjectGetPropertyCallback = extern "C" fn(
    ctx: JSContextRef,
    object: JSObjectRef,
    property_name: JSStringRef,
    exception: *mut JSValueRef,
) -> JSValueRef;
pub type JSObjectSetPropertyCallback = extern "C" fn(
    ctx: JSContextRef,
    object: JSObjectRef,
    property_name: JSStringRef,
    value: JSValueRef,
    exception: *mut JSValueRef,
) -> bool;
pub type JSObjectDeletePropertyCallback = extern "C" fn(
    ctx: JSContextRef,
    object: JSObjectRef,
    property_name: JSStringRef,
    exception: *mut JSValueRef,
) -> bool;
pub type JSObjectGetPropertyNamesCallback = extern "C" fn(
    ctx: JSContextRef,
    object: JSObjectRef,
    property_names: *mut std::os::raw::c_void,
);
pub type JSObjectCallAsConstructorCallback = extern "C" fn(
    ctx: JSContextRef,
    constructor: JSObjectRef,
    argument_count: usize,
    arguments: *const JSValueRef,
    exception: *mut JSValueRef,
) -> JSObjectRef;
pub type JSObjectHasInstanceCallback = extern "C" fn(
    ctx: JSContextRef,
    constructor: JSObjectRef,
    possible_instance: JSValueRef,
    exception: *mut JSValueRef,
) -> bool;
pub type JSObjectConvertToTypeCallback = extern "C" fn(
    ctx: JSContextRef,
    object: JSObjectRef,
    ty: JSType,
    exception: *mut JSValueRef,
) -> JSValueRef;

/// `JSClassDefinition` (JSObjectRef.h) — exact ABI mirror.
#[repr(C)]
pub struct JSClassDefinition {
    pub version: i32,
    pub attributes: JSClassAttributes,
    pub class_name: *const c_char,
    pub parent_class: JSClassRef,
    pub static_values: *const std::os::raw::c_void,
    pub static_functions: *const std::os::raw::c_void,
    pub initialize: Option<JSObjectInitializeCallback>,
    pub finalize: Option<JSObjectFinalizeCallback>,
    pub has_property: Option<JSObjectHasPropertyCallback>,
    pub get_property: Option<JSObjectGetPropertyCallback>,
    pub set_property: Option<JSObjectSetPropertyCallback>,
    pub delete_property: Option<JSObjectDeletePropertyCallback>,
    pub get_property_names: Option<JSObjectGetPropertyNamesCallback>,
    pub call_as_function: Option<JSObjectCallAsFunctionCallback>,
    pub call_as_constructor: Option<JSObjectCallAsConstructorCallback>,
    pub has_instance: Option<JSObjectHasInstanceCallback>,
    pub convert_to_type: Option<JSObjectConvertToTypeCallback>,
}

impl JSClassDefinition {
    pub const fn empty() -> Self {
        Self {
            version: 0,
            attributes: 0,
            class_name: std::ptr::null(),
            parent_class: std::ptr::null_mut(),
            static_values: std::ptr::null(),
            static_functions: std::ptr::null(),
            initialize: None,
            finalize: None,
            has_property: None,
            get_property: None,
            set_property: None,
            delete_property: None,
            get_property_names: None,
            call_as_function: None,
            call_as_constructor: None,
            has_instance: None,
            convert_to_type: None,
        }
    }
}

/// Execution-time-limit callback (private header, see module docs).
///
/// **Returns `true` to terminate execution, `false` to keep running.**
/// Verified against `libjavascriptcoregtk-4.1.so` 2.52.6 with a C probe:
/// returning `true` makes `JSEvaluateScript` fail with "JavaScript
/// execution terminated.", while returning `false` lets it continue.
/// Note that a `false` return does *not* re-arm the watchdog — the
/// callback fires once and then goes quiet — so a polling deadline must
/// call `JSContextGroupSetExecutionTimeLimit` again from inside the
/// callback to keep being asked.
pub type JSContextGroupExecutionTimeLimitCallback =
    extern "C" fn(ctx: JSContextRef, user_data: *mut std::os::raw::c_void) -> bool;


/// KYVELIX-W439A — lazily resolve every JavaScriptCore C API symbol through
/// `dlopen` instead of DT_NEEDED.
///
/// The default binary used to link the system `libjavascriptcoregtk-4.1`
/// (a 32 MB library that pulls in ICU's data/i18n/uc libraries and GLib).
/// Even in extraction/QuickJS mode the dynamic loader mapped and relocated
/// all of that at process start (~5.7 ms exec + ~8.8 MB RSS) for a backend
/// the process never used. The library is now dlopen'd on the first JSC
/// runtime creation ([`dl::ensure_loaded`]), so QuickJS-only processes never
/// load it and a JSC process pays the cost only when it actually runs JS.
///
/// Each wrapper caches its resolved function pointer in a `OnceLock`, so the
/// steady-state cost is one relaxed load + an indirect call.
macro_rules! jsc_symbols {
    ($(
        $(#[$meta:meta])*
        pub fn $name:ident($($arg:ident : $ty:ty),* $(,)?) $(-> $ret:ty)? ;
    )*) => {
        $(
            $(#[$meta])*
            #[inline]
            pub unsafe fn $name($($arg: $ty),*) $(-> $ret)? {
                type FnTy = unsafe extern "C" fn($($ty),*) $(-> $ret)?;
                static SYM: std::sync::OnceLock<FnTy> = std::sync::OnceLock::new();
                let f = *SYM.get_or_init(|| {
                    // SAFETY: the signature mirrors the installed JSC header
                    // one-for-one; the pointer belongs to the dlopen'd
                    // library, which stays resident for the process lifetime.
                    unsafe {
                        std::mem::transmute::<*mut std::os::raw::c_void, FnTy>(
                            dl::resolve(stringify!($name)),
                        )
                    }
                });
                f($($arg),*)
            }
        )*
    };
}

jsc_symbols! {
    // -- contexts ----------------------------------------------------
    pub fn JSGlobalContextCreate(globalObjectClass: JSClassRef) -> JSGlobalContextRef;
    pub fn JSGlobalContextRetain(ctx: JSGlobalContextRef) -> JSGlobalContextRef;
    pub fn JSGlobalContextRelease(ctx: JSGlobalContextRef);
    pub fn JSContextGetGlobalObject(ctx: JSContextRef) -> JSObjectRef;
    pub fn JSContextGetGroup(ctx: JSContextRef) -> JSContextGroupRef;
    // Create a context inside an existing group so several worlds share
    // one VM/heap/builtins (WebKit's own architecture). The context holds
    // its own reference to `group`; the caller's reference is released
    // with `JSContextGroupRelease` once every context in the group is
    // gone (KYVELIX-W303A).
    pub fn JSGlobalContextCreateInGroup(
        group: JSContextGroupRef,
        globalObjectClass: JSClassRef,
    ) -> JSGlobalContextRef;
    pub fn JSContextGroupCreate() -> JSContextGroupRef;
    pub fn JSContextGroupRetain(group: JSContextGroupRef) -> JSContextGroupRef;
    pub fn JSContextGroupRelease(group: JSContextGroupRef);

    // -- evaluation --------------------------------------------------
    pub fn JSEvaluateScript(
        ctx: JSContextRef,
        script: JSStringRef,
        this_object: JSObjectRef,
        source_url: JSStringRef,
        starting_line_number: i32,
        exception: *mut JSValueRef,
    ) -> JSValueRef;
    pub fn JSGarbageCollect(ctx: JSContextRef);


    // -- strings -----------------------------------------------------
    pub fn JSStringCreateWithUTF8CString(string: *const c_char) -> JSStringRef;
    pub fn JSStringCreateWithCharacters(chars: *const JSChar, num_chars: usize) -> JSStringRef;
    pub fn JSStringRetain(string: JSStringRef) -> JSStringRef;
    pub fn JSStringRelease(string: JSStringRef);
    pub fn JSStringGetLength(string: JSStringRef) -> usize;
    pub fn JSStringGetMaximumUTF8CStringSize(string: JSStringRef) -> usize;
    pub fn JSStringGetUTF8CString(
        string: JSStringRef,
        buffer: *mut c_char,
        buffer_size: usize,
    ) -> usize;
    pub fn JSStringIsEqualToUTF8CString(string: JSStringRef, c_string: *const c_char) -> bool;

    // -- values ------------------------------------------------------
    pub fn JSValueGetType(ctx: JSContextRef, value: JSValueRef) -> JSType;
    pub fn JSValueIsUndefined(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsNull(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsBoolean(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsNumber(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsString(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsObject(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueIsArray(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueGetTypedArrayType(
        ctx: JSContextRef,
        value: JSValueRef,
        exception: *mut JSValueRef,
    ) -> i32;
    pub fn JSValueIsInstanceOfConstructor(
        ctx: JSContextRef,
        value: JSValueRef,
        constructor: JSObjectRef,
        exception: *mut JSValueRef,
    ) -> bool;
    pub fn JSValueMakeUndefined(ctx: JSContextRef) -> JSValueRef;
    pub fn JSValueMakeNull(ctx: JSContextRef) -> JSValueRef;
    pub fn JSValueMakeBoolean(ctx: JSContextRef, boolean: bool) -> JSValueRef;
    pub fn JSValueMakeNumber(ctx: JSContextRef, number: f64) -> JSValueRef;
    pub fn JSValueMakeString(ctx: JSContextRef, string: JSStringRef) -> JSValueRef;
    pub fn JSValueMakeFromJSONString(ctx: JSContextRef, string: JSStringRef) -> JSValueRef;
    pub fn JSValueToBoolean(ctx: JSContextRef, value: JSValueRef) -> bool;
    pub fn JSValueToNumber(ctx: JSContextRef, value: JSValueRef, exception: *mut JSValueRef) -> f64;
    pub fn JSValueToStringCopy(
        ctx: JSContextRef,
        value: JSValueRef,
        exception: *mut JSValueRef,
    ) -> JSStringRef;
    pub fn JSValueToObject(
        ctx: JSContextRef,
        value: JSValueRef,
        exception: *mut JSValueRef,
    ) -> JSObjectRef;
    pub fn JSValueProtect(ctx: JSContextRef, value: JSValueRef);
    pub fn JSValueUnprotect(ctx: JSContextRef, value: JSValueRef);
    pub fn JSValueCreateJSONString(
        ctx: JSContextRef,
        value: JSValueRef,
        indent: u32,
        exception: *mut JSValueRef,
    ) -> JSStringRef;

    // -- objects -----------------------------------------------------
    pub fn JSClassCreate(definition: *const JSClassDefinition) -> JSClassRef;
    pub fn JSClassRetain(js_class: JSClassRef) -> JSClassRef;
    pub fn JSClassRelease(js_class: JSClassRef);
    pub fn JSObjectMake(
        ctx: JSContextRef,
        js_class: JSClassRef,
        data: *mut std::os::raw::c_void,
    ) -> JSObjectRef;
    pub fn JSObjectGetPrivate(object: JSObjectRef) -> *mut std::os::raw::c_void;
    pub fn JSObjectGetPrototype(ctx: JSContextRef, object: JSObjectRef) -> JSValueRef;
    pub fn JSObjectSetPrototype(ctx: JSContextRef, object: JSObjectRef, value: JSValueRef);
    pub fn JSObjectSetPrivate(object: JSObjectRef, data: *mut std::os::raw::c_void) -> bool;
    pub fn JSObjectMakeFunctionWithCallback(
        ctx: JSContextRef,
        name: JSStringRef,
        call_as_function: JSObjectCallAsFunctionCallback,
    ) -> JSObjectRef;
    pub fn JSObjectMakeArray(
        ctx: JSContextRef,
        argument_count: usize,
        arguments: *const JSValueRef,
        exception: *mut JSValueRef,
    ) -> JSObjectRef;
    pub fn JSObjectMakeError(
        ctx: JSContextRef,
        argument_count: usize,
        arguments: *const JSValueRef,
        exception: *mut JSValueRef,
    ) -> JSObjectRef;
    pub fn JSObjectGetProperty(
        ctx: JSContextRef,
        object: JSObjectRef,
        property_name: JSStringRef,
        exception: *mut JSValueRef,
    ) -> JSValueRef;
    pub fn JSObjectSetProperty(
        ctx: JSContextRef,
        object: JSObjectRef,
        property_name: JSStringRef,
        value: JSValueRef,
        attributes: JSPropertyAttributes,
        exception: *mut JSValueRef,
    );
    pub fn JSObjectGetPropertyAtIndex(
        ctx: JSContextRef,
        object: JSObjectRef,
        property_index: u32,
        exception: *mut JSValueRef,
    ) -> JSValueRef;
    pub fn JSObjectSetPropertyAtIndex(
        ctx: JSContextRef,
        object: JSObjectRef,
        property_index: u32,
        value: JSValueRef,
        exception: *mut JSValueRef,
    );
    pub fn JSObjectIsFunction(ctx: JSContextRef, object: JSObjectRef) -> bool;
    pub fn JSObjectCopyPropertyNames(ctx: JSContextRef, object: JSObjectRef)
        -> JSPropertyNameArrayRef;
    pub fn JSPropertyNameArrayGetCount(array: JSPropertyNameArrayRef) -> usize;
    pub fn JSPropertyNameArrayGetNameAtIndex(
        array: JSPropertyNameArrayRef,
        index: usize,
    ) -> JSStringRef;
    pub fn JSPropertyNameArrayRelease(array: JSPropertyNameArrayRef);

    // -- private (not in the installed headers; see module docs) ------
    pub fn JSContextGroupSetExecutionTimeLimit(
        group: JSContextGroupRef,
        limit: f64,
        callback: Option<JSContextGroupExecutionTimeLimitCallback>,
        user_data: *mut std::os::raw::c_void,
    );
    pub fn JSContextGroupClearExecutionTimeLimit(group: JSContextGroupRef);

    // -- private memory introspection (exported by JSC, see module docs) --
    // Returns a JS object with integer fields heapSize, heapCapacity,
    // extraMemorySize, objectCount, protectedObjectCount,
    // globalObjectCount, protectedGlobalObjectCount, objectTypeCounts.
    pub fn JSGetMemoryUsageStatistics(ctx: JSContextRef) -> JSObjectRef;

    // -- JSScript (bytecode caching) -----------------------------------
    /// Create a JSScript from a source string. Parses the script immediately.
    /// Returns null on parse error (sets errorMessage and errorLine if provided).
    pub fn JSScriptCreateFromString(
        contextGroup: JSContextGroupRef,
        urlString: JSStringRef,
        startingLineNumber: i32,
        source: JSStringRef,
        errorMessage: *mut JSStringRef,
        errorLine: *mut i32,
    ) -> JSScriptRef;

    /// Create a JSScript from ASCII source (faster path for known-ASCII sources).
    pub fn JSScriptCreateReferencingImmortalASCIIText(
        contextGroup: JSContextGroupRef,
        urlString: JSStringRef,
        startingLineNumber: i32,
        source: *const c_char,
        length: usize,
        errorMessage: *mut JSStringRef,
        errorLine: *mut i32,
    ) -> JSScriptRef;

    pub fn JSScriptRetain(script: JSScriptRef);
    pub fn JSScriptRelease(script: JSScriptRef);

    /// Evaluate a JSScript in a context.
    pub fn JSScriptEvaluate(
        context: JSContextRef,
        script: JSScriptRef,
        thisValueRef: JSValueRef,
        exception: *mut JSValueRef,
    ) -> JSValueRef;
}
// -------------------------------------------------------------------
// Lazy dynamic loading of the system JavaScriptCore (KYVELIX-W439A).
// -------------------------------------------------------------------

pub mod dl {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    // glibc <dlfcn.h> values: RTLD_NOW = 2, RTLD_GLOBAL = 0x100.
    const RTLD_NOW: c_int = 2;
    const RTLD_GLOBAL: c_int = 0x100;

    /// Same discovery order as `build.rs` (4.1 → 4.0 → 6.0), plus the
    /// unversioned dev symlinks for good measure.
    const CANDIDATES: &[&str] = &[
        "libjavascriptcoregtk-4.1.so.0",
        "libjavascriptcoregtk-4.0.so.0",
        "libjavascriptcoregtk-6.0.so.0",
        "libjavascriptcoregtk-4.1.so",
        "libjavascriptcoregtk-4.0.so",
        "libjavascriptcoregtk-6.0.so",
    ];

    struct Handle(*mut c_void);
    // SAFETY: a dlopen handle is process-wide and thread-safe to call dlsym on.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    static HANDLE: OnceLock<Result<Handle, String>> = OnceLock::new();

    fn load() -> Result<Handle, String> {
        let mut last = String::from("no candidate library found");
        for name in CANDIDATES {
            let Ok(cname) = CString::new(*name) else { continue };
            // SAFETY: cname is a valid NUL-terminated string.
            unsafe {
                dlerror();
                let handle = dlopen(cname.as_ptr(), RTLD_NOW | RTLD_GLOBAL);
                if !handle.is_null() {
                    return Ok(Handle(handle));
                }
                let err = dlerror();
                if !err.is_null() {
                    last = CStr::from_ptr(err).to_string_lossy().into_owned();
                }
            }
        }
        Err(format!(
            "jsc: could not load system JavaScriptCore (tried {}): {}",
            CANDIDATES.join(", "),
            last
        ))
    }

    /// Load the system JavaScriptCore library once. Called before creating
    /// the first JSC runtime so a missing library is reported as a clean
    /// `JsError::Engine` instead of a panic. Subsequent calls are a no-op.
    pub fn ensure_loaded() -> Result<(), String> {
        match HANDLE.get_or_init(load) {
            Ok(_) => Ok(()),
            Err(e) => Err(e.clone()),
        }
    }

    /// KYVELIX-C9: the cached load failure, if the system JavaScriptCore could
    /// not be loaded on this host. `None` before the first attempt and after a
    /// success — so this is a free read the selector can gate a decision on
    /// without mapping the library (the W439A idle-RSS constraint).
    pub fn load_error() -> Option<String> {
        match HANDLE.get() {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        }
    }

    fn handle() -> *mut c_void {
        match HANDLE.get_or_init(load) {
            Ok(h) => h.0,
            Err(e) => panic!("{e}"),
        }
    }

    /// Resolve a required JSC symbol. Panics with a clear message when the
    /// loaded library does not export it (a broken/foreign library build).
    pub fn resolve(name: &str) -> *mut c_void {
        let handle = handle();
        let cname = CString::new(name).expect("JSC symbol name contains NUL");
        // SAFETY: handle is a live dlopen handle; cname is NUL-terminated.
        let ptr = unsafe { dlsym(handle, cname.as_ptr()) };
        if ptr.is_null() {
            panic!("jsc: symbol {name} is missing from the loaded JavaScriptCore library");
        }
        ptr
    }

    /// Resolve an optional symbol, returning `None` if the library is not
    /// loaded yet or does not export it.
    pub fn resolve_opt(name: &str) -> Option<*mut c_void> {
        let Ok(h) = HANDLE.get()? else { return None };
        let cname = CString::new(name).ok()?;
        // SAFETY: handle is a live dlopen handle; cname is NUL-terminated.
        let ptr = unsafe { dlsym(h.0, cname.as_ptr()) };
        if ptr.is_null() { None } else { Some(ptr) }
    }
}



// -------------------------------------------------------------------
// Small helpers (still unsafe — they wrap single FFI calls).
// -------------------------------------------------------------------

/// Signature of the exported (non-public-header) JSC synchronous
/// full-collection hook `JSSynchronousGarbageCollectForDebugging`.
pub type JSSyncGarbageCollectFn = unsafe extern "C" fn(ctx: JSContextRef);

/// Resolve `JSSynchronousGarbageCollectForDebugging` from the process's
/// global symbol scope (the linked `libjavascriptcoregtk`).
///
/// Returns `None` when the library does not export it (older/different
/// WebKit build) — callers then fall back to the public
/// [`JSGarbageCollect`], which only posts an asynchronous collection hint.
/// `RTLD_DEFAULT` is `NULL` on glibc.
///
/// # Safety
/// The returned function pointer is only called with a live `JSContextRef`
/// of the same library instance.
pub fn resolve_sync_gc() -> Option<JSSyncGarbageCollectFn> {
    // A context normally exists before this probe, so the library is already
    // loaded; ensure_loaded is a no-op then and handles early probes safely.
    let _ = dl::ensure_loaded();
    let ptr = dl::resolve_opt("JSSynchronousGarbageCollectForDebugging")?;
    Some(unsafe {
        std::mem::transmute::<*mut std::os::raw::c_void, JSSyncGarbageCollectFn>(ptr)
    })
}

/// KYVELIX-W461A: resolve the exported young-generation (Eden) synchronous
/// collection hook `JSSynchronousEdenCollectForDebugging`. Same signature as
/// the full hook; returns `None` when the library does not export it.
pub fn resolve_eden_gc() -> Option<JSSyncGarbageCollectFn> {
    let _ = dl::ensure_loaded();
    let ptr = dl::resolve_opt("JSSynchronousEdenCollectForDebugging")?;
    Some(unsafe {
        std::mem::transmute::<*mut std::os::raw::c_void, JSSyncGarbageCollectFn>(ptr)
    })
}

/// Cast an object handle to a value handle (`JSObjectRef` is the mutable
/// spelling of the same `OpaqueJSValue*`).
#[inline]
pub fn object_as_value(object: JSObjectRef) -> JSValueRef {
    object as JSValueRef
}

/// Create a `JSStringRef` from a Rust string (UTF-16 path, so interior
/// NUL bytes survive). The caller owns the returned reference.
///
/// KYVELIX-W454A: short ASCII strings (host-fn names, property names, short
/// return values) take the UTF-8 path with a stack buffer, avoiding the
/// UTF-16 `Vec` allocation on every call.
#[inline]
pub unsafe fn string_from_str(s: &str) -> JSStringRef {
    let bytes = s.as_bytes();
    if bytes.len() <= 128 && bytes.iter().all(|&b| b < 0x80) {
        let mut buf = [0u16; 128];
        for (i, &b) in bytes.iter().enumerate() {
            buf[i] = b as u16;
        }
        return JSStringCreateWithCharacters(buf.as_ptr(), bytes.len());
    }
    let utf16: Vec<JSChar> = s.encode_utf16().collect();
    JSStringCreateWithCharacters(utf16.as_ptr(), utf16.len())
}

/// Copy a `JSStringRef` into a Rust `String` (UTF-8). The caller keeps
/// ownership of `string`.
#[inline]
pub unsafe fn string_to_string(string: JSStringRef) -> String {
    let size = JSStringGetMaximumUTF8CStringSize(string);
    if size == 0 {
        return String::new();
    }
    let mut buf = vec![0u8; size];
    // Returns the number of bytes written *including* the NUL terminator.
    let written = JSStringGetUTF8CString(string, buf.as_mut_ptr() as *mut c_char, size);
    let len = written.saturating_sub(1).min(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}