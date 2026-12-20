//! Minimal RFC 6455 WebSocket client for Slack Socket Mode.
//!
//! Supports `wss://` (via `rustls` + `webpki-roots` + `ring`, already in the
//! dependency graph) and `ws://` (for loopback unit tests).

use anyhow::{anyhow, bail, Context, Result};
use ring::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

pub fn parse_ws_url(url: &str) -> Result<WsUrl> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        bail!("unsupported websocket scheme");
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        bail!("websocket url missing host");
    }
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if let Some(bracket) = authority.strip_prefix('[') {
        let end = bracket
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host in websocket url"))?;
        let host = bracket[..end].to_string();
        let after = &bracket[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().context("invalid websocket port")?
        } else if after.is_empty() {
            default_port
        } else {
            bail!("invalid websocket authority");
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().context("invalid websocket port")?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        bail!("websocket url missing host");
    }
    Ok(WsUrl {
        tls,
        host,
        port,
        path_and_query,
    })
}

/// Strip query string (such as Slack's `ticket=...`) before logging a WS URL.
pub fn redact_ws_url(url: &str) -> String {
    url.split('?').next().unwrap_or(url).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
    Timeout,
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Transport {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.set_read_timeout(dur),
            Transport::Tls(s) => s.sock.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.set_write_timeout(dur),
            Transport::Tls(s) => s.sock.set_write_timeout(dur),
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.read(buf),
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

pub struct WsClient {
    stream: Transport,
    buf: Vec<u8>,
    rng: SystemRandom,
}

impl WsClient {
    pub fn connect(url: &str, connect_timeout: Duration, read_timeout: Duration) -> Result<Self> {
        let parsed = parse_ws_url(url)?;
        let addr_str = if parsed.host.contains(':') {
            format!("[{}]:{}", parsed.host, parsed.port)
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let mut addrs = addr_str
            .to_socket_addrs()
            .with_context(|| format!("resolve {}", parsed.host))?;
        let mut last_err = None;
        let mut tcp = None;
        for addr in &mut addrs {
            match TcpStream::connect_timeout(&addr, connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            last_err
                .map(|e| anyhow!("connect {}: {e}", parsed.host))
                .unwrap_or_else(|| anyhow!("no addresses resolved for {}", parsed.host))
        })?;
        tcp.set_read_timeout(Some(connect_timeout))?;
        tcp.set_write_timeout(Some(connect_timeout))?;

        let mut stream = if parsed.tls {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            // rustls 0.23.48 deprecated the ring provider (no post-quantum key
            // exchange); atr builds rustls on ring only, so keep it until a move
            // to another provider is made on purpose.
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .context("tls protocol versions")?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| anyhow!("invalid TLS server name {}", parsed.host))?;
            let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
                .context("create TLS connection")?;
            Transport::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            Transport::Plain(tcp)
        };

        let rng = SystemRandom::new();
        let mut key_bytes = [0u8; 16];
        rng.fill(&mut key_bytes)
            .map_err(|_| anyhow!("random bytes failed"))?;
        let key_b64 = base64_encode(&key_bytes);

        let host_header =
            if (parsed.tls && parsed.port == 443) || (!parsed.tls && parsed.port == 80) {
                parsed.host.clone()
            } else {
                format!("{}:{}", parsed.host, parsed.port)
            };
        let req = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n",
            parsed.path_and_query, host_header, key_b64
        );
        stream
            .write_all(req.as_bytes())
            .context("write websocket upgrade")?;
        stream.flush().context("flush websocket upgrade")?;

        let mut resp = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = find_crlfcrlf(&resp) {
                break pos;
            }
            if resp.len() >= MAX_HANDSHAKE_BYTES {
                bail!("websocket handshake response too large");
            }
            let n = stream.read(&mut tmp).context("read websocket handshake")?;
            if n == 0 {
                bail!("websocket closed during handshake");
            }
            resp.extend_from_slice(&tmp[..n]);
        };

        let header_bytes = &resp[..header_end];
        let leftover = resp[header_end + 4..].to_vec();
        let header_str = std::str::from_utf8(header_bytes).context("handshake header utf-8")?;
        let mut lines = header_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        if !status_line.contains(" 101 ") && !status_line.ends_with(" 101") {
            bail!("websocket upgrade rejected: {status_line}");
        }
        let expected_accept = accept_key(&key_b64);
        let mut got_accept = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    got_accept = Some(v.trim().to_string());
                }
            }
        }
        if got_accept.as_deref() != Some(expected_accept.as_str()) {
            bail!("websocket Sec-WebSocket-Accept mismatch");
        }

        stream.set_read_timeout(Some(read_timeout))?;
        stream.set_write_timeout(Some(Duration::from_secs(15)))?;

        Ok(Self {
            stream,
            buf: leftover,
            rng,
        })
    }

    pub fn read_message(&mut self) -> Result<WsMessage> {
        let mut text_acc: Option<Vec<u8>> = None;
        loop {
            let (fin, opcode, payload) = match self.read_frame() {
                Ok(frame) => frame,
                Err(ReadErr::Timeout) => {
                    if text_acc.is_none() {
                        return Ok(WsMessage::Timeout);
                    }
                    bail!("websocket timed out mid-message");
                }
                Err(ReadErr::Eof) => return Ok(WsMessage::Close),
                Err(ReadErr::Other(e)) => return Err(e),
            };
            match opcode {
                0x8 => return Ok(WsMessage::Close),
                0x9 => return Ok(WsMessage::Ping(payload)),
                0xA => return Ok(WsMessage::Pong(payload)),
                0x1 => {
                    if fin {
                        let s = String::from_utf8(payload).context("websocket text utf-8")?;
                        return Ok(WsMessage::Text(s));
                    }
                    text_acc = Some(payload);
                }
                0x0 => {
                    let Some(acc) = text_acc.as_mut() else {
                        bail!("unexpected websocket continuation frame");
                    };
                    if acc.len() + payload.len() > MAX_MESSAGE_BYTES {
                        bail!("websocket message exceeds max size");
                    }
                    acc.extend_from_slice(&payload);
                    if fin {
                        let full = text_acc.take().unwrap_or_default();
                        let s = String::from_utf8(full).context("websocket text utf-8")?;
                        return Ok(WsMessage::Text(s));
                    }
                }
                0x2 => {
                    // Ignore binary frames if any arrive.
                    if fin && text_acc.is_none() {
                        continue;
                    }
                }
                other => bail!("unsupported websocket opcode {other:#x}"),
            }
        }
    }

    pub fn send_text(&mut self, text: &str) -> Result<()> {
        self.write_frame(0x1, text.as_bytes())
    }

    pub fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        self.write_frame(0x9, payload)
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.write_frame(0xA, payload)
    }

    pub fn send_close(&mut self) -> Result<()> {
        self.write_frame(0x8, &[])
    }

    fn read_exact_buf(
        &mut self,
        out: &mut [u8],
        allow_timeout_at_start: bool,
    ) -> std::result::Result<(), ReadErr> {
        let mut filled = 0;
        if !self.buf.is_empty() {
            let take = out.len().min(self.buf.len());
            out[..take].copy_from_slice(&self.buf[..take]);
            self.buf.drain(..take);
            filled += take;
        }
        while filled < out.len() {
            match self.stream.read(&mut out[filled..]) {
                Ok(0) => return Err(ReadErr::Eof),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if (e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut)
                        && allow_timeout_at_start
                        && filled == 0 =>
                {
                    return Err(ReadErr::Timeout);
                }
                Err(e) => return Err(ReadErr::Other(anyhow!("websocket read: {e}"))),
            }
        }
        Ok(())
    }

    fn read_frame(&mut self) -> std::result::Result<(bool, u8, Vec<u8>), ReadErr> {
        let mut head = [0u8; 2];
        self.read_exact_buf(&mut head, true)?;
        let fin = (head[0] & 0x80) != 0;
        let opcode = head[0] & 0x0f;
        let masked = (head[1] & 0x80) != 0;
        let len7 = (head[1] & 0x7f) as u64;
        let len: usize = if len7 < 126 {
            len7 as usize
        } else if len7 == 126 {
            let mut ext = [0u8; 2];
            self.read_exact_buf(&mut ext, false)?;
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            self.read_exact_buf(&mut ext, false)?;
            let v = u64::from_be_bytes(ext);
            usize::try_from(v).map_err(|_| ReadErr::Other(anyhow!("websocket frame too large")))?
        };
        if len > MAX_MESSAGE_BYTES {
            return Err(ReadErr::Other(anyhow!(
                "websocket frame size {len} exceeds limit"
            )));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.read_exact_buf(&mut mask, false)?;
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.read_exact_buf(&mut payload, false)?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
        }
        Ok((fin, opcode, payload))
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut mask = [0u8; 4];
        self.rng
            .fill(&mut mask)
            .map_err(|_| anyhow!("random mask failed"))?;
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream
            .write_all(&frame)
            .context("write websocket frame")?;
        self.stream.flush().context("flush websocket frame")?;
        Ok(())
    }
}

enum ReadErr {
    Timeout,
    Eof,
    Other(anyhow::Error),
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(crate) fn accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + WS_GUID.len());
    input.push_str(client_key);
    input.push_str(WS_GUID);
    let d = digest(&SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    base64_encode(d.as_ref())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
