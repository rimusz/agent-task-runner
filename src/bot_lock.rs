//! One receiver per bot token (#447). A Telegram bot token has one
//! `getUpdates` poller and a Slack app token one Socket Mode receiver; two
//! of them split or steal each other's updates. A host can run two atr
//! services (the worker on `config.toml`, the hub on `hub.toml`), and the
//! bot may be turned on in either file. Before a receiver starts it takes a
//! lock file beside its config, named after a hash of the token (never the
//! token itself). The lock is held while the receiver runs; a second
//! process with the same token finds it taken, does not receive, and says
//! so in its log until the first one stops. Sending is not affected.
//!
//! The two files of one host sit in one directory, so they meet on the same
//! lock. Telegram itself refuses a second poller anywhere with HTTP 409; the
//! poll loop logs that as an error too (`telegram::poll_once`).

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Which receiver a lock is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Telegram,
    Slack,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Telegram => "telegram",
            Kind::Slack => "slack",
        }
    }
}

/// How often a process that may not receive says so again.
pub const REPEAT: Duration = Duration::from_secs(600);

/// The lock file for `token` beside `config_path`. The name holds a short
/// hash of the kind, the API base (tests point bots at fake servers) and
/// the token; nothing in it can be turned back into the token.
pub fn lock_path(config_path: &Path, kind: Kind, api_base: &str, token: &str) -> PathBuf {
    let dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let hash = crate::util::sha256_hex(
        format!("atr-bot-lock\0{}\0{}\0{}", kind.as_str(), api_base, token).as_bytes(),
    );
    dir.join(format!(".atr-{}-bot-{}.lock", kind.as_str(), &hash[..16]))
}

/// A held lock; released when dropped (or when the process ends).
#[derive(Debug)]
pub struct Claim {
    file: File,
    path: PathBuf,
}

/// Unlock on drop instead of relying on the close. The lock belongs to the
/// open file description, and a child forked by another thread holds a copy
/// of it until it execs, so closing our fd alone can leave the lock held
/// for a moment after the receiver let it go.
impl Drop for Claim {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl Claim {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Why a lock was not taken.
#[derive(Debug)]
pub enum Refused {
    /// Another process holds it: it receives for this token.
    Busy(PathBuf),
    /// The lock file could not be opened (a directory that cannot be
    /// written). The caller receives anyway: Telegram's 409 still guards.
    Io(PathBuf, std::io::Error),
}

/// Take the lock for `token`. Never blocks.
pub fn claim(
    config_path: &Path,
    kind: Kind,
    api_base: &str,
    token: &str,
) -> Result<Claim, Refused> {
    let path = lock_path(config_path, kind, api_base, token);
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => return Err(Refused::Io(path, e)),
    };
    match file.try_lock() {
        Ok(()) => Ok(Claim { file, path }),
        Err(TryLockError::WouldBlock) => Err(Refused::Busy(path)),
        Err(TryLockError::Error(e)) => Err(Refused::Io(path, e)),
    }
}

/// What a receiver loop keeps between turns: the lock it holds (for which
/// token) and when it last said it may not receive.
#[derive(Debug)]
pub struct Holder {
    kind: Kind,
    held: Option<(PathBuf, Claim)>,
    last_said: Option<Instant>,
}

impl Holder {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            held: None,
            last_said: None,
        }
    }

    /// True when this process may receive for `token`: it holds the lock,
    /// takes it now, or the lock file cannot be used at all (warned). A
    /// different token than the held one gives the old lock up first.
    pub fn may_receive(&mut self, config_path: &Path, api_base: &str, token: &str) -> bool {
        let want = lock_path(config_path, self.kind, api_base, token);
        if self.held.as_ref().is_some_and(|(p, _)| *p == want) {
            return true;
        }
        self.held = None;
        match claim(config_path, self.kind, api_base, token) {
            Ok(c) => {
                if self.last_said.take().is_some() {
                    tracing::info!(
                        "{}: the other process with this bot token stopped; this one receives now",
                        self.kind.as_str()
                    );
                }
                self.held = Some((want, c));
                true
            }
            Err(Refused::Busy(path)) => {
                if self.last_said.is_none_or(|t| t.elapsed() >= REPEAT) {
                    self.last_said = Some(Instant::now());
                    tracing::error!(
                        lock = %path.display(),
                        "{}",
                        busy_text(self.kind)
                    );
                }
                false
            }
            Err(Refused::Io(path, e)) => {
                if self.last_said.is_none_or(|t| t.elapsed() >= REPEAT) {
                    self.last_said = Some(Instant::now());
                    tracing::warn!(
                        lock = %path.display(),
                        "{}: cannot use the one-receiver lock ({e}); receiving without it",
                        self.kind.as_str()
                    );
                }
                true
            }
        }
    }

    /// Give the lock up (the receiver was turned off).
    pub fn release(&mut self) {
        self.held = None;
        self.last_said = None;
    }

    pub fn holds(&self) -> bool {
        self.held.is_some()
    }
}

/// The error a second receiver logs.
pub fn busy_text(kind: Kind) -> String {
    let section = kind.as_str();
    format!(
        "{section}: another atr process on this host already receives for this bot token, so this one does not. \
         One bot token has one receiver: set [{section}] enabled = false in every config but one \
         (on a host with a hub service: on in hub.toml or in config.toml, never both). Sending alerts still works."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_per_token_and_the_second_takes_over_when_the_first_stops() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.toml");
        let worker = dir.path().join("config.toml");
        let base = "https://api.example.com";
        let mut a = Holder::new(Kind::Telegram);
        let mut b = Holder::new(Kind::Telegram);
        assert!(a.may_receive(&hub, base, "tok-1"));
        assert!(a.may_receive(&hub, base, "tok-1"), "held stays held");
        assert!(
            !b.may_receive(&worker, base, "tok-1"),
            "same dir, same token"
        );
        assert!(!b.holds());
        // Another token, or the other kind, is another lock.
        let mut c = Holder::new(Kind::Telegram);
        assert!(c.may_receive(&worker, base, "tok-2"));
        let mut s = Holder::new(Kind::Slack);
        assert!(s.may_receive(&worker, base, "tok-1"));
        a.release();
        assert!(b.may_receive(&worker, base, "tok-1"), "free again");
        assert!(!a.may_receive(&hub, base, "tok-1"));
    }

    #[test]
    fn a_copy_of_the_lock_fd_does_not_keep_it_after_release() {
        // What a child forked by another thread holds until it execs.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let mut a = Holder::new(Kind::Telegram);
        let mut b = Holder::new(Kind::Telegram);
        assert!(a.may_receive(&cfg, "x", "tok"));
        let forked = a.held.as_ref().unwrap().1.file.try_clone().unwrap();
        a.release();
        assert!(
            b.may_receive(&cfg, "x", "tok"),
            "free while the copy is open"
        );
        drop(forked);
    }

    #[test]
    fn a_new_token_gives_the_old_lock_up() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let mut a = Holder::new(Kind::Telegram);
        let mut b = Holder::new(Kind::Telegram);
        assert!(a.may_receive(&cfg, "x", "old"));
        assert!(a.may_receive(&cfg, "x", "new"));
        assert!(
            b.may_receive(&cfg, "x", "old"),
            "old token's lock was given up"
        );
    }

    #[test]
    fn the_lock_name_never_holds_the_token() {
        let p = lock_path(
            Path::new("/home/user/.config/atr/hub.toml"),
            Kind::Telegram,
            "https://api.telegram.org",
            "123456:secret-token",
        );
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".atr-telegram-bot-"), "{name}");
        assert!(
            !name.contains("secret") && !name.contains("123456"),
            "{name}"
        );
        assert_eq!(p.parent().unwrap(), Path::new("/home/user/.config/atr"));
        // Same token, same file for both configs of one host.
        let q = lock_path(
            Path::new("/home/user/.config/atr/config.toml"),
            Kind::Telegram,
            "https://api.telegram.org",
            "123456:secret-token",
        );
        assert_eq!(p, q);
        // A bare file name uses the current directory.
        let r = lock_path(Path::new("config.toml"), Kind::Slack, "", "t");
        assert_eq!(r.parent().unwrap(), Path::new("."));
    }

    #[test]
    fn an_unusable_lock_dir_does_not_stop_the_receiver() {
        let mut a = Holder::new(Kind::Telegram);
        let missing = Path::new("/nonexistent-atr-dir/for/sure/config.toml");
        assert!(a.may_receive(missing, "x", "t"));
        assert!(!a.holds());
    }

    #[test]
    fn busy_text_says_what_to_change() {
        let t = busy_text(Kind::Slack);
        assert!(t.contains("[slack] enabled = false"), "{t}");
        assert!(t.contains("never both"), "{t}");
    }
}
