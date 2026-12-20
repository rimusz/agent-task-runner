//! #494: a remote worker reached over a real `https://` `status_url`.
//!
//! Worker `m2` sits behind a TLS front on loopback, as a worker behind
//! Tailscale Serve or another TLS terminator does: the front holds a
//! certificate for `worker-b.test` signed by a test root made for this run
//! (`rcgen`), decrypts each request and passes it on to the worker's plain
//! listener with the `Host` it got. The hub reaches it by name: the unit
//! test seam of [`worker_agent`] resolves `*.test` to loopback and adds the
//! test root to the webpki roots ([`TEST_TLS`]). The name is not loopback,
//! so the key travels only because the URL is `https://`. Everything else
//! (the TLS handshake and certificate check, `/status` reads, task commands,
//! Confirm taps, listings) is the production path.

use super::layouts::{from_worker, queue, remote, texts};
use super::*;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Pki {
    /// A certificate for `worker-b.test` from the test root.
    trusted: Arc<rustls::ServerConfig>,
    /// A self-signed one for `worker-c.test` the hub does not trust.
    untrusted: Arc<rustls::ServerConfig>,
}

// The ring provider is deprecated since rustls 0.23.48 (no post-quantum key
// exchange); the tests use the same provider as the build.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn server_config(cert: &rcgen::Certificate, key: &rcgen::KeyPair) -> Arc<rustls::ServerConfig> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap(),
    )
}

/// The test root, made once per test binary, and the hub's trust in it.
fn pki() -> &'static Pki {
    static PKI: std::sync::OnceLock<Pki> = std::sync::OnceLock::new();
    PKI.get_or_init(|| {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
        let root_key = KeyPair::generate().unwrap();
        let mut root_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        root_params
            .distinguished_name
            .push(DnType::CommonName, "atr test root");
        let root = root_params.self_signed(&root_key).unwrap();
        let issuer = Issuer::new(root_params, root_key);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["worker-b.test".to_string()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let other_key = KeyPair::generate().unwrap();
        let other = CertificateParams::new(vec!["worker-c.test".to_string()])
            .unwrap()
            .self_signed(&other_key)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots.add(root.der().clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let _ = TEST_TLS.set(Arc::new(client));
        Pki {
            trusted: server_config(&leaf, &leaf_key),
            untrusted: server_config(&other, &other_key),
        }
    })
}

/// A TLS front on a loopback port for the plain HTTP worker at `backend`
/// (`127.0.0.1:<port>`): its port, and how many requests got through the
/// handshake.
fn tls_front(cfg: Arc<rustls::ServerConfig>, backend: String) -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for tcp in l.incoming().flatten() {
            let (cfg, backend, h) = (cfg.clone(), backend.clone(), h.clone());
            std::thread::spawn(move || {
                let _ = relay(tcp, cfg, &backend, &h);
            });
        }
    });
    (port, hits)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// One request: decrypt it, pass it on with `Connection: close`, send the
/// whole answer back encrypted.
fn relay(
    tcp: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
    backend: &str,
    hits: &AtomicUsize,
) -> std::io::Result<()> {
    tcp.set_read_timeout(Some(Duration::from_secs(120)))?;
    let conn = rustls::ServerConnection::new(cfg).map_err(std::io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        let n = tls.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let len = head
        .split("\r\n")
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < end + 4 + len {
        let n = tls.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    hits.fetch_add(1, Ordering::SeqCst);
    let lines: Vec<&str> = head
        .split("\r\n")
        .filter(|l| !l.to_ascii_lowercase().starts_with("connection:"))
        .collect();
    let mut up = TcpStream::connect(backend)?;
    up.write_all(format!("{}\r\nConnection: close\r\n\r\n", lines.join("\r\n")).as_bytes())?;
    up.write_all(&buf[end + 4..])?;
    let mut resp = Vec::new();
    up.read_to_end(&mut resp)?;
    tls.write_all(&resp)?;
    tls.conn.send_close_notify();
    tls.flush()
}

#[test]
fn a_remote_worker_over_https_takes_commands_and_listings_from_the_hub() {
    let pki = pki();
    let m = mesh();
    let m2 = remote(&m, "m2", "web", "");
    // A TLS terminator passes the name it was reached by: the worker
    // allows it, as for a Tailscale Serve name.
    m2.shared.config.write().unwrap().allowed_hosts = vec!["worker-b.test".into()];
    let plain = m.hub.config.read().unwrap().workers[1].status_url.clone();
    let backend = plain
        .trim_start_matches("http://")
        .trim_end_matches("/status")
        .to_string();
    let (port, hits) = tls_front(pki.trusted.clone(), backend.clone());
    let url = format!("https://worker-b.test:{port}/status");
    m.hub.config.write().unwrap().workers[1].status_url = url.clone();
    // Not this host: the key goes there only because it is https.
    assert!(!crate::hub_chat::assistant::on_hub_host(&url));
    assert!(crate::hub_command::safe_url(&worker_base(&url)));
    assert!(!crate::hub_command::safe_url(&format!(
        "http://worker-b.test:{port}"
    )));

    // The hub reads m2's /status over https.
    let seen = views(&m.hub);
    let v = seen.iter().find(|v| v.worker.name == "m2").unwrap();
    assert!(v.error.is_empty(), "{}", v.error);
    assert!(v.has_repo("web"));

    // A task command by repo, its Confirm tap, a key command: all on m2.
    let outs = queue(&m, "/add web fix the header");
    let tasks = m2.shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1, "{outs:#?}");
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
    let key = tasks[0].key.clone();
    let cmd = format!("/task m2/{key}");
    let outs = say(&m.hub, &tg_msg(&cmd));
    from_worker(&cmd, &outs);
    assert!(texts(&outs).contains(&key), "{outs:#?}");

    // A listing: m2's part came over https.
    let outs = say(&m.hub, &tg_msg("/tasks"));
    from_worker("/tasks", &outs);
    let p2 = outs
        .iter()
        .find(|o| o.text.contains("<b>worker m2</b>") || o.text.starts_with("[worker m2]"))
        .unwrap_or_else(|| panic!("{outs:#?}"));
    assert!(p2.text.contains(&key), "{p2:?}");
    assert!(
        hits.load(Ordering::SeqCst) >= 5,
        "status, add, confirm, task, tasks"
    );

    // A worker whose certificate the hub does not trust gets nothing: no
    // request passes the handshake, and the reply says it was not sent.
    let (bad, bad_hits) = tls_front(pki.untrusted.clone(), backend);
    m.hub.config.write().unwrap().workers[1].status_url =
        format!("https://worker-c.test:{bad}/status");
    let said = format!(
        "worker m2 at https://worker-c.test:{bad} did not show a certificate this hub trusts ("
    );
    let out = texts(&say(&m.hub, &tg_msg(&format!("/retry m2/{key}"))));
    assert!(out.contains(&said), "{out}");
    assert!(out.ends_with("Nothing was sent."), "{out}");
    assert!(!out.contains("is not reachable"), "{out}");
    let outs = say(&m.hub, &tg_msg("/repos"));
    let last = &outs.last().unwrap().text;
    assert!(
        last.contains("No answer to /repos from") && last.contains(&format!("• {said}")),
        "{last}"
    );
    assert!(!last.contains("is not reachable"), "{last}");
    assert_eq!(bad_hits.load(Ordering::SeqCst), 0);
    assert_eq!(m2.shared.db.list_tasks().unwrap()[0].status, "queued");
}
