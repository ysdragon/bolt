//! Panic boundary for Ring callbacks.
//!
//! Every function Bolt exposes to the Ring VM runs through [`run`], so a
//! panic in callback code becomes a Ring error instead of unwinding
//! through the VM's C frames.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Defines a Ring callback whose body runs behind the panic boundary.
///
/// Expands to the upstream `ring_func!` with the body routed through
/// [`run`], so every callback gets the same boundary without repeating
/// the wrapping at each call site.
macro_rules! bolt_func {
    ($name:ident, $body:expr) => {
        ::ring_lang_rs::ring_func!($name, |p: *mut ::std::ffi::c_void| {
            $crate::panic_guard::run(p, $body)
        });
    };
}

/// Runs one Ring callback body and stops a panic at the FFI boundary.
///
/// On panic the failure is logged to stderr and reported to the VM as a
/// Ring error, the same way callback bodies report ordinary errors. A
/// null `p` skips the VM error report; the VM always passes a live
/// pointer, so null only occurs in unit tests.
pub(crate) fn run<F>(p: *mut c_void, body: F)
where
    F: FnOnce(*mut c_void),
{
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| body(p))) {
        report_panic("Ring callback", &*payload);
        if !p.is_null() {
            ring_lang_rs::ring_api_error_str(p, "internal error");
        }
    }
}

/// Logs a caught panic to stderr, with its message when it carries one.
pub(crate) fn report_panic(context: &str, payload: &(dyn std::any::Any + Send)) {
    use std::io::Write;
    // Best-effort: this runs while handling a panic, so a failed
    // stderr write must never panic in turn (eprintln! would).
    let _ = writeln!(
        std::io::stderr(),
        "[bolt] internal error in {context}: {}",
        panic_message(payload)
    );
}

/// Extracts a human-readable message from a panic payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// Registers test-only callbacks. Empty unless the `test-hooks` feature
/// is enabled, so production builds expose no extra functions.
pub(crate) fn register_test_hooks(state: ring_lang_rs::RingState) {
    #[cfg(feature = "test-hooks")]
    {
        ::ring_lang_rs::ring_libinit!(@cfg state [ ] {
            "bolt_test_panic" => bolt_test_panic
        });
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let _ = state;
    }
}

/// Test hook: a callback that panics on purpose so integration tests can
/// prove the boundary turns the panic into a Ring error and the server
/// keeps answering afterwards.
#[cfg(feature = "test-hooks")]
bolt_func!(bolt_test_panic, |_p| {
    panic!("intentional panic from the test hook");
});

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn run_executes_body() {
        let called = Cell::new(false);
        run(std::ptr::null_mut(), |_| called.set(true));
        assert!(called.get(), "body should have run");
    }

    #[test]
    fn run_passes_pointer_through() {
        let mut marker = 0u8;
        let expected = std::ptr::addr_of_mut!(marker).cast::<c_void>();
        let seen = Cell::new(std::ptr::null_mut::<c_void>());
        run(expected, |p| seen.set(p));
        assert_eq!(seen.get(), expected, "body should receive the VM pointer");
    }

    #[test]
    fn run_converts_panic_to_error_outcome() {
        // Must return normally: a panic unwinding out of a Ring callback
        // would cross the VM's C frames.
        run(std::ptr::null_mut(), |_| panic!("boom"));
    }

    #[test]
    fn panic_message_reads_str_payload() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("boom");
        assert_eq!(panic_message(payload.as_ref()), "boom");
    }

    #[test]
    fn panic_message_reads_string_payload() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("boom".to_owned());
        assert_eq!(panic_message(payload.as_ref()), "boom");
    }

    #[test]
    fn panic_message_falls_back_for_other_payloads() {
        let payload: Box<dyn std::any::Any + Send> = Box::new(42u32);
        assert_eq!(panic_message(payload.as_ref()), "unknown panic");
    }
}
