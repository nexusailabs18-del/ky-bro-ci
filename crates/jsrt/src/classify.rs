//! KYVELIX-W159A — hard-failure classification at the JS seam.
//!
//! `crate::selector::ErrorKind` answers *what kind* of hard failure an
//! engine error is. This module is the attachment point that carries that
//! answer off the engine-agnostic [`JsError`] and into the fallback
//! decision (`crate::fallback::FallbackRuntime`), so a real deadline /
//! stack / OOM failure on the QuickJS eval path reaches the policy
//! instead of dying as an opaque error string.
//!
//! ## Why a side channel
//!
//! [`JsError`] is defined in `js-types` (readme.md §5.0 — the seam types
//! are owned there, not by `jsrt`), so it cannot grow a `kind` field from
//! this crate. Classification therefore rides an extension trait
//! implemented for the foreign type, plus a small carrier struct for call
//! sites that want the error and its kind in one value.
//!
//! ## What classifies
//!
//! Only *hard* failures — the ones a page could not have caught and
//! recovered from inside its own script:
//!
//! | kind | QuickJS surface |
//! |---|---|
//! | [`ErrorKind::Deadline`] | `InternalError: interrupted` (eval deadline / interrupt budget) |
//! | [`ErrorKind::StackOverflow`] | `RangeError: Maximum call stack size exceeded`, uncaught |
//! | [`ErrorKind::Oom`] | `InternalError: out of memory` (`JS_SetMemoryLimit` cap) |
//! | [`ErrorKind::Internal`] | engine-level failure (`JsError::Engine`, jsrt `EngineError`) |
//!
//! An ordinary JS exception — a `TypeError` from page code, an uncaught
//! `throw`, or a `RangeError` the page caught itself — classifies as
//! `None` and never moves a tab onto another engine. Because the
//! classifier only ever sees errors that crossed the eval boundary, an
//! in-page-caught stack overflow is structurally unable to classify: the
//! `try`/`catch` consumed it before the error path was reached.

use crate::context::{ENGINE_ERROR_NAME, ExceptionInfo};
use crate::engine::{JsError, StackFrame as EngineStackFrame};
use crate::selector::ErrorKind;

/// Convert a jsrt-level [`ExceptionInfo`] into the engine-agnostic
/// [`JsError`].
///
/// This is the QuickJS seam conversion (it used to live in
/// `backends::quickjs`); it sits here so the classified entry points on
/// both the low-level [`crate::Context`] and the engine-agnostic
/// `QuickJsContext` share exactly one mapping instead of two that could
/// drift.
pub(crate) fn convert_exception(exc: ExceptionInfo) -> JsError {
    JsError::Exception {
        name: exc.name,
        message: exc.message,
        stack: exc
            .stack
            .into_iter()
            .map(|f| EngineStackFrame {
                function_name: f.function_name,
                url: f.url,
                line: f.line,
                column: f.column,
            })
            .collect(),
        raw_stack: exc.raw_stack,
    }
}

/// Classify a jsrt-level [`ExceptionInfo`] directly (the low-level
/// counterpart of [`JsErrorClassify::classify`]).
pub fn classify_exception(exc: &ExceptionInfo) -> Option<ErrorKind> {
    convert_exception(exc.clone()).classify()
}

/// Extension trait: hard-failure classification for the engine-agnostic
/// [`JsError`] (KYVELIX-W159A).
///
/// ```ignore
/// match ctx.eval(code, "page.js") {
///     Err(err) => match err.classify() {
///         Some(kind) => rt.fallback(kind, prelude)?,   // hard failure
///         None => return Err(err),                    // ordinary exception
///     },
///     Ok(v) => { /* ... */ }
/// }
/// ```
pub trait JsErrorClassify {
    /// The hard-failure kind, or `None` for an ordinary JS exception.
    fn classify(&self) -> Option<ErrorKind>;

    /// Is this a hard failure (one that may trigger a runtime fallback)?
    fn is_hard_failure(&self) -> bool {
        self.classify().is_some()
    }
}

impl JsErrorClassify for JsError {
    fn classify(&self) -> Option<ErrorKind> {
        // The shared mapping lives with `ErrorKind` (selector.rs) so the
        // legacy string-based entry point and this one cannot drift.
        if let Some(kind) = ErrorKind::from_js_error(self) {
            return Some(kind);
        }
        // jsrt engine-level failures (`Context::engine_error`) ride the
        // exception channel under this name — a dead runtime, an FFI or
        // thread-affinity failure. That is internal, never a page bug.
        match self {
            JsError::Exception { name, .. } if name == ENGINE_ERROR_NAME => Some(ErrorKind::Internal),
            _ => None,
        }
    }
}

/// An engine error together with its hard-failure classification.
///
/// Returned by the classified eval entry points
/// (`QuickJsContext::eval_classified`) so a host can branch on the kind
/// without re-deriving it from the error text.
#[derive(Debug)]
pub struct ClassifiedError {
    /// The engine-agnostic error, verbatim.
    pub error: JsError,
    /// The hard-failure kind, or `None` for an ordinary JS exception.
    pub kind: Option<ErrorKind>,
}

impl ClassifiedError {
    /// The hard-failure kind, or `None` for an ordinary JS exception.
    pub fn kind(&self) -> Option<ErrorKind> {
        self.kind
    }

    /// Is this a hard failure (one that may trigger a runtime fallback)?
    pub fn is_hard_failure(&self) -> bool {
        self.kind.is_some()
    }

    /// Borrow the underlying engine-agnostic error.
    pub fn error(&self) -> &JsError {
        &self.error
    }

    /// Consume the carrier and return the underlying error.
    pub fn into_error(self) -> JsError {
        self.error
    }
}

impl From<JsError> for ClassifiedError {
    fn from(error: JsError) -> Self {
        let kind = error.classify();
        Self { error, kind }
    }
}

impl std::fmt::Display for ClassifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            Some(kind) => write!(f, "{} (hard failure: {})", self.error, kind.as_str()),
            None => write!(f, "{}", self.error),
        }
    }
}

impl std::error::Error for ClassifiedError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn exc(name: &str, message: &str) -> JsError {
        JsError::Exception {
            name: name.to_string(),
            message: message.to_string(),
            stack: Vec::new(),
            raw_stack: String::new(),
        }
    }

    #[test]
    fn w159a_deadline_surfaces_as_deadline() {
        // QuickJS raises the eval deadline as `InternalError: interrupted`.
        let err = exc("InternalError", "interrupted");
        assert_eq!(err.classify(), Some(ErrorKind::Deadline));
        assert!(err.is_hard_failure());
        // The engine-agnostic variants classify the same way.
        assert_eq!(JsError::Timeout.classify(), Some(ErrorKind::Deadline));
        assert_eq!(JsError::Interrupted.classify(), Some(ErrorKind::Deadline));
    }

    #[test]
    fn w159a_uncaught_stack_overflow_is_stack_overflow() {
        let err = exc("RangeError", "Maximum call stack size exceeded");
        assert_eq!(err.classify(), Some(ErrorKind::StackOverflow));
    }

    #[test]
    fn w159a_memory_cap_is_oom() {
        let err = exc("InternalError", "out of memory");
        assert_eq!(err.classify(), Some(ErrorKind::Oom));
        assert_eq!(
            JsError::Engine("out of memory".to_string()).classify(),
            Some(ErrorKind::Oom)
        );
    }

    #[test]
    fn w159a_engine_failures_are_internal() {
        assert_eq!(
            JsError::Engine("Isolate thread dead".to_string()).classify(),
            Some(ErrorKind::Internal)
        );
        // jsrt engine-level failures ride the exception channel.
        assert_eq!(
            exc(ENGINE_ERROR_NAME, "bytecode object is not a compiled function (tag 3)")
                .classify(),
            Some(ErrorKind::Internal)
        );
    }

    #[test]
    fn w159a_ordinary_exceptions_do_not_classify() {
        for (name, message) in [
            ("TypeError", "Cannot read properties of null (reading 'x')"),
            ("ReferenceError", "foo is not defined"),
            ("SyntaxError", "Unexpected token '}'"),
            // A RangeError a page can catch and recover from.
            ("RangeError", "Invalid array length"),
            ("Error", "boom"),
        ] {
            let err = exc(name, message);
            assert_eq!(err.classify(), None, "{name}: {message} should not classify");
            assert!(!err.is_hard_failure());
        }
    }

    #[test]
    fn w159a_classified_error_carries_both_halves() {
        let hard: ClassifiedError = exc("InternalError", "interrupted").into();
        assert_eq!(hard.kind(), Some(ErrorKind::Deadline));
        assert!(hard.is_hard_failure());
        assert!(hard.to_string().contains("deadline"));

        let soft: ClassifiedError = exc("TypeError", "x is not a function").into();
        assert_eq!(soft.kind(), None);
        assert!(!soft.is_hard_failure());
        assert!(soft.to_string().contains("x is not a function"));
        assert!(matches!(soft.into_error(), JsError::Exception { .. }));
    }
}