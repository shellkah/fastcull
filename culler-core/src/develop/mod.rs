//! RAW develop engine (GUI-free). This module owns the two safety rails every
//! rawler call goes through: `guarded` (panic boundary) and `pool` (dedicated,
//! bounded rayon pool).

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

pub mod look;

use crate::decode::DecodeError;

/// Run `f`, turning a panic (rawler can panic on malformed files) into
/// `DecodeError::Decode` carrying the panic message.
pub fn guarded<T>(f: impl FnOnce() -> Result<T, DecodeError>) -> Result<T, DecodeError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => Err(DecodeError::Decode(panic_message(payload.as_ref()))),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    let msg = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string());
    format!("RAW decode panicked: {msg}")
}

/// The dedicated pool rawler runs in: `max(available_parallelism - 2, 1)` threads,
/// leaving cores for the UI and the JPEG pipeline.
pub fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n.saturating_sub(2).max(1))
            .thread_name(|i| format!("develop-{i}"))
            .build()
            .expect("develop thread pool")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_turns_panic_into_decode_error() {
        let r = guarded(|| -> Result<(), DecodeError> { panic!("x") });
        match r {
            Err(DecodeError::Decode(m)) => assert!(m.contains('x'), "{m}"),
            other => panic!("expected Decode error, got {other:?}"),
        }
    }

    #[test]
    fn guarded_passes_results_through() {
        assert_eq!(guarded(|| Ok(3)).unwrap(), 3);
    }

    #[test]
    fn pool_is_bounded() {
        let n = std::thread::available_parallelism().unwrap().get();
        let t = pool().current_num_threads();
        assert!((1..=n).contains(&t));
    }
}
