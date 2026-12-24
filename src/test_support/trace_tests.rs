//! The race `test_trace` closes, played out step by step on two threads.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// A subscriber that records the messages it is given.
fn recorder() -> (
    impl tracing::Subscriber + Send + Sync,
    Arc<Mutex<Vec<String>>>,
) {
    use tracing_subscriber::layer::SubscriberExt;
    #[derive(Default)]
    struct Rec(Arc<Mutex<Vec<String>>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Rec {
        fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            self.0.lock().unwrap().push(e.metadata().name().to_string());
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sub = tracing_subscriber::registry().with(Rec(seen.clone()));
    (sub, seen)
}

/// The one call site both threads hit. Fresh in this test: nothing else
/// logs from here.
fn line() {
    tracing::info!(name: "test-trace-line", "the line");
}

#[test]
fn a_line_first_hit_on_a_thread_without_a_subscriber_still_reaches_the_capture() {
    let (sub, seen) = recorder();
    let (up_tx, up_rx) = mpsc::channel();
    let (hit_tx, hit_rx) = mpsc::channel();
    let capture = std::thread::spawn(move || {
        crate::test_trace::with_default(sub, || {
            up_tx.send(()).unwrap();
            // The other thread reaches the line first.
            hit_rx.recv().unwrap();
            line();
        })
    });
    up_rx.recv().unwrap();
    line();
    hit_tx.send(()).unwrap();
    capture.join().unwrap();
    assert_eq!(*seen.lock().unwrap(), vec!["test-trace-line".to_string()]);
}
