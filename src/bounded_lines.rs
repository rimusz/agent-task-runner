//! Line reader for child CLI output with a per-line cap. A child that writes
//! a long run of bytes without a newline cannot grow memory past
//! [`MAX_CHILD_LINE`]: the rest of that line is discarded and the line ends
//! with [`CHILD_LINE_MARK`].

/// One line from a child CLI. Longer input is cut here and the rest of the
/// line is discarded, so a missing newline cannot grow memory without a bound.
pub const MAX_CHILD_LINE: usize = 64 * 1024;
pub const CHILD_LINE_MARK: &str = "…[truncated]";

pub struct BoundedLines<R> {
    inner: R,
    buf: Vec<u8>,
    truncated: bool,
}

impl<R> BoundedLines<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            truncated: false,
        }
    }

    /// Take what fits from `avail` up to the next newline. Returns how many
    /// bytes to consume and whether a line ended.
    fn absorb(buf: &mut Vec<u8>, truncated: &mut bool, avail: &[u8]) -> (usize, bool) {
        let nl = avail.iter().position(|b| *b == b'\n');
        let end = nl.unwrap_or(avail.len());
        let take = if *truncated {
            0
        } else {
            end.min(MAX_CHILD_LINE.saturating_sub(buf.len()))
        };
        buf.extend_from_slice(&avail[..take]);
        if take < end {
            *truncated = true;
        }
        match nl {
            Some(i) => (i + 1, true),
            None => (end, false),
        }
    }

    fn at_eof(&mut self) -> Option<String> {
        if self.buf.is_empty() && !self.truncated {
            None
        } else {
            Some(self.finish())
        }
    }

    fn finish(&mut self) -> String {
        let bytes = std::mem::take(&mut self.buf);
        let truncated = self.truncated;
        self.truncated = false;
        let mut s = String::from_utf8_lossy(&bytes).into_owned();
        if s.ends_with('\r') {
            s.pop();
        }
        if truncated {
            s.push_str(CHILD_LINE_MARK);
        }
        s
    }
}

impl<R: tokio::io::AsyncBufRead + Unpin> BoundedLines<R> {
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        use tokio::io::AsyncBufReadExt;
        loop {
            let avail = self.inner.fill_buf().await?;
            if avail.is_empty() {
                return Ok(self.at_eof());
            }
            let (used, done) = Self::absorb(&mut self.buf, &mut self.truncated, avail);
            self.inner.consume(used);
            if done {
                return Ok(Some(self.finish()));
            }
        }
    }
}

impl<R: std::io::BufRead> BoundedLines<R> {
    /// Blocking twin of [`BoundedLines::next_line`] for `std::io` readers.
    pub fn next_line_blocking(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let avail = self.inner.fill_buf()?;
            if avail.is_empty() {
                return Ok(self.at_eof());
            }
            let (used, done) = Self::absorb(&mut self.buf, &mut self.truncated, avail);
            self.inner.consume(used);
            if done {
                return Ok(Some(self.finish()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_child_line_without_a_newline_is_capped_and_the_next_line_is_kept() {
        let mut raw = vec![b'a'; MAX_CHILD_LINE + 1000];
        raw.extend(b"\nsecond\n");
        let mut lines = BoundedLines::new(tokio::io::BufReader::new(std::io::Cursor::new(raw)));
        let first = lines.next_line().await.unwrap().unwrap();
        assert!(first.ends_with(CHILD_LINE_MARK), "{first}");
        assert!(first.len() < MAX_CHILD_LINE + CHILD_LINE_MARK.len() + 8);
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("second"));
        assert!(lines.next_line().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_child_line_ending_at_eof_without_newline_is_capped() {
        let raw = vec![b'b'; MAX_CHILD_LINE + 4096];
        let mut lines = BoundedLines::new(tokio::io::BufReader::with_capacity(
            8192,
            std::io::Cursor::new(raw),
        ));
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.ends_with(CHILD_LINE_MARK));
        assert_eq!(line.len(), MAX_CHILD_LINE + CHILD_LINE_MARK.len());
        assert!(lines.next_line().await.unwrap().is_none());

        let mut short = BoundedLines::new(tokio::io::BufReader::new(std::io::Cursor::new(
            b"tail-without-nl".to_vec(),
        )));
        assert_eq!(
            short.next_line().await.unwrap().as_deref(),
            Some("tail-without-nl")
        );
        assert!(short.next_line().await.unwrap().is_none());
    }

    #[test]
    fn the_blocking_reader_caps_a_long_line_the_same_way() {
        let mut raw = vec![b'c'; MAX_CHILD_LINE + 5000];
        raw.extend(b"\r\nnext\ntail");
        let mut lines = BoundedLines::new(std::io::BufReader::with_capacity(
            4096,
            std::io::Cursor::new(raw),
        ));
        let first = lines.next_line_blocking().unwrap().unwrap();
        assert_eq!(first.len(), MAX_CHILD_LINE + CHILD_LINE_MARK.len());
        assert!(first.ends_with(CHILD_LINE_MARK));
        assert_eq!(lines.next_line_blocking().unwrap().as_deref(), Some("next"));
        assert_eq!(lines.next_line_blocking().unwrap().as_deref(), Some("tail"));
        assert!(lines.next_line_blocking().unwrap().is_none());
    }
}
