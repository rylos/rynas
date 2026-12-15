//! Log capture for tests that check what a (current-thread) test logs.
//!
//! `tracing` caches each call site's interest globally. While a single dispatcher is
//! registered in the whole process, a call site first reached on *another* test thread (one
//! without a subscriber) is asked of that thread's default only and cached as "never": a log
//! line this test then expects is silently dropped (the flaky
//! `credentials_stay_in_ram_and_out_of_the_index_logs_and_answers`, whose handler other tests
//! call directly). A second dispatcher kept alive for the test makes `tracing` ask every
//! registered dispatcher, ours included, for every call site registered meanwhile.

use tracing::Dispatch;
use tracing::subscriber::{DefaultGuard, NoSubscriber};

/// This thread's subscriber until dropped.
pub(crate) struct Guard {
    _default: DefaultGuard,
    _keep: Dispatch,
}

/// Sets `sub` as this thread's subscriber; every call site reaches it, whatever other test
/// threads log or register meanwhile.
pub(crate) fn set_default<S: tracing::Subscriber + Send + Sync + 'static>(sub: S) -> Guard {
    let default = tracing::subscriber::set_default(sub);
    // registering a second dispatcher also rebuilds every call site's interest with ours
    let keep = Dispatch::new(NoSubscriber::default());
    Guard { _default: default, _keep: keep }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn reached() {
        tracing::info!("testlog: reached");
    }

    /// The call site is registered first on a thread without a subscriber, then reached here:
    /// with a plain `set_default` (and no other dispatcher alive) its line was lost.
    #[test]
    fn a_call_site_first_reached_on_another_thread_still_logs_here() {
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt().with_writer(move || w.clone()).with_ansi(false).finish();
        let _g = super::set_default(sub);
        std::thread::spawn(reached).join().unwrap();
        reached();
        let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        assert!(text.contains("testlog: reached"), "{text:?}");
    }
}
