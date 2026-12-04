//! The file a service manager sends atr's stderr to (#263).
//!
//! launchd appends a LaunchAgent's stderr to its `StandardErrorPath`
//! (`~/Library/Logs/atr.boot.err`, `atr.hub.boot.err` for the hub) and never
//! rotates it. That file gets what atr prints before tracing starts, and after
//! that a copy of every log line (the console layer of
//! [`crate::logrotate::init_tracing`]), so it grows for as long as the service
//! runs: 4.8 MB in 11 days on one host.
//!
//! `atr serve` keeps it small itself. When its stderr is a regular file over
//! [`MAX_BYTES`], it copies the last [`MAX_BYTES`] of it to `<file>.1`
//! (replacing the one before) and cuts the file to nothing. It does so first
//! thing at start, before anything that can fail, and then once a minute. The
//! launcher script does the same before atr runs when the service file gives
//! it the path in `ATR_BOOT_LOG`, so a service that cannot even start atr is
//! covered. `atr doctor` warns when the file is over [`WARN_BYTES`].
//!
//! Cutting the file in place works because the service manager opened it for
//! append: the next write lands at the new end. A stderr that is not open for
//! append is left alone (a write would go to the old offset and leave a hole).
//! A terminal, a pipe, `/dev/null` and the systemd journal are not regular
//! files, so nothing happens there.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The file is cut once it is larger than this.
pub const MAX_BYTES: u64 = 1024 * 1024;
/// `atr doctor` warns above this: a file this large is not being trimmed.
pub const WARN_BYTES: u64 = 2 * MAX_BYTES;
/// Set by the service file to its stderr path, for the launcher script.
pub const ENV_PATH: &str = "ATR_BOOT_LOG";
/// How often a running `atr serve` looks at the file.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);

/// One cut of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trimmed {
    pub path: PathBuf,
    /// Size before the cut.
    pub was: u64,
    /// Bytes now in `<path>.1`.
    pub kept: u64,
}

impl Trimmed {
    /// The line atr leaves at the top of the cut file.
    pub fn note(&self) -> String {
        format!(
            "atr: {} was {}, over the {} limit; the last {} are in {} and this file starts again",
            self.path.display(),
            human(self.was),
            human(MAX_BYTES),
            human(self.kept),
            kept_path(&self.path).display()
        )
    }
}

/// `<path>.1`: where the last part of a cut file is kept.
pub fn kept_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".1");
    PathBuf::from(s)
}

/// A size in plain units (`312 KiB`, `4.6 MiB`).
pub fn human(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        let tenths = (bytes * 10 + MIB / 2) / MIB;
        if tenths.is_multiple_of(10) {
            format!("{} MiB", tenths / 10)
        } else {
            format!("{}.{} MiB", tenths / 10, tenths % 10)
        }
    } else if bytes >= KIB {
        format!("{} KiB", bytes.div_ceil(KIB))
    } else {
        format!("{bytes} B")
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::MetadataExt;

    /// The path an open file was opened by, as the kernel knows it.
    fn path_of(file: &File) -> Option<PathBuf> {
        let fd = file.as_raw_fd();
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut buf = vec![0u8; libc::PATH_MAX as usize];
            // F_GETPATH fills a buffer of PATH_MAX bytes with a C string.
            let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
            if rc == -1 {
                return None;
            }
            let end = buf.iter().position(|b| *b == 0)?;
            buf.truncate(end);
            (!buf.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(buf)))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let link = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
            link.is_absolute().then_some(link)
        }
    }

    fn same_file(file: &std::fs::Metadata, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.dev() == file.dev() && m.ino() == file.ino())
    }

    fn is_append(file: &File) -> bool {
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        flags != -1 && flags & libc::O_APPEND != 0
    }

    /// Copy the last `max` bytes of `path` to `<path>.1`, from the start of a
    /// line when there is one. Returns the bytes kept.
    fn keep_tail(path: &Path, len: u64, max: u64) -> io::Result<u64> {
        let mut src = File::open(path)?;
        let from = len.saturating_sub(max);
        src.seek(SeekFrom::Start(from))?;
        let mut tail = Vec::new();
        // Lines written since `len` was read come along, within reason.
        src.take(max.saturating_mul(2)).read_to_end(&mut tail)?;
        let start = if from == 0 {
            0
        } else {
            match tail.iter().position(|b| *b == b'\n') {
                Some(nl) if nl + 1 < tail.len() => nl + 1,
                _ => 0,
            }
        };
        let kept = kept_path(path);
        let mut tmp = kept.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut out = File::create(&tmp)?;
        out.write_all(&tail[start..])?;
        out.flush()?;
        drop(out);
        std::fs::rename(&tmp, &kept)?;
        Ok((tail.len() - start) as u64)
    }

    pub fn trim_file(out: &File, hint: Option<&Path>, max: u64) -> io::Result<Option<Trimmed>> {
        let meta = out.metadata()?;
        if !meta.is_file() || meta.len() <= max {
            return Ok(None);
        }
        let path = path_of(out)
            .filter(|p| same_file(&meta, p))
            .or_else(|| hint.filter(|p| same_file(&meta, p)).map(Path::to_path_buf))
            .ok_or_else(|| {
                io::Error::other("stderr is a file over the limit, but its path is not known")
            })?;
        if !is_append(out) {
            return Err(io::Error::other(format!(
                "{} is not open for append, so it cannot be cut in place",
                path.display()
            )));
        }
        let kept = keep_tail(&path, meta.len(), max)?;
        out.set_len(0)?;
        Ok(Some(Trimmed {
            path,
            was: meta.len(),
            kept,
        }))
    }

    pub fn stderr_file() -> io::Result<File> {
        Ok(File::from(io::stderr().as_fd().try_clone_to_owned()?))
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    pub fn trim_file(_out: &File, _hint: Option<&Path>, _max: u64) -> io::Result<Option<Trimmed>> {
        Ok(None)
    }

    pub fn stderr_file() -> io::Result<File> {
        Err(io::Error::other("not supported on this platform"))
    }
}

/// Cut `out` when it is a regular file larger than `max`: its last `max`
/// bytes go to `<path>.1`, then the file is emptied in place. `out` must be
/// open for append. `hint` is a path to try when the system cannot name the
/// file itself; it is used only when it is that same file. `Ok(None)`: not a
/// regular file, or not over `max`.
pub fn trim_file(out: &File, hint: Option<&Path>, max: u64) -> io::Result<Option<Trimmed>> {
    imp::trim_file(out, hint, max)
}

/// [`trim_file`] on this process's own stderr, with [`MAX_BYTES`].
pub fn trim_stderr() -> io::Result<Option<Trimmed>> {
    let out = imp::stderr_file()?;
    let hint = std::env::var_os(ENV_PATH)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    trim_file(&out, hint.as_deref(), MAX_BYTES)
}

/// `atr serve`, first thing: cut an oversized stderr file before anything can
/// fail, and say so at the top of the new file. A problem is one line on
/// stderr and never stops the start.
pub fn trim_at_start() {
    match trim_stderr() {
        Ok(Some(t)) => eprintln!("{}", t.note()),
        Ok(None) => {}
        Err(e) => eprintln!("atr: stderr file not trimmed: {e}"),
    }
}

/// Keep checking from a background thread for as long as the process runs.
/// A problem is logged once, not every minute.
pub fn spawn_watch() {
    let spawned = std::thread::Builder::new()
        .name("bootlog".into())
        .spawn(|| {
            let mut complained = false;
            loop {
                std::thread::sleep(CHECK_EVERY);
                match trim_stderr() {
                    Ok(Some(t)) => {
                        complained = false;
                        tracing::info!("{}", t.note());
                    }
                    Ok(None) => complained = false,
                    Err(e) if !complained => {
                        complained = true;
                        tracing::warn!("stderr file not trimmed: {e}");
                    }
                    Err(_) => {}
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("stderr file is not watched: {e}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn append(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
    }

    fn lines(n: usize) -> String {
        (0..n)
            .map(|i| format!("line {i:05} of the log\n"))
            .collect()
    }

    #[test]
    fn a_small_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atr.boot.err");
        let mut out = append(&path);
        out.write_all(lines(10).as_bytes()).unwrap();
        assert_eq!(trim_file(&out, None, 1024).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), lines(10));
        assert!(!kept_path(&path).exists());
        // Exactly at the limit is not over it.
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(trim_file(&out, None, len).unwrap(), None);
    }

    #[test]
    fn a_file_over_the_limit_is_cut_and_its_tail_kept_in_dot_1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atr.boot.err");
        let mut out = append(&path);
        let text = lines(200);
        out.write_all(text.as_bytes()).unwrap();
        let was = text.len() as u64;

        let t = trim_file(&out, None, 1000).unwrap().expect("trimmed");
        assert_eq!(t.was, was);
        assert_eq!(t.path.canonicalize().unwrap(), path.canonicalize().unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0, "cut to nothing");

        // The kept part is the end of the old file, from the start of a line.
        let kept = std::fs::read_to_string(kept_path(&path)).unwrap();
        assert_eq!(kept.len() as u64, t.kept);
        assert!(kept.len() <= 1000 && kept.len() > 900, "{}", kept.len());
        assert!(text.ends_with(&kept));
        assert!(kept.starts_with("line "), "{kept:?}");
        assert!(kept.ends_with("line 00199 of the log\n"));

        // The same handle keeps writing, at the new start: no hole.
        out.write_all(b"after the cut\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after the cut\n");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 14);

        // A second cut replaces the kept file; only one is ever kept.
        out.write_all(lines(100).as_bytes()).unwrap();
        trim_file(&out, None, 1000).unwrap().expect("trimmed again");
        let kept = std::fs::read_to_string(kept_path(&path)).unwrap();
        assert!(kept.ends_with("line 00099 of the log\n"));
        assert!(!kept.contains("line 00199"));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn one_long_line_is_kept_from_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atr.boot.err");
        let mut out = append(&path);
        out.write_all("x".repeat(5000).as_bytes()).unwrap();
        let t = trim_file(&out, None, 1000).unwrap().unwrap();
        assert_eq!(t.kept, 1000);
        assert_eq!(std::fs::metadata(kept_path(&path)).unwrap().len(), 1000);
    }

    #[test]
    fn a_file_not_open_for_append_is_not_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        let mut out = File::create(&path).unwrap();
        out.write_all(lines(200).as_bytes()).unwrap();
        let err = trim_file(&out, None, 1000).unwrap_err().to_string();
        assert!(err.contains("not open for append"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), lines(200));
        assert!(!kept_path(&path).exists());
    }

    #[test]
    fn something_that_is_not_a_regular_file_is_left_alone() {
        let null = OpenOptions::new().append(true).open("/dev/null").unwrap();
        assert_eq!(trim_file(&null, None, 0).unwrap(), None);
    }

    #[test]
    fn sizes_read_in_plain_units() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1024), "1 KiB");
        assert_eq!(human(300 * 1024 + 1), "301 KiB");
        assert_eq!(human(MAX_BYTES), "1 MiB");
        assert_eq!(human(4_838_238), "4.6 MiB");
        assert_eq!(human(WARN_BYTES), "2 MiB");
        let t = Trimmed {
            path: PathBuf::from("/h/Library/Logs/atr.boot.err"),
            was: 4_838_238,
            kept: MAX_BYTES,
        };
        assert_eq!(
            t.note(),
            "atr: /h/Library/Logs/atr.boot.err was 4.6 MiB, over the 1 MiB limit; the last 1 MiB are in /h/Library/Logs/atr.boot.err.1 and this file starts again"
        );
    }
}
