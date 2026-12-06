use std::{
    ffi::{c_char, c_int},
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn elite_diagnostic_event(
        name: *const c_char,
        name_len: c_int,
        outcome: *const c_char,
        outcome_len: c_int,
        elapsed_us: u64,
        count: u64,
    );
}

/// Only static operation labels and aggregate measurements belong in the system log.
pub(crate) fn event(name: &'static str, outcome: &'static str, elapsed: Duration, count: usize) {
    // The C formatter receives an explicit byte precision for each Rust string.
    unsafe {
        elite_diagnostic_event(
            name.as_ptr().cast(),
            c_int::try_from(name.len()).unwrap_or(c_int::MAX),
            outcome.as_ptr().cast(),
            c_int::try_from(outcome.len()).unwrap_or(c_int::MAX),
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
            count as u64,
        );
    }
}

pub(crate) fn timed<T, E>(
    name: &'static str,
    count: usize,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let start = Instant::now();
    let result = operation();
    event(
        name,
        if result.is_ok() { "ok" } else { "error" },
        start.elapsed(),
        count,
    );
    result
}
