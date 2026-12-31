//! A phone pairing through the bridge is a client of the session server like any
//! other: it attaches to a session, and the server then reports it to the app as
//! a watcher — and, once it types, as the one driving the session
//! (DESIGN.md §14.4). This is the whole relay path over real TLS: the pairing
//! line, the `Remote` declaration the bridge sends, and the frames after it.

use std::{thread, time::Duration};

use kil_remote::{Bridge, Config, QrPayload};
use kil_term::{Client, GridSize, Program, SessionConfig, server};
use rustls::{
    SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;

const SIZE: GridSize = GridSize {
    rows: 24,
    cols: 80,
    cell_width: 8,
    cell_height: 16,
};

/// A program that stays up: the session must outlive the test's own attach.
fn long_running() -> SessionConfig {
    let mut config = SessionConfig::new(SIZE);
    config.program = Program::Command {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "sleep 60".into()],
    };
    config
}

/// Trusts anything: the test dials a bridge it started itself on loopback.
#[derive(Debug)]
struct AnyCertificate;

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A frame: a `u32` length, a kind byte, then the payload.
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(payload.len() + 1)
        .unwrap_or(u32::MAX)
        .to_le_bytes()
        .to_vec();
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

fn text(text: &str) -> Vec<u8> {
    let mut out = u32::try_from(text.len())
        .unwrap_or(u32::MAX)
        .to_le_bytes()
        .to_vec();
    out.extend_from_slice(text.as_bytes());
    out
}

/// The next frame's kind, reading it off a TLS stream.
async fn next_kind(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<u8> {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).await.ok()?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let mut body = vec![0u8; len - 1];
    stream.read_exact(&mut body).await.ok()?;
    Some(head[4])
}

/// A phone that pairs, attaches to `id`, and holds the connection open.
struct Phone {
    stream: tokio_rustls::client::TlsStream<TcpStream>,
}

impl Phone {
    async fn dial(host: &str, port: u16, code: &str, id: &str) -> Option<Self> {
        let config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(AnyCertificate))
            .with_no_client_auth();
        let connector = TlsConnector::from(std::sync::Arc::new(config));
        let tcp = TcpStream::connect((host, port)).await.ok()?;
        let name = ServerName::try_from("kil").ok()?;
        let mut stream = connector.connect(name, tcp).await.ok()?;
        stream
            .write_all(format!("KIL1 {code}\n").as_bytes())
            .await
            .ok()?;
        let mut line = String::new();
        let mut reader = BufReader::new(stream);
        AsyncBufReadExt::read_line(&mut reader, &mut line)
            .await
            .ok()?;
        assert!(
            line.starts_with("OK "),
            "the bridge paired the phone: {line}"
        );
        let mut stream = reader.into_inner();
        stream
            .write_all(&frame(1, &2u32.to_le_bytes()))
            .await
            .ok()?;
        assert_eq!(next_kind(&mut stream).await, Some(1), "hello is answered");
        stream.write_all(&frame(5, &text(id))).await.ok()?;
        assert_eq!(next_kind(&mut stream).await, Some(11), "attached");
        Some(Self { stream })
    }
}

/// Waits for `read` to see `want`, the way the app's 2 s presence poll would.
fn until(want: &[&str], read: impl Fn() -> Result<Vec<String>, std::io::Error>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if read().is_ok_and(|seen| seen == want) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the server reports {want:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn a_phone_through_the_bridge_is_reported_watching_and_driving() {
    let dir = std::env::temp_dir().join(format!("kil-phone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let client = Client::connect(&dir).unwrap();
    // The app's pane: one client of its own, like every pane in the window.
    let _pane = client
        .spawn("kil-bridge-1", long_running(), |_| {})
        .unwrap();
    assert_eq!(client.sessions().unwrap(), ["kil-bridge-1"]);

    let bridge = Bridge::start(&Config {
        dir: dir.clone(),
        port: 0,
        host: Some("127.0.0.1".to_owned()),
        launcher: None,
        public: false,
        tunnel_hostname: None,
        tunnel_token: None,
        reset_pairing: false,
    })
    .unwrap();
    let qr = {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(qr) = bridge.qr() {
                break qr;
            }
            assert!(std::time::Instant::now() < deadline, "the QR becomes ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    // Nobody is on the session yet: no marks.
    until(&[], || client.watchers());
    until(&[], || client.controlling());

    let mut phone = Phone::dial("127.0.0.1", qr.port, &qr.code, "kil-bridge-1")
        .await
        .expect("the phone attaches through the bridge");
    // Attached without typing: watching, never driving.
    until(&["kil-bridge-1"], || client.watchers());
    until(&[], || client.controlling());

    // It types: the session reads as driven, not just watched.
    phone
        .stream
        .write_all(&frame(6, b"echo hi\n"))
        .await
        .unwrap();
    until(&["kil-bridge-1"], || client.controlling());
    until(&["kil-bridge-1"], || client.watchers());

    drop(phone);
    until(&[], || client.watchers());
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

type TlsReader = BufReader<tokio_rustls::client::TlsStream<TcpStream>>;

async fn tls_connect(port: u16) -> Option<TlsReader> {
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AnyCertificate))
        .with_no_client_auth();
    let connector = TlsConnector::from(std::sync::Arc::new(config));
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let stream = connector
        .connect(ServerName::try_from("kil").ok()?, tcp)
        .await
        .ok()?;
    Some(BufReader::new(stream))
}

async fn say(reader: &mut TlsReader, line: &str) -> Option<String> {
    reader
        .get_mut()
        .write_all(format!("{line}\n").as_bytes())
        .await
        .ok()?;
    let mut reply = String::new();
    let read = reader.read_line(&mut reply).await.ok()?;
    if read == 0 {
        return None;
    }
    Some(reply.trim().to_owned())
}

/// Sends one auth line on a fresh TLS connection and returns the bridge's
/// reply (`None` on hangup).
async fn auth_line(port: u16, line: &str) -> Option<String> {
    let mut conn = tls_connect(port).await?;
    say(&mut conn, line).await
}

/// `KIL4 <code> <name>`: returns the token and the new device id.
async fn pair_phone(port: u16, code: &str, name: &str) -> (String, String) {
    let Some(reply) = auth_line(port, &format!("KIL4 {code} {name}")).await else {
        panic!("the bridge answers KIL4");
    };
    let Some(body) = reply.strip_prefix("OK ") else {
        panic!("KIL4 pairs: {reply}");
    };
    let Some((token, id)) = body.split_once(' ') else {
        panic!("KIL4 returns token and device id: {reply}");
    };
    (token.to_owned(), id.to_owned())
}

/// `KIL1 <code>`: returns the token only.
async fn pair_kil1(port: u16, code: &str) -> String {
    let Some(reply) = auth_line(port, &format!("KIL1 {code}")).await else {
        panic!("the bridge answers KIL1");
    };
    let Some(token) = reply.strip_prefix("OK ") else {
        panic!("KIL1 pairs: {reply}");
    };
    token.to_owned()
}

/// A full `KIL3` exchange whose first line is `first` ("KIL3" or
/// "KIL3 <id>"), returning the reply to RESP.
async fn kil3_with(port: u16, first: &str, token: &str, fingerprint: &str) -> Option<String> {
    let mut conn = tls_connect(port).await?;
    let chal = say(&mut conn, first).await?;
    let nonce = chal.strip_prefix("CHAL ")?;
    let answer = kil3_answer(token, nonce, fingerprint);
    say(&mut conn, &format!("RESP {answer}")).await
}

/// Dials with a paired device's token (`KIL3 <id>`), attaches to `session` and
/// holds the relay open.
async fn phone_attach(
    port: u16,
    token: &str,
    fingerprint: &str,
    device_id: &str,
    session: &str,
) -> Option<Phone> {
    let mut conn = tls_connect(port).await?;
    let chal = say(&mut conn, &format!("KIL3 {device_id}")).await?;
    let nonce = chal.strip_prefix("CHAL ")?;
    let answer = kil3_answer(token, nonce, fingerprint);
    let reply = say(&mut conn, &format!("RESP {answer}")).await?;
    assert!(reply.starts_with("OK device"), "KIL3 accepted: {reply}");
    let mut stream = conn.into_inner();
    stream
        .write_all(&frame(1, &2u32.to_le_bytes()))
        .await
        .ok()?;
    assert_eq!(next_kind(&mut stream).await, Some(1), "hello is answered");
    stream.write_all(&frame(5, &text(session))).await.ok()?;
    assert_eq!(next_kind(&mut stream).await, Some(11), "attached");
    Some(Phone { stream })
}

fn hex32(text: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    out
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The phone-side KIL3 answer, computed the way the spec defines it.
fn kil3_answer(token_hex: &str, nonce_hex: &str, fingerprint_hex: &str) -> String {
    let key_bytes = ring::digest::digest(&ring::digest::SHA256, &hex32(token_hex));
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key_bytes.as_ref());
    let mut message = b"kil-auth-v3".to_vec();
    message.push(0);
    message.extend_from_slice(&hex32(nonce_hex));
    message.push(0);
    message.extend_from_slice(&hex32(fingerprint_hex));
    to_hex(ring::hmac::sign(&key, &message).as_ref())
}

fn bridge_config(dir: &std::path::Path, reset_pairing: bool) -> Config {
    Config {
        dir: dir.to_owned(),
        port: 0,
        host: Some("127.0.0.1".to_owned()),
        launcher: None,
        public: false,
        tunnel_hostname: None,
        tunnel_token: None,
        reset_pairing,
    }
}

fn wait_for_pairing_qr(bridge: &Bridge) -> QrPayload {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(qr) = bridge.qr() {
            return qr;
        }
        assert!(std::time::Instant::now() < deadline, "the QR becomes ready");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_ready(bridge: &Bridge) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !bridge.is_ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "the bridge becomes ready"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn pairing_file(dir: &std::path::Path) -> String {
    match std::fs::read_to_string(dir.join("bridge-pairing.txt")) {
        Ok(text) => text,
        Err(err) => panic!("the pairing file exists: {err}"),
    }
}

fn verifier_hex(token: &str) -> String {
    to_hex(ring::digest::digest(&ring::digest::SHA256, &hex32(token)).as_ref())
}

/// Accepts the bridge's startup connections; aborting it closes the listener
/// and every accepted socket.
fn stoppable_session_server(dir: &std::path::Path) -> std::io::Result<tokio::task::JoinHandle<()>> {
    std::fs::create_dir_all(dir)?;
    let listener = tokio::net::UnixListener::bind(server::socket_path(dir))?;
    Ok(tokio::spawn(async move {
        let mut connections = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.push(stream);
        }
    }))
}

#[tokio::test]
async fn kil1_delivers_the_token_when_the_session_server_stops_after_qr() {
    let dir = std::env::temp_dir().join(format!("kil-pairing-relay-down-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let session = stoppable_session_server(&dir).unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&bridge);

    session.abort();
    let _ = session.await;
    std::fs::remove_file(server::socket_path(&dir)).unwrap();
    let mut conn = tls_connect(qr.port).await.expect("connect");
    let reply = say(&mut conn, &format!("KIL1 {}", qr.code))
        .await
        .expect("the token arrives even though the relay cannot connect");
    let token = reply.strip_prefix("OK ").expect("KIL1 pairs");
    assert_eq!(token.len(), 64);
    assert!(bridge.paired());

    drop(conn);
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn pairing_survives_restarts_and_reset_revokes_it() {
    let dir = std::env::temp_dir().join(format!("kil-pairing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();

    // First run: pair a phone with the code (legacy KIL1), then add a second
    // device with a fresh code: both are paired, neither revokes the other.
    let first = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&first);
    assert_eq!(qr.code.len(), 64, "256-bit pairing code");
    assert!(!first.paired());
    let token = pair_kil1(qr.port, &qr.code).await;
    assert_eq!(token.len(), 64);
    assert!(first.paired());
    let fingerprint = qr.fingerprint.clone();
    let code = qr.code.clone();
    let second_code = first.add_device().unwrap().code;
    let (token_two, id_two) = pair_phone(qr.port, &second_code, "Phone Two").await;
    assert_eq!(first.devices().len(), 2);
    first.stop();

    // Restart on the same dir: same identity, already paired, no code pending,
    // and both tokens work through KIL2 and KIL3 while a wrong KIL3 answer fails.
    let second = Bridge::start(&bridge_config(&dir, false)).unwrap();
    wait_for_ready(&second);
    assert!(second.paired(), "paired before any connection");
    assert!(second.qr().is_none(), "both codes are spent");
    let new_code = second.add_device().unwrap();
    assert_eq!(new_code.fingerprint, fingerprint);
    let mut spent = tls_connect(new_code.port).await.expect("connect");
    assert_eq!(
        say(&mut spent, &format!("KIL1 {code}")).await.as_deref(),
        Some("ERR rejected"),
        "a spent code stays spent after a restart"
    );
    drop(spent);
    let mut conn = tls_connect(new_code.port).await.expect("connect");
    assert_eq!(
        say(&mut conn, &format!("KIL2 {token}")).await.as_deref(),
        Some(format!("OK {token}").as_str()),
        "legacy clients receive the same OK payload as before KIL3"
    );
    drop(conn);
    let mut conn = tls_connect(new_code.port).await.expect("connect");
    let chal = say(&mut conn, "KIL3").await.expect("reply");
    let nonce = chal.strip_prefix("CHAL ").expect("KIL3 challenges");
    assert_eq!(nonce.len(), 64);
    let answer = kil3_answer(&token, nonce, &fingerprint);
    // Pipeline Hello with RESP: the bridge's buffered line reader must hand
    // the already-read frame bytes to the relay rather than discarding them.
    let mut outgoing = format!("RESP {answer}\n").into_bytes();
    outgoing.extend(frame(1, &2u32.to_le_bytes()));
    conn.get_mut().write_all(&outgoing).await.expect("respond");
    let mut reply = String::new();
    conn.read_line(&mut reply).await.expect("read OK");
    assert_eq!(reply.trim(), "OK device");
    assert_eq!(
        next_kind(conn.get_mut()).await,
        Some(1),
        "the pipelined Hello reaches the session server"
    );
    drop(conn);
    assert_eq!(
        kil3_with(
            new_code.port,
            &format!("KIL3 {id_two}"),
            &token_two,
            &fingerprint
        )
        .await
        .as_deref(),
        Some(format!("OK device {id_two} Phone Two").as_str()),
        "the second device is still paired after the restart"
    );
    let mut conn = tls_connect(new_code.port).await.expect("connect");
    let chal = say(&mut conn, "KIL3").await.expect("reply");
    assert!(chal.starts_with("CHAL "));
    let wrong = "00".repeat(32);
    assert_eq!(
        say(&mut conn, &format!("RESP {wrong}")).await.as_deref(),
        Some("ERR rejected")
    );
    drop(conn);
    second.stop();

    // Reset: fresh identity and code; every old token no longer authenticates.
    let third = Bridge::start(&bridge_config(&dir, true)).unwrap();
    let qr = wait_for_pairing_qr(&third);
    assert_ne!(qr.fingerprint, fingerprint);
    assert_ne!(qr.code, new_code.code);
    assert!(!third.paired());
    assert_eq!(third.devices().len(), 0);
    for old_token in [&token, &token_two] {
        let mut conn = tls_connect(qr.port).await.expect("connect");
        assert_eq!(
            say(&mut conn, &format!("KIL2 {old_token}"))
                .await
                .as_deref(),
            Some("ERR rejected")
        );
        drop(conn);
    }
    let mut conn = tls_connect(qr.port).await.expect("connect");
    let chal = say(&mut conn, "KIL3").await.expect("reply");
    let nonce = chal.strip_prefix("CHAL ").expect("KIL3 challenges");
    let answer = kil3_answer(&token, nonce, &qr.fingerprint);
    assert_eq!(
        say(&mut conn, &format!("RESP {answer}")).await.as_deref(),
        Some("ERR rejected")
    );
    drop(conn);
    let mut conn = tls_connect(qr.port).await.expect("connect");
    assert_eq!(
        say(&mut conn, &format!("KIL1 {code}")).await.as_deref(),
        Some("ERR rejected")
    );
    drop(conn);
    let mut conn = tls_connect(qr.port).await.expect("connect");
    let reply = say(&mut conn, &format!("KIL1 {}", qr.code))
        .await
        .expect("the reset permits a new pairing");
    let new_token = reply.strip_prefix("OK ").expect("new device pairs");
    assert_eq!(new_token.len(), 64);
    assert_ne!(new_token, token);
    drop(conn);
    third.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn adding_a_device_pairs_a_second_phone_without_revoking_the_first() {
    let dir = std::env::temp_dir().join(format!("kil-two-phones-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr_a = wait_for_pairing_qr(&bridge);
    let base = format!(
        "kil://127.0.0.1:{}?code={}&fp=sha256:{}&v=1",
        qr_a.port, qr_a.code, qr_a.fingerprint
    );
    assert!(qr_a.url.starts_with(&base), "the QR URL: {}", qr_a.url);
    if let Some((_, name)) = qr_a.url.split_once("&name=") {
        assert_ne!(name, "");
        assert!(name.len() <= 32);
        assert!(
            name.chars()
                .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
        );
    }

    let (token_a, id_a) = pair_phone(qr_a.port, &qr_a.code, "Phone A").await;
    let cert = std::fs::read(dir.join("bridge-cert.der")).unwrap();
    let key = std::fs::read(dir.join("bridge-key.der")).unwrap();
    assert_eq!(id_a.len(), 16);
    assert!(
        id_a.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    let first = bridge.devices();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, id_a);
    assert_eq!(first[0].name, "Phone A");
    assert!(first[0].created_at > 0);
    assert_eq!(first[0].last_seen_at, first[0].created_at);

    // Adding a device mints a fresh code and keeps cert, port and fingerprint.
    let qr_b = bridge.add_device().unwrap();
    assert_ne!(qr_b.code, qr_a.code);
    assert_eq!(qr_b.fingerprint, qr_a.fingerprint);
    assert_eq!(qr_b.port, qr_a.port);
    assert_eq!(qr_b.host, qr_a.host);
    assert!(qr_b.url.contains(&format!("code={}", qr_b.code)));
    assert!(
        qr_b.url
            .contains(&format!("fp=sha256:{}", qr_a.fingerprint))
    );
    assert_eq!(bridge.qr().unwrap().code, qr_b.code);
    let (token_b, id_b) = pair_phone(qr_a.port, &qr_b.code, "Phone B").await;
    assert_ne!(id_a, id_b);
    assert_eq!(
        std::fs::read(dir.join("bridge-cert.der")).unwrap(),
        cert,
        "adding a device never rotates the certificate"
    );
    assert_eq!(
        std::fs::read(dir.join("bridge-key.der")).unwrap(),
        key,
        "adding a device never rotates the key"
    );

    let devices = bridge.devices();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().any(|d| d.id == id_a && d.name == "Phone A"));
    assert!(devices.iter().any(|d| d.id == id_b && d.name == "Phone B"));

    // Both tokens still work: pairing B did not revoke A, nor A B.
    assert_eq!(
        auth_line(qr_a.port, &format!("KIL2 {token_a}"))
            .await
            .as_deref(),
        Some(format!("OK {token_a}").as_str())
    );
    assert_eq!(
        auth_line(qr_a.port, &format!("KIL2 {token_b}"))
            .await
            .as_deref(),
        Some(format!("OK {token_b}").as_str())
    );
    assert_eq!(
        kil3_with(qr_a.port, "KIL3", &token_a, &qr_a.fingerprint)
            .await
            .as_deref(),
        Some("OK device")
    );
    assert_eq!(
        kil3_with(qr_a.port, "KIL3", &token_b, &qr_a.fingerprint)
            .await
            .as_deref(),
        Some("OK device")
    );
    assert_eq!(
        kil3_with(
            qr_a.port,
            &format!("KIL3 {id_a}"),
            &token_a,
            &qr_a.fingerprint
        )
        .await
        .as_deref(),
        Some(format!("OK device {id_a} Phone A").as_str())
    );
    assert_eq!(
        kil3_with(
            qr_a.port,
            &format!("KIL3 {id_b}"),
            &token_b,
            &qr_a.fingerprint
        )
        .await
        .as_deref(),
        Some(format!("OK device {id_b} Phone B").as_str())
    );

    // Renaming one device is local-only and shows up on its next KIL3 reply.
    bridge.rename_device(&id_a, "  Phone A Renamed  ").unwrap();
    assert_eq!(
        bridge
            .devices()
            .iter()
            .find(|device| device.id == id_a)
            .unwrap()
            .name,
        "Phone A Renamed"
    );
    assert!(bridge.rename_device("ffffffffffffffff", "Nobody").is_err());
    assert_eq!(
        kil3_with(
            qr_a.port,
            &format!("KIL3 {id_a}"),
            &token_a,
            &qr_a.fingerprint
        )
        .await
        .as_deref(),
        Some(format!("OK device {id_a} Phone A Renamed").as_str())
    );

    // Each code is spent once.
    assert_eq!(
        auth_line(qr_a.port, &format!("KIL4 {} again", qr_a.code))
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    assert_eq!(
        auth_line(qr_a.port, &format!("KIL4 {} again", qr_b.code))
            .await
            .as_deref(),
        Some("ERR rejected")
    );

    // The registry holds verifiers only: no token plaintext, no code left.
    let text = pairing_file(&dir);
    assert!(text.starts_with("v=2\n"));
    assert!(text.contains(&id_a) && text.contains(&id_b));
    assert!(text.contains(&verifier_hex(&token_a)));
    assert!(text.contains(&verifier_hex(&token_b)));
    assert!(!text.contains(&token_a));
    assert!(!text.contains(&token_b));
    assert!(!text.contains("code="));
    assert!(
        bridge.qr().is_none(),
        "no code is pending once both are spent"
    );
    assert!(bridge.paired());
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_v1_pairing_migrates_without_revoking_the_paired_phone() {
    let dir = std::env::temp_dir().join(format!("kil-v1-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();

    let first = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&first);
    let token = pair_kil1(qr.port, &qr.code).await;
    first.stop();

    // Rewrite the registry as the v=1 file an older Kil wrote: one code and one
    // verifier, no device names or ids.
    std::fs::write(
        dir.join("bridge-pairing.txt"),
        format!(
            "v=1\nfingerprint={}\ncode={}\nverifier={}\n",
            qr.fingerprint,
            qr.code,
            verifier_hex(&token)
        ),
    )
    .unwrap();

    let second = Bridge::start(&bridge_config(&dir, false)).unwrap();
    wait_for_ready(&second);
    assert!(second.paired(), "the v=1 verifier becomes a device");
    assert!(second.qr().is_none(), "the spent v=1 code is not reissued");
    let devices = second.devices();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].name, "iPhone");
    assert_eq!(devices[0].last_seen_at, 0);
    assert!(devices[0].created_at > 0, "created from the file's mtime");
    let text = pairing_file(&dir);
    assert!(text.starts_with("v=2\n"), "rewritten as v=2 at once");
    assert!(text.contains(&format!("device={} ", devices[0].id)));
    assert!(!text.contains(&token), "no token plaintext on disk");
    assert!(!text.contains("verifier="));

    // The old token still authenticates through bare KIL3, KIL3 <id> and KIL2.
    let new_code = second.add_device().unwrap();
    assert_eq!(
        new_code.fingerprint, qr.fingerprint,
        "cert/key/fingerprint untouched"
    );
    assert_eq!(
        kil3_with(new_code.port, "KIL3", &token, &new_code.fingerprint)
            .await
            .as_deref(),
        Some("OK device")
    );
    assert_eq!(
        kil3_with(
            new_code.port,
            &format!("KIL3 {}", devices[0].id),
            &token,
            &new_code.fingerprint
        )
        .await
        .as_deref(),
        Some(format!("OK device {} iPhone", devices[0].id).as_str())
    );
    assert_eq!(
        auth_line(new_code.port, &format!("KIL2 {token}"))
            .await
            .as_deref(),
        Some(format!("OK {token}").as_str())
    );
    assert!(
        second.devices()[0].last_seen_at > 0,
        "last seen is written on auth"
    );
    assert_eq!(
        auth_line(new_code.port, &format!("KIL1 {}", qr.code))
            .await
            .as_deref(),
        Some("ERR rejected"),
        "the old KIL1 code stays spent"
    );
    second.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_v1_file_without_a_verifier_migrates_to_a_pending_code() {
    let dir = std::env::temp_dir().join(format!("kil-v1-unpaired-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();

    let first = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&first);
    first.stop();

    std::fs::write(
        dir.join("bridge-pairing.txt"),
        format!(
            "v=1\nfingerprint={}\ncode={}\nverifier=\n",
            qr.fingerprint, qr.code
        ),
    )
    .unwrap();

    let second = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let migrated = wait_for_pairing_qr(&second);
    assert_eq!(migrated.fingerprint, qr.fingerprint);
    assert_eq!(
        migrated.code, qr.code,
        "the unspent v=1 code is still offered"
    );
    assert!(!second.paired());
    assert_eq!(second.devices().len(), 0);
    assert_eq!(
        pairing_file(&dir),
        format!("v=2\nfingerprint={}\ncode={}\n", qr.fingerprint, qr.code),
        "rewritten as v=2 at once"
    );

    let (token, id) = pair_phone(migrated.port, &migrated.code, "Migrated Phone").await;
    assert_eq!(token.len(), 64);
    assert_eq!(id.len(), 16);
    assert!(second.paired());
    assert_eq!(second.devices()[0].name, "Migrated Phone");
    let text = pairing_file(&dir);
    assert!(text.starts_with("v=2\n"));
    assert!(!text.contains("code="));
    assert!(!text.contains(&token));
    second.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn kil4_names_are_cleaned_capped_and_defaulted() {
    let dir = std::env::temp_dir().join(format!("kil-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&bridge);

    let long = "N".repeat(50);
    let (_, id_long) = pair_phone(qr.port, &qr.code, &long).await;
    assert_eq!(bridge.devices()[0].id, id_long);
    assert_eq!(
        bridge.devices()[0].name,
        "N".repeat(40),
        "capped at 40 bytes"
    );

    let qr2 = bridge.add_device().unwrap();
    let (_, id_control) = pair_phone(qr.port, &qr2.code, "Ph\tone\u{7}").await;
    assert_eq!(bridge.devices()[1].id, id_control);
    assert_eq!(bridge.devices()[1].name, "Phone", "control chars stripped");

    let qr3 = bridge.add_device().unwrap();
    let reply = auth_line(qr.port, &format!("KIL4 {}", qr3.code))
        .await
        .expect("KIL4 without a name pairs");
    let body = reply.strip_prefix("OK ").expect("KIL4 pairs");
    let (token, id_default) = body.split_once(' ').expect("token and device id");
    assert_eq!(token.len(), 64);
    assert_eq!(bridge.devices()[2].id, id_default);
    assert_eq!(bridge.devices()[2].name, "iPhone");

    let qr4 = bridge.add_device().unwrap();
    let (_, id_trimmed) = pair_phone(qr.port, &qr4.code, "  Tim Phone  ").await;
    assert_eq!(bridge.devices()[3].id, id_trimmed);
    assert_eq!(bridge.devices()[3].name, "Tim Phone");

    let qr5 = bridge.add_device().unwrap();
    assert_eq!(
        auth_line(qr.port, &format!("KIL4 {} {}", qr5.code, "N".repeat(70)))
            .await
            .as_deref(),
        Some("ERR rejected"),
        "a line past the auth bound is rejected, never truncated"
    );
    assert_eq!(bridge.devices().len(), 4);
    assert_eq!(
        bridge.qr().unwrap().code,
        qr5.code,
        "the refused code stays pending"
    );

    let text = pairing_file(&dir);
    assert!(text.contains("device="));
    assert!(text.contains(" Tim Phone\n"));
    assert!(text.contains(" iPhone\n"));
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn kil3_with_an_id_selects_one_device_and_mistakes_are_penalized() {
    let dir = std::env::temp_dir().join(format!("kil-kil3-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&bridge);
    let (token_a, id_a) = pair_phone(qr.port, &qr.code, "Phone A").await;
    let qr_b = bridge.add_device().unwrap();
    let (token_b, id_b) = pair_phone(qr.port, &qr_b.code, "Phone B").await;

    assert_eq!(
        kil3_with(qr.port, &format!("KIL3 {id_a}"), &token_a, &qr.fingerprint)
            .await
            .as_deref(),
        Some(format!("OK device {id_a} Phone A").as_str())
    );
    assert_eq!(
        kil3_with(qr.port, &format!("KIL3 {id_b}"), &token_b, &qr.fingerprint)
            .await
            .as_deref(),
        Some(format!("OK device {id_b} Phone B").as_str())
    );

    // A's token claiming to be B is rejected, with the failure penalty.
    let started = std::time::Instant::now();
    assert_eq!(
        kil3_with(qr.port, &format!("KIL3 {id_b}"), &token_a, &qr.fingerprint)
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "a wrong device id is penalized"
    );

    // An unknown id costs the same penalty and never succeeds.
    let started = std::time::Instant::now();
    assert_eq!(
        kil3_with(qr.port, "KIL3 0000000000000000", &token_a, &qr.fingerprint)
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "an unknown device id is penalized"
    );

    // A wrong RESP against the right id fails.
    let mut conn = tls_connect(qr.port).await.expect("connect");
    let chal = say(&mut conn, &format!("KIL3 {id_a}"))
        .await
        .expect("reply");
    assert!(chal.starts_with("CHAL "));
    assert_eq!(
        say(&mut conn, &format!("RESP {}", "00".repeat(32)))
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    drop(conn);

    // Bare KIL3 still authenticates both devices.
    assert_eq!(
        kil3_with(qr.port, "KIL3", &token_a, &qr.fingerprint)
            .await
            .as_deref(),
        Some("OK device")
    );
    assert_eq!(
        kil3_with(qr.port, "KIL3", &token_b, &qr.fingerprint)
            .await
            .as_deref(),
        Some("OK device")
    );
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn revoking_a_device_cuts_its_open_relay_and_leaves_the_others() {
    let dir = std::env::temp_dir().join(format!("kil-revoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let client = Client::connect(&dir).unwrap();
    let _pane = client
        .spawn("kil-bridge-1", long_running(), |_| {})
        .unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&bridge);
    let (token_a, id_a) = pair_phone(qr.port, &qr.code, "Phone A").await;
    let qr_b = bridge.add_device().unwrap();
    let (token_b, id_b) = pair_phone(qr.port, &qr_b.code, "Phone B").await;

    let mut phone_a = phone_attach(qr.port, &token_a, &qr.fingerprint, &id_a, "kil-bridge-1")
        .await
        .expect("phone A attaches");
    let phone_b = phone_attach(qr.port, &token_b, &qr.fingerprint, &id_b, "kil-bridge-1")
        .await
        .expect("phone B attaches");
    until(&["kil-bridge-1"], || client.watchers());

    assert!(bridge.revoke_device(&id_a).unwrap());
    assert!(!bridge.revoke_device(&id_a).unwrap(), "already revoked");
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let read = tokio::time::timeout_at(deadline, phone_a.stream.read(&mut buf))
            .await
            .expect("the revoked phone's relay is cut promptly");
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    drop(phone_a);
    drop(phone_b);
    // Both are gone now; A's was cut by the revoke, not left attached.
    until(&[], || client.watchers());

    // Phone A's token fails KIL2 and KIL3 afterwards; phone B's still works.
    assert_eq!(
        auth_line(qr.port, &format!("KIL2 {token_a}"))
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    assert_eq!(
        kil3_with(qr.port, "KIL3", &token_a, &qr.fingerprint)
            .await
            .as_deref(),
        Some("ERR rejected")
    );
    assert_eq!(
        auth_line(qr.port, &format!("KIL2 {token_b}"))
            .await
            .as_deref(),
        Some(format!("OK {token_b}").as_str())
    );
    assert_eq!(
        kil3_with(qr.port, &format!("KIL3 {id_b}"), &token_b, &qr.fingerprint)
            .await
            .as_deref(),
        Some(format!("OK device {id_b} Phone B").as_str())
    );

    let devices = bridge.devices();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, id_b);
    let text = pairing_file(&dir);
    assert!(text.contains(&id_b));
    assert!(!text.contains(&id_a));
    assert!(!text.contains(&token_a) && !text.contains(&token_b));
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_device_reads_online_while_its_connection_is_open() {
    let dir = std::env::temp_dir().join(format!("kil-online-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let client = Client::connect(&dir).unwrap();
    let _pane = client
        .spawn("kil-bridge-1", long_running(), |_| {})
        .unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&bridge);
    let (token, id) = pair_phone(qr.port, &qr.code, "Phone A").await;
    let phone = phone_attach(qr.port, &token, &qr.fingerprint, &id, "kil-bridge-1")
        .await
        .expect("phone attaches");
    assert!(
        bridge.devices()[0].online,
        "an open connection reads online"
    );
    drop(phone);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while bridge.devices()[0].online {
        assert!(
            std::time::Instant::now() < deadline,
            "closing the connection clears online"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn last_seen_persists_across_restarts() {
    let dir = std::env::temp_dir().join(format!("kil-last-seen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();

    let first = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = wait_for_pairing_qr(&first);
    let token = pair_kil1(qr.port, &qr.code).await;
    let id = first.devices()[0].id.clone();
    let fingerprint = qr.fingerprint.clone();
    first.stop();

    // A device that has never connected since it was registered.
    std::fs::write(
        dir.join("bridge-pairing.txt"),
        format!(
            "v=2\nfingerprint={fingerprint}\ndevice={id} 1000 0 {} iPhone\n",
            verifier_hex(&token)
        ),
    )
    .unwrap();

    let second = Bridge::start(&bridge_config(&dir, false)).unwrap();
    wait_for_ready(&second);
    assert_eq!(second.devices()[0].last_seen_at, 0);
    let qr2 = second.add_device().unwrap();
    assert_eq!(
        auth_line(qr2.port, &format!("KIL2 {token}"))
            .await
            .as_deref(),
        Some(format!("OK {token}").as_str())
    );
    let seen = second.devices()[0].last_seen_at;
    assert!(seen > 0, "last seen is recorded on auth");
    let text = pairing_file(&dir);
    assert!(
        text.contains(&format!(
            "device={id} 1000 {seen} {} iPhone",
            verifier_hex(&token)
        )),
        "last seen reached disk"
    );
    // A second connection within a minute does not rewrite it.
    assert_eq!(
        auth_line(qr2.port, &format!("KIL2 {token}"))
            .await
            .as_deref(),
        Some(format!("OK {token}").as_str())
    );
    assert_eq!(second.devices()[0].last_seen_at, seen);
    assert_eq!(pairing_file(&dir), text);
    second.stop();

    let third = Bridge::start(&bridge_config(&dir, false)).unwrap();
    wait_for_ready(&third);
    assert_eq!(third.devices()[0].last_seen_at, seen);
    third.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_tls_cap_includes_connections_waiting_for_authentication() {
    let dir = std::env::temp_dir().join(format!("kil-concurrency-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    server::serve_in_thread(&dir).unwrap();
    let bridge = Bridge::start(&bridge_config(&dir, false)).unwrap();
    let qr = {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(qr) = bridge.qr() {
                break qr;
            }
            assert!(std::time::Instant::now() < deadline, "the QR becomes ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    // None of these completes TLS: all sixteen slots are therefore held in
    // accept/auth waits, not merely by fully established relay sessions.
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(TcpStream::connect(("127.0.0.1", qr.port)).await.unwrap());
    }
    let mut extra = TcpStream::connect(("127.0.0.1", qr.port)).await.unwrap();
    let mut byte = [0u8; 1];
    let rejected = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut byte))
        .await
        .expect("the seventeenth socket is rejected promptly");
    assert!(
        matches!(rejected, Ok(0) | Err(_)),
        "the connection over the cap is closed"
    );

    drop(held);
    bridge.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
