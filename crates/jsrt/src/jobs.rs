//! Pending-job (microtask / promise reaction) pump.

use crate::context::{Context, ExceptionInfo};
use crate::protocol::RemoteObject;

impl Context {
    /// Drain all pending jobs (promise reactions, async continuations).
    ///
    /// Runs `JS_ExecutePendingJob` in a loop until the queue is empty.
    /// Returns the number of jobs executed, or the first exception raised
    /// by a job.
    pub fn run_jobs(&self) -> Result<usize, ExceptionInfo> {
        crate::profile::inc(&crate::profile::JOBS_CALLS);
        let t = crate::profile::start();
        let r = self.run_jobs_inner();
        crate::profile::add(&crate::profile::JOBS_NS, t);
        if let Ok(n) = &r {
            crate::profile::add_n(&crate::profile::JOBS_EXECUTED, *n as u64);
        }
        r
    }

    fn run_jobs_inner(&self) -> Result<usize, ExceptionInfo> {
        // KYVELIX-W140A: the job pump runs arbitrary JS (promise reactions,
        // async continuations) on the runtime — enter the thread-affinity
        // guard. Same-thread reentry (a job calling back into the engine)
        // bypasses; a second thread inside the runtime is a violation.
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W82A: jobs can recurse just like evals — guard this thread.
        self.refresh_stack_top();
        // KYVELIX-W488A: resolve any completed async host calls into JS
        // promises before draining microtasks. Fast path is one atomic load
        // when no async bridge is installed on this context.
        let _ = crate::async_host::pump_context_with(self.raw() as usize, |code, file| {
            self.eval_value_ref(code, file)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        let mut count = 0usize;
        loop {
            // KYVELIX-W470A: JS_ExecutePendingJob returns 0 when the queue is
            // empty, so the separate JS_IsJobPending probe is redundant.
            let mut pctx: *mut crate::ffi::JSContext = std::ptr::null_mut();
            let ret = unsafe { crate::ffi::JS_ExecutePendingJob(self.raw_rt(), &mut pctx) };
            if ret < 0 {
                // Exception inside the job's context.
                if !pctx.is_null() {
                    let exc = unsafe { crate::ffi::JS_GetException(pctx) };
                    let name = prop_string(pctx, exc, "name").unwrap_or_else(|| "Error".into());
                    let message = prop_string(pctx, exc, "message").unwrap_or_default();
                    let raw_stack = prop_string(pctx, exc, "stack").unwrap_or_default();
                    unsafe { crate::ffi::JS_FreeValue(pctx, exc) };
                    return Err(ExceptionInfo {
                        name,
                        message,
                        stack: Vec::new(),
                        raw_stack,
                    });
                }
                return Err(ExceptionInfo {
                    name: "Error".into(),
                    message: "pending job failed".into(),
                    stack: Vec::new(),
                    raw_stack: String::new(),
                });
            }
            if ret == 0 {
                break; // defensive: queue reported empty
            }
            count += ret as usize;
        }
        Ok(count)
    }

    /// Convenience: eval, then drain jobs. The eval result is the script
    /// completion value; promise semantics are observed via side effects or
    /// by eval'ing a probe afterwards.
    pub fn eval_and_run_jobs(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<RemoteObject, ExceptionInfo> {
        let out = self.eval(code, filename);
        let result = out.result?;
        self.run_jobs()?;
        Ok(result)
    }
}

fn prop_string(
    ctx: *mut crate::ffi::JSContext,
    obj: crate::ffi::JSValue,
    name: &str,
) -> Option<String> {
    let c = std::ffi::CString::new(name).ok()?;
    let p = unsafe { crate::ffi::JS_GetPropertyStr(ctx, obj, c.as_ptr()) };
    if crate::ffi::js_value_get_tag(p) == crate::ffi::JS_TAG_EXCEPTION as i32 {
        unsafe {
            let e = crate::ffi::JS_GetException(ctx);
            crate::ffi::JS_FreeValue(ctx, e);
        }
        return None;
    }
    let tag = crate::ffi::js_value_get_tag(p) as i64;
    if tag == crate::ffi::JS_TAG_UNDEFINED || tag == crate::ffi::JS_TAG_NULL {
        unsafe { crate::ffi::JS_FreeValue(ctx, p) };
        return None;
    }
    let mut len: usize = 0;
    let s = unsafe { crate::ffi::js_to_cstring_len(ctx, &mut len, p) };
    let out = if s.is_null() {
        None
    } else {
        let st = unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(s.cast::<u8>(), len))
                .to_string()
        };
        unsafe { crate::ffi::JS_FreeCString(ctx, s) };
        Some(st)
    };
    unsafe { crate::ffi::JS_FreeValue(ctx, p) };
    out
}
