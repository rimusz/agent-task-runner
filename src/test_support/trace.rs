//! Capture a test's logs without losing events to another test thread.
//!
//! `tracing::subscriber::with_default` alone is racy when tests run on
//! several threads. tracing-core caches, per log call site, whether any
//! subscriber wants it. While at most one dispatcher is registered, the
//! first hit of a call site asks only the *current thread's* default. So
//! when test A has its capturing subscriber up and test B, on a thread with
//! no subscriber, reaches a log line first, that line is cached as "never"
//! and A's capture misses it (main CI: one INFO line missing from a hub
//! test's log while the line after it was there).
//!
//! [`with_default`] keeps one extra, silent dispatcher registered for the
//! whole test run, so tracing-core always asks every live subscriber, and
//! the capturing one says yes. Use it (or [`set_default`]) instead of the
//! tracing functions.

use std::sync::OnceLock;
use tracing::Dispatch;

/// [`tracing::subscriber::with_default`] without the call site race.
pub fn with_default<T, S>(subscriber: S, f: impl FnOnce() -> T) -> T
where
    S: tracing::Subscriber + Send + Sync + 'static,
{
    keep_two_dispatchers();
    tracing::subscriber::with_default(subscriber, f)
}

/// [`tracing::subscriber::set_default`] without the call site race.
pub fn set_default<S>(subscriber: S) -> tracing::subscriber::DefaultGuard
where
    S: tracing::Subscriber + Send + Sync + 'static,
{
    keep_two_dispatchers();
    tracing::subscriber::set_default(subscriber)
}

/// Register the silent dispatcher once; it lives for the process.
pub fn keep_two_dispatchers() {
    static SILENT: OnceLock<Dispatch> = OnceLock::new();
    SILENT.get_or_init(|| Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}
