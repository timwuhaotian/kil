//! The network bridge for Kil Mobile: `kil --remote` (or the standalone
//! `kil-remote` binary).
//!
//! Kil's session server deliberately listens only on a Unix socket trusted by
//! peer UID. This bridge wraps that socket in a TLS tunnel so an iPhone can
//! drive the same panes:
//!
//! 1. The Mac prints a QR code carrying the address, a one-time pairing code
//!    and the SHA-256 fingerprint of a persistent self-signed certificate
//!    (stored owner-only under the session dir; only a pairing reset rotates it).
//! 2. Kil Mobile scans it, proves the code over TLS, and receives a device
//!    token. The Mac keeps only a verifier — SHA-256 of the token bytes — per
//!    paired device, so later connections prove the token by
//!    challenge-response (`KIL3`) without the token ever being stored on the
//!    Mac or re-sent after first pairing. Several phones can be paired at once;
//!    adding one never revokes the others.
//! 3. The bridge then does nothing but pump bytes between the TLS stream and
//!    the session server's Unix socket. It never parses terminal output, so
//!    the server's wire protocol and its `peer_uid` trust check are untouched.
//!
//! Two network modes share this design:
//!
//! - **LAN** (default): the Mac listens on a TCP port and the QR carries the
//!   Mac's LAN address.
//! - **Public** (`--public`): the bridge runs the user's own Cloudflare
//!   Tunnel (`cloudflared`, remotely-managed on their account and domain,
//!   outbound-only, so no router setup) to a loopback WebSocket shim, and
//!   the pinned TLS byte stream rides inside WebSocket binary frames. The
//!   QR carries the tunnel's stable hostname and works from anywhere — and
//!   also carries the LAN address, which the phone tries first at home —
//!   and the tunnel closes when the bridge stops. Cloudflare relays
//!   ciphertext only: the TLS session still ends at this bridge, pinned by
//!   the QR fingerprint.
//!
//! The [`Bridge`] type runs the same machinery inside the Kil app, so the
//! Settings window can show the QR without a separate command line.

use std::{
    collections::HashMap,
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use qrcode::render::unicode;
use ring::{
    digest::{SHA1_FOR_LEGACY_USE_ONLY, SHA256, digest},
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, split},
    net::{TcpListener, TcpStream, UnixStream},
    process::{Child, Command},
    sync::{Semaphore, mpsc, watch},
};
use tokio_rustls::TlsAcceptor;

/// The user-facing default port for the bridge. A remembered phone dials the
/// port from its QR, so the Mac must keep listening on the same one across
/// restarts; `0` (a fresh free port) remains available to library callers/tests.
pub const DEFAULT_PORT: u16 = 48231;

/// How a caller wants the bridge to behave.
#[derive(Clone)]
pub struct Config {
    /// The session server's directory (`kil --server <dir>` keeps its socket here).
    pub dir: PathBuf,
    /// Port to listen on; `0` picks a free port and prints it in the QR.
    pub port: u16,
    /// Address to put in the QR, overriding the detected LAN IP.
    pub host: Option<String>,
    /// A binary that can run `--server <dir>` if no session server is running.
    pub launcher: Option<PathBuf>,
    /// Expose the bridge through the user's own Cloudflare Tunnel so the QR
    /// works from anywhere (requires `cloudflared`; no router setup).
    pub public: bool,
    /// The public hostname of the user's own Cloudflare Tunnel (e.g.
    /// `kil.example.com`); it goes in the QR. Required when `public`.
    pub tunnel_hostname: Option<String>,
    /// The token of the user's own remotely-managed Cloudflare Tunnel,
    /// handed to `cloudflared` via its environment. Required when `public`.
    pub tunnel_token: Option<String>,
    /// Discard the persisted certificate, pairing codes and every device-token
    /// verifier on start and generate all fresh, revoking every paired device.
    pub reset_pairing: bool,
}

/// What the phone needs to pair, ready for a QR code or a settings panel.
#[derive(Clone, Debug)]
pub struct QrPayload {
    pub host: String,
    pub port: u16,
    pub code: String,
    pub fingerprint: String,
    pub url: String,
}

/// A paired phone as the Settings panel lists it: never the verifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    /// Unix seconds.
    pub created_at: u64,
    /// Unix seconds, refreshed on disk at most once a minute per device.
    pub last_seen_at: u64,
    /// Whether this device holds an authenticated connection right now.
    pub online: bool,
}

/// Bounds on unauthenticated work: a successful bridge connection can type as
/// the Mac user, so connection count, auth serialization and read timeouts are
/// security-critical, not niceties.
const MAX_CONNECTIONS: usize = 16;
const MAX_SHIM_CONNECTIONS: usize = 16;
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTH_LINE: usize = 128;
const RELAY_BUFFER_SIZE: usize = 64 * 1024;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
const FAILURE_BUDGET: u32 = 5;
const MAX_FAILURE_IPS: usize = 4096;

const CERT_FILE: &str = "bridge-cert.der";
const KEY_FILE: &str = "bridge-key.der";
const PAIRING_FILE: &str = "bridge-pairing.txt";

/// Caps of the registry: paired devices, and pairing codes waiting to be spent.
const MAX_DEVICES: usize = 8;
const MAX_PENDING_CODES: usize = 4;
const MAX_NAME_BYTES: usize = 40;
const LAST_SEEN_WRITE_SECS: u64 = 60;
const DEFAULT_DEVICE_NAME: &str = "iPhone";

/// One paired phone. The id is 16 lowercase hex chars, public and stable, so a
/// phone can name the device it proves itself to be; only `verifier` is secret.
#[derive(Clone)]
struct Device {
    id: String,
    name: String,
    verifier: [u8; 32],
    created_at: u64,
    last_seen_at: u64,
}

/// The pairing state persisted under `Config.dir`: the certificate the phone
/// pins, its key, the unspent pairing codes, and per paired device the
/// token's verifier only, never the token itself. All files are owner-only.
struct PairingState {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    fingerprint: String,
    fingerprint_bytes: [u8; 32],
    codes: Vec<String>,
    devices: Vec<Device>,
}

fn acceptor_for(cert_der: &[u8], key_der: &[u8]) -> Result<TlsAcceptor> {
    // If a provider is already installed (GPUI's HTTP client installs one), keep it.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let key = PrivateKeyDer::Pkcs8(key_der.to_vec().into());
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert_der.to_vec())], key)
        .context("build the TLS server config")?;
    Ok(TlsAcceptor::from(Arc::new(tls)))
}

/// Loads the persisted pairing state, or generates and persists a fresh one
/// on first use or an explicit reset. Existing but invalid state is an error:
/// only `reset` may revoke paired devices or rotate the pinned identity.
fn load_or_create_state(dir: &Path, reset: bool) -> Result<(PairingState, TlsAcceptor)> {
    if !reset && let Some(loaded) = load_state(dir)? {
        let acceptor = acceptor_for(&loaded.cert_der, &loaded.key_der)
            .context("persisted bridge identity is unusable; explicitly reset pairing")?;
        return Ok((loaded, acceptor));
    }
    let certified = rcgen::generate_simple_self_signed(vec!["kil".into()])
        .context("generate a self-signed certificate")?;
    let fp = fingerprint(certified.cert.der());
    let fingerprint_bytes = *digest(&SHA256, certified.cert.der().as_ref())
        .as_ref()
        .first_chunk::<32>()
        .context("SHA-256 digest is 32 bytes")?;
    let state = PairingState {
        cert_der: certified.cert.der().as_ref().to_vec(),
        key_der: certified.key_pair.serialize_der(),
        fingerprint: fp,
        fingerprint_bytes,
        codes: vec![random_hex32()?],
        devices: Vec::new(),
    };
    save_state(dir, &state).context("persist the bridge pairing state")?;
    let acceptor = acceptor_for(&state.cert_der, &state.key_der)?;
    Ok((state, acceptor))
}

/// The persisted state, strictly parsed. No files is first use; a partial,
/// unreadable or malformed state needs an explicit reset, never silent repair.
fn load_state(dir: &Path) -> Result<Option<PairingState>> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    let pairing_path = dir.join(PAIRING_FILE);
    if !cert_path.exists() && !key_path.exists() && !pairing_path.exists() {
        return Ok(None);
    }
    let cert_der = std::fs::read(&cert_path).context("read the persisted bridge certificate")?;
    let key_der = std::fs::read(&key_path).context("read the persisted bridge private key")?;
    let text =
        std::fs::read_to_string(&pairing_path).context("read the persisted pairing state")?;
    let mtime = std::fs::metadata(&pairing_path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs());
    let (state, migrated) = parse_state(cert_der, key_der, &text, mtime)
        .context("persisted pairing state is invalid; explicitly reset pairing")?;
    if migrated {
        write_private(
            &pairing_path,
            registry_text(&state.fingerprint, &state.codes, &state.devices).as_bytes(),
        )
        .context("migrate the persisted pairing state to v=2")?;
    }
    // Files we wrote are 0600; tighten any that were loosened since.
    for path in [&cert_path, &key_path, &pairing_path] {
        set_owner_only(path).context("secure the persisted bridge files")?;
    }
    Ok(Some(state))
}

/// The persisted state, strictly parsed. A v=1 file (one code, one verifier)
/// migrates to the registry without rotating anything: its paired phone keeps
/// working, and the second item says the caller must rewrite the file.
fn parse_state(
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    text: &str,
    pairing_mtime: u64,
) -> Option<(PairingState, bool)> {
    let mut fingerprint: Option<String> = None;
    let mut version: Option<u8> = None;
    let mut fields: Vec<(&str, &str)> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        if key == "v" {
            if version.is_some() {
                return None;
            }
            let parsed = value.parse::<u8>().ok()?;
            if parsed != 1 && parsed != 2 {
                return None;
            }
            version = Some(parsed);
        } else {
            fields.push((key, value));
        }
    }
    let version = version?;
    let mut codes: Vec<String> = Vec::new();
    let mut devices: Vec<Device> = Vec::new();
    let mut legacy_verifier: Option<Option<[u8; 32]>> = None;
    for (key, value) in fields {
        match key {
            "fingerprint" => {
                if fingerprint.is_some() {
                    return None;
                }
                fingerprint = Some(value.to_owned());
            }
            "code" if version == 1 => {
                // A v=1 file has exactly one code; the verifier line is
                // required, in any order relative to the code.
                if !codes.is_empty() {
                    return None;
                }
                codes.push(value.to_owned());
            }
            "code" if version == 2 => {
                if codes.len() >= MAX_PENDING_CODES || decode_hex32(value).is_none() {
                    return None;
                }
                codes.push(value.to_owned());
            }
            "verifier" if version == 1 => {
                if legacy_verifier.is_some() {
                    return None;
                }
                legacy_verifier = Some(if value.is_empty() {
                    None
                } else {
                    Some(decode_hex32(value)?)
                });
            }
            "device" if version == 2 => {
                let device = parse_device_line(value)?;
                if devices.len() >= MAX_DEVICES || devices.iter().any(|d| d.id == device.id) {
                    return None;
                }
                devices.push(device);
            }
            _ => return None,
        }
    }
    let fingerprint = fingerprint?;
    let digest_bytes = digest(&SHA256, &cert_der);
    let fingerprint_bytes = *digest_bytes.as_ref().first_chunk::<32>()?;
    if fingerprint != to_hex(&fingerprint_bytes) || cert_der.is_empty() || key_der.is_empty() {
        return None;
    }
    let (codes, devices, migrated) = match version {
        1 => {
            let (codes, devices) = migrate_v1(codes, legacy_verifier?, pairing_mtime)?;
            (codes, devices, true)
        }
        2 => {
            if legacy_verifier.is_some() || devices.len() > MAX_DEVICES {
                return None;
            }
            (codes, devices, false)
        }
        _ => return None,
    };
    Some((
        PairingState {
            cert_der,
            key_der,
            fingerprint,
            fingerprint_bytes,
            codes,
            devices,
        },
        migrated,
    ))
}

/// Turns a v=1 legacy state into the registry: the verifier becomes a device
/// named "iPhone" and its code goes with it (a spent code stays spent); an
/// unspent code is simply the pending code.
fn migrate_v1(
    codes: Vec<String>,
    verifier: Option<[u8; 32]>,
    pairing_mtime: u64,
) -> Option<(Vec<String>, Vec<Device>)> {
    if codes.len() != 1 || decode_hex32(&codes[0]).is_none() {
        return None;
    }
    match verifier {
        Some(verifier) => Some((
            Vec::new(),
            vec![Device {
                id: random_hex16().ok()?,
                name: DEFAULT_DEVICE_NAME.to_owned(),
                verifier,
                created_at: pairing_mtime,
                last_seen_at: 0,
            }],
        )),
        None => Some((codes, Vec::new())),
    }
}

/// `device=<id16> <created> <last_seen> <verifier64> <name>`; the name is the
/// rest of the line, no control characters, at most [`MAX_NAME_BYTES`] bytes.
fn parse_device_line(value: &str) -> Option<Device> {
    let mut fields = value.splitn(5, ' ');
    let id = fields.next()?;
    let created_at = fields.next()?.parse::<u64>().ok()?;
    let last_seen_at = fields.next()?.parse::<u64>().ok()?;
    let verifier = decode_hex32(fields.next()?)?;
    let name = fields.next()?;
    if id.len() != 16
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(Device {
        id: id.to_owned(),
        name: name.to_owned(),
        verifier,
        created_at,
        last_seen_at,
    })
}

fn set_owner_only(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Writes `bytes` owner-only via a temp file renamed over `path`.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        set_owner_only(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    set_owner_only(path)?;
    Ok(())
}

/// The v=2 pairing file: one line per unspent code, one per paired device.
fn registry_text(fingerprint: &str, codes: &[String], devices: &[Device]) -> String {
    let mut text = format!("v=2\nfingerprint={fingerprint}\n");
    for code in codes {
        text.push_str("code=");
        text.push_str(code);
        text.push('\n');
    }
    for device in devices {
        let _ = writeln!(
            text,
            "device={} {} {} {} {}",
            device.id,
            device.created_at,
            device.last_seen_at,
            to_hex(&device.verifier),
            device.name
        );
    }
    text
}

fn save_state(dir: &Path, state: &PairingState) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    write_private(&dir.join(CERT_FILE), &state.cert_der)?;
    write_private(&dir.join(KEY_FILE), &state.key_der)?;
    write_private(
        &dir.join(PAIRING_FILE),
        registry_text(&state.fingerprint, &state.codes, &state.devices).as_bytes(),
    )
}

/// The unspent pairing codes, the paired devices with their token verifiers,
/// and the failure ledger throttling brute force. A code never expires on a
/// clock: it is good until spent or the pairing is reset, and it persists
/// across restarts so an unscanned QR still works. The registry is serialized
/// from here, so memory and disk cannot diverge.
struct Auth {
    dir: PathBuf,
    fingerprint: String,
    fingerprint_bytes: [u8; 32],
    codes: Vec<String>,
    devices: Vec<Device>,
    /// Per paired device, the live connections' cut signal: `true` closes them.
    revoked: HashMap<String, watch::Sender<bool>>,
    /// Authenticated connections open right now, per device id. In memory only:
    /// a restart has no live connections.
    active: HashMap<String, usize>,
    failures: HashMap<IpAddr, (u32, std::time::Instant)>,
    global_failures: (u32, std::time::Instant),
}

impl Auth {
    fn from_state(dir: &Path, state: &PairingState) -> Self {
        let revoked = state
            .devices
            .iter()
            .map(|device| (device.id.clone(), watch::channel(false).0))
            .collect();
        Self {
            dir: dir.to_owned(),
            fingerprint: state.fingerprint.clone(),
            fingerprint_bytes: state.fingerprint_bytes,
            codes: state.codes.clone(),
            devices: state.devices.clone(),
            revoked,
            active: HashMap::new(),
            failures: HashMap::new(),
            global_failures: (0, std::time::Instant::now()),
        }
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        write_private(
            &self.dir.join(PAIRING_FILE),
            registry_text(&self.fingerprint, &self.codes, &self.devices).as_bytes(),
        )
    }

    fn info(&self) -> Vec<DeviceInfo> {
        self.devices
            .iter()
            .map(|device| DeviceInfo {
                id: device.id.clone(),
                name: device.name.clone(),
                created_at: device.created_at,
                last_seen_at: device.last_seen_at,
                online: self.active.get(&device.id).copied().unwrap_or(0) > 0,
            })
            .collect()
    }

    /// An authenticated connection for `id` is open now.
    fn note_connected(&mut self, id: &str) {
        *self.active.entry(id.to_owned()).or_insert(0) += 1;
    }

    /// One of `id`'s authenticated connections ended.
    fn note_disconnected(&mut self, id: &str) {
        let Some(count) = self.active.get_mut(id) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.active.remove(id);
        }
    }

    /// A receiver that fires when `id` is revoked while this connection lives.
    /// A device revoked before the subscription yields an already-fired
    /// receiver, so a revoke racing authentication still cuts the connection.
    fn revoke_signal(&self, id: &str) -> watch::Receiver<bool> {
        match self.revoked.get(id) {
            Some(sender) => sender.subscribe(),
            None => watch::channel(true).1,
        }
    }

    /// Notes that `id` authenticated now. The in-memory time is always
    /// current; `last_seen_at` is written to disk only once per
    /// [`LAST_SEEN_WRITE_SECS`] per device.
    fn note_seen(&mut self, id: &str) {
        let now = unix_now();
        let Some(device) = self.devices.iter_mut().find(|device| device.id == id) else {
            return;
        };
        let gap = now.saturating_sub(device.last_seen_at);
        device.last_seen_at = now;
        if gap >= LAST_SEEN_WRITE_SECS
            && let Err(err) = self.save()
        {
            log::warn!("bridge: could not persist the device's last-seen time: {err:#}");
        }
    }

    /// Records a failed attempt from `ip` at `now` and returns how long the
    /// caller must wait (holding the auth gate) before answering. The global
    /// ledger matters because tunnel peers all arrive as 127.0.0.1; flooding
    /// the per-IP map never resets it — a full map keeps only live-window
    /// entries and simply stops learning new IPs. Call with the mutex held.
    fn failure_delay(&mut self, ip: IpAddr, now: std::time::Instant) -> Duration {
        let (global, since) = &mut self.global_failures;
        if now.duration_since(*since) > FAILURE_WINDOW {
            *global = 0;
            *since = now;
        }
        *global += 1;
        let global = *global;
        if self.failures.len() >= MAX_FAILURE_IPS && !self.failures.contains_key(&ip) {
            self.failures
                .retain(|_, (_, at)| now.duration_since(*at) <= FAILURE_WINDOW);
        }
        let per_ip = if self.failures.len() < MAX_FAILURE_IPS || self.failures.contains_key(&ip) {
            let (count, since) = self.failures.entry(ip).or_insert((0, now));
            if now.duration_since(*since) > FAILURE_WINDOW {
                *count = 0;
                *since = now;
            }
            *count += 1;
            *count
        } else {
            0
        };
        if global > FAILURE_BUDGET || per_ip > FAILURE_BUDGET {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(2)
        }
    }

    fn note_success(&mut self, ip: IpAddr) {
        self.failures.remove(&ip);
        self.global_failures = (0, std::time::Instant::now());
    }

    /// Mints a fresh one-time pairing code and persists it. Nothing else
    /// changes: same certificate, port and paired devices.
    fn mint_code(&mut self) -> Result<String> {
        if self.devices.len() >= MAX_DEVICES {
            bail!("at most {MAX_DEVICES} devices may be paired at once");
        }
        if self.codes.len() >= MAX_PENDING_CODES {
            bail!("at most {MAX_PENDING_CODES} pairing codes may wait at once");
        }
        let code = random_hex32()?;
        self.codes.push(code.clone());
        if let Err(err) = self.save() {
            self.codes.pop();
            return Err(err);
        }
        Ok(code)
    }

    fn rename(&mut self, id: &str, name: &str) -> Result<()> {
        let Some(index) = self.devices.iter().position(|device| device.id == id) else {
            bail!("no paired device {id}");
        };
        let name = clean_name(name);
        let previous = std::mem::replace(&mut self.devices[index].name, name);
        if let Err(err) = self.save() {
            self.devices[index].name = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Removes `id`: its token stops authenticating and its live connections
    /// are cut. `false` when no such device; nothing else is touched.
    fn revoke(&mut self, id: &str) -> Result<bool> {
        let Some(index) = self.devices.iter().position(|device| device.id == id) else {
            return Ok(false);
        };
        let device = self.devices.remove(index);
        if let Err(err) = self.save() {
            self.devices.insert(index, device);
            return Err(err);
        }
        if let Some(cut) = self.revoked.remove(id) {
            let _ = cut.send(true);
        }
        Ok(true)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A device name as the Mac keeps it: trimmed, without control characters, at
/// most [`MAX_NAME_BYTES`] bytes on a char boundary, never empty.
fn clean_name(raw: &str) -> String {
    let trimmed: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if trimmed.is_empty() {
        return DEFAULT_DEVICE_NAME.to_owned();
    }
    let mut end = trimmed.len().min(MAX_NAME_BYTES);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim().to_owned()
}

/// The user's tunnel for a public bridge — its hostname and token, trimmed —
/// or `None` for a LAN-only bridge. Public mode rides that tunnel, so both
/// halves are required; a blank string is no tunnel at all.
fn public_tunnel(config: &Config) -> Result<Option<(String, String)>> {
    if !config.public {
        return Ok(None);
    }
    let hostname = config
        .tunnel_hostname
        .as_deref()
        .map(str::trim)
        .filter(|hostname| !hostname.is_empty());
    let token = config
        .tunnel_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let (Some(hostname), Some(token)) = (hostname, token) else {
        bail!(
            "Public internet needs your Cloudflare Tunnel: set tunnel_hostname and tunnel_token in config.toml"
        );
    };
    Ok(Some((hostname.to_owned(), token.to_owned())))
}

/// What every QR payload shares: the address the bridge listens on and the
/// pinned identity. Kept once the bridge is ready, so a fresh pairing code can
/// be turned into a QR payload at any time.
#[derive(Clone)]
struct QrBase {
    host: String,
    port: u16,
    lan_host: String,
    tls_port: u16,
    public: bool,
    fingerprint: String,
    /// The Mac's sanitized name, carried by the QR as `&name=`.
    name: Option<String>,
}

/// An embeddable bridge: the same TLS tunnel as `kil --remote`, running on a
/// background thread so the Kil app can show the QR in its Settings window.
pub struct Bridge {
    auth: Arc<Mutex<Auth>>,
    shutdown: watch::Sender<bool>,
    qr_base: Arc<Mutex<Option<QrBase>>>,
    error: Arc<Mutex<Option<String>>>,
    /// Whether the session server understands a phone's declaration, probed
    /// once when the bridge starts: a server that answers it also answers the
    /// app's presence queries, so this is whether a phone is marked at all.
    tags_remote: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Bridge {
    /// Starts the bridge on a background thread. The QR payload becomes
    /// available through [`Bridge::qr`] once the listener and (in `--public`
    /// mode) the tunnel are ready.
    ///
    /// # Errors
    /// If public mode lacks the user's Cloudflare Tunnel, the TLS identity
    /// cannot be generated, or the port cannot be bound.
    pub fn start(config: &Config) -> Result<Arc<Self>> {
        let tunnel_config = public_tunnel(config)?;

        // If a provider is already installed (GPUI's HTTP client installs one), keep it.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let (state, acceptor) = load_or_create_state(&config.dir, config.reset_pairing)?;
        let fingerprint = state.fingerprint.clone();
        let listener = StdTcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port)))
            .with_context(|| format!("bind port {}", config.port))?;
        listener.set_nonblocking(true)?;

        let auth = Arc::new(Mutex::new(Auth::from_state(&config.dir, &state)));
        let qr_base = Arc::new(Mutex::new(None));
        let error = Arc::new(Mutex::new(None));
        let tags_remote = Arc::new(AtomicBool::new(false));
        let socket_path = kil_term::server::socket_path(&config.dir);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut cancel = shutdown_rx.clone();

        let config = config.clone();
        let thread_auth = Arc::clone(&auth);
        let base_slot = Arc::clone(&qr_base);
        let error_slot = Arc::clone(&error);
        let thread_tags = Arc::clone(&tags_remote);
        let thread = std::thread::Builder::new()
            .name("kil-remote".into())
            .spawn(move || {
                let runtime = match bridge_runtime() {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        *error_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(format!("{err:#}"));
                        return;
                    }
                };
                let result = runtime.block_on(async {
                    let listener =
                        TcpListener::from_std(listener).context("register the TCP listener")?;
                    let tls_port = listener.local_addr()?.port();
                    // Setup can take a while (a server to start, a tunnel that takes up to
                    // 30 s to register), and `stop` waits for this thread: it gives way to
                    // the shutdown signal, dropping what it started (`cloudflared` is
                    // killed on drop).
                    let setup = prepare(
                        &socket_path,
                        &config,
                        tunnel_config.as_ref().map(|(_, token)| token.as_str()),
                        tls_port,
                        &thread_tags,
                        Arc::clone(&error_slot),
                    );
                    let Some((tags, mut tunnel)) = until_stopped(&mut cancel, setup).await? else {
                        log::info!("stopping (shutdown during setup)");
                        return Ok(());
                    };
                    let base = qr_base_for(
                        tunnel_config.as_ref(),
                        config.host.as_deref(),
                        tls_port,
                        &fingerprint,
                    )?;
                    *base_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(base);

                    let result = serve(
                        listener,
                        acceptor,
                        Relay {
                            socket_path,
                            tags_remote: tags,
                        },
                        thread_auth,
                        shutdown_rx,
                    )
                    .await;
                    if let Some(tunnel) = tunnel.as_mut() {
                        tunnel.stop().await;
                    }
                    result
                });
                if let Err(err) = result {
                    *error_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(format!("{err:#}"));
                }
            })?;

        Ok(Arc::new(Self {
            auth,
            shutdown: shutdown_tx,
            qr_base,
            error,
            tags_remote,
            thread: Mutex::new(Some(thread)),
        }))
    }

    /// Stops the bridge: signals the server loop, joins the background thread,
    /// and closes the tunnel if one was created.
    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Whether the bridge finished setting up (listener bound, tunnel ready).
    pub fn is_ready(&self) -> bool {
        self.qr_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// The QR payload for the first unspent pairing code: `None` while the
    /// bridge is still setting up or when no code is pending — call
    /// [`Bridge::add_device`] to mint one.
    pub fn qr(&self) -> Option<QrPayload> {
        let base = self
            .qr_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let guard = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.codes.first().map(|code| build_qr(&base, code))
    }

    /// Mints a fresh one-time pairing code and returns the QR payload for it.
    /// The certificate, port, fingerprint and every paired device stay as
    /// they are: the new phone is added, nobody is revoked.
    ///
    /// # Errors
    /// If the bridge is not ready, too many codes are already pending, or the
    /// registry cannot be persisted.
    pub fn add_device(&self) -> Result<QrPayload> {
        let base = self
            .qr_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .context("the bridge is not ready yet")?;
        let code = {
            let mut guard = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
            guard.mint_code()?
        };
        Ok(build_qr(&base, &code))
    }

    /// The paired devices, never their verifiers.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .info()
    }

    /// Revokes one device: its token stops working, and its open relay
    /// connections are cut. `false` when no device has that id.
    ///
    /// # Errors
    /// If the registry cannot be persisted.
    pub fn revoke_device(&self, id: &str) -> Result<bool> {
        let mut guard = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.revoke(id)
    }

    /// Renames one device.
    ///
    /// # Errors
    /// If no device has that id or the registry cannot be persisted.
    pub fn rename_device(&self, id: &str, name: &str) -> Result<()> {
        let mut guard = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.rename(id, name)
    }

    /// Whether at least one device is paired — true immediately after a
    /// restart too, since the devices are persisted.
    pub fn paired(&self) -> bool {
        !self
            .auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devices
            .is_empty()
    }

    /// Whether the session server reports a phone's presence at all. The
    /// `Remote` declaration it understands and the `Watchers` query the app
    /// polls arrived in the same Kil, so one probe answers both: `false` is a
    /// server from an older Kil, which marks no pane until it is replaced.
    pub fn reports_presence(&self) -> bool {
        self.tags_remote.load(Ordering::Acquire)
    }

    /// A fatal setup or runtime error, if any, for the UI to show.
    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// What every relayed connection needs about Kil's session server: its
/// socket, and whether it understands a phone's declaration (probed once when
/// the bridge starts, since a server that answers it also answers the app's
/// presence queries).
#[derive(Clone)]
struct Relay {
    socket_path: PathBuf,
    tags_remote: bool,
}

/// Runs the bridge as a command line: prints the QR, waits for Ctrl-C, stops.
///
/// # Errors
/// If the bridge cannot start or the QR payload never becomes ready.
pub fn run(config: &Config) -> Result<()> {
    let bridge = Bridge::start(config)?;
    // Public mode waits on cloudflared registering the tunnel (30s budget
    // there; normally a matter of seconds).
    let timeout = Duration::from_secs(if config.public { 45 } else { 15 });
    let qr = wait_for_qr(&bridge, timeout)?;
    print_qr(
        &qr.url,
        &qr.code,
        &qr.fingerprint,
        &config.dir,
        config.public,
    );

    let runtime = tokio::runtime::Runtime::new().context("start the tokio runtime")?;
    runtime.block_on(tokio::signal::ctrl_c())?;
    bridge.stop();
    Ok(())
}

fn wait_for_qr(bridge: &Bridge, timeout: Duration) -> Result<QrPayload> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(qr) = bridge.qr() {
            return Ok(qr);
        }
        if let Some(err) = bridge.error() {
            bail!("{err}");
        }
        if bridge.is_ready() {
            return bridge.add_device();
        }
        if std::time::Instant::now() >= deadline {
            bail!("the bridge did not become ready in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The address and identity a QR carries: the tunnel hostname on port 443 when
/// public, the LAN address and port otherwise, plus this Mac's sanitized name.
fn qr_base_for(
    tunnel_config: Option<&(String, String)>,
    host_override: Option<&str>,
    tls_port: u16,
    fingerprint: &str,
) -> Result<QrBase> {
    let lan_host = match host_override {
        Some(host) => host.to_owned(),
        None => lan_ip()?.to_string(),
    };
    let name = mac_name();
    Ok(match tunnel_config {
        Some((hostname, _)) => QrBase {
            host: hostname.clone(),
            port: 443,
            lan_host,
            tls_port,
            public: true,
            fingerprint: fingerprint.to_owned(),
            name,
        },
        None => QrBase {
            host: lan_host.clone(),
            port: tls_port,
            lan_host,
            tls_port,
            public: false,
            fingerprint: fingerprint.to_owned(),
            name,
        },
    })
}

/// Builds the QR payload for one pairing code from the bridge's fixed base:
/// same host, port, fingerprint and Mac name for every device added.
fn build_qr(base: &QrBase, code: &str) -> QrPayload {
    let fingerprint = base.fingerprint.as_str();
    let mut url = if base.public {
        format!(
            "kil://{}:443?code={code}&fp=sha256:{fingerprint}&v=1&tun=ws&lan={}:{}",
            base.host, base.lan_host, base.tls_port
        )
    } else {
        format!(
            "kil://{}:{}?code={code}&fp=sha256:{fingerprint}&v=1",
            base.host, base.port
        )
    };
    if let Some(name) = &base.name {
        url.push_str("&name=");
        url.push_str(name);
    }
    QrPayload {
        host: base.host.clone(),
        port: base.port,
        code: code.to_owned(),
        fingerprint: base.fingerprint.clone(),
        url,
    }
}

/// This Mac's name as the QR carries it: `[a-z0-9-]{1,32}`, lowercased, or
/// `None` when nothing usable is left (the `&name=` parameter is then omitted).
fn mac_name() -> Option<String> {
    sanitize_hostname(&hostname()?)
}

/// The machine's host name from `gethostname(2)`.
#[expect(
    unsafe_code,
    reason = "libc::gethostname is the only portable host name API"
)]
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid writable buffer and its length is passed as the
    // buffer size; the call writes at most that many bytes.
    let result = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if result != 0 {
        return None;
    }
    let end = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn sanitize_hostname(raw: &str) -> Option<String> {
    let name: String = raw
        .to_ascii_lowercase()
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
        .take(32)
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The fixed loopback port of the WebSocket shim: the ingress rule in the
/// Cloudflare dashboard points at `http://127.0.0.1:48242`, so it cannot be
/// random.
const SHIM_PORT: u16 = 48242;

/// The user's own Cloudflare Tunnel to the bridge: `cloudflared` dials out
/// with their tunnel's token, so no router or NAT setup is involved, and
/// the ingress rule on their account forwards the phone's `wss://`
/// connection to the loopback WebSocket shim below. The pinned TLS stream
/// rides inside the WebSocket frames, so Cloudflare relays ciphertext only.
struct PublicTunnel {
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PublicTunnel {
    async fn start(tls_port: u16, token: &str, error: Arc<Mutex<Option<String>>>) -> Result<Self> {
        let shim = TcpListener::bind((Ipv4Addr::LOCALHOST, SHIM_PORT))
            .await
            .with_context(|| format!("bind the WebSocket shim on 127.0.0.1:{SHIM_PORT}"))?;
        tokio::spawn(ws_shim_loop(shim, tls_port));

        let Some(cloudflared) = find_cloudflared() else {
            bail!("Public internet needs cloudflared (brew install cloudflared)");
        };
        // The token travels only in the environment, never on the command
        // line where other processes could read it.
        let mut child = Command::new(cloudflared)
            .args(["tunnel", "--no-autoupdate", "run"])
            .env("TUNNEL_TOKEN", token)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("start cloudflared")?;
        wait_for_tunnel_ready(&mut child).await?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(wait_on_tunnel(child, stop_rx, error));
        Ok(Self {
            stop: stop_tx,
            task: Some(task),
        })
    }

    async fn stop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Watches `cloudflared` once the tunnel is up: an unexpected exit is logged
/// and put in the bridge's error slot so the Settings panel can show it; the
/// stop signal kills the child and waits for it quietly.
async fn wait_on_tunnel(
    mut child: Child,
    mut stop: watch::Receiver<bool>,
    error: Arc<Mutex<Option<String>>>,
) {
    tokio::select! {
        status = child.wait() => {
            if *stop.borrow() {
                return;
            }
            let reason = match status {
                Ok(status) if status.success() => "exited".to_owned(),
                Ok(status) => format!("exited with {status}"),
                Err(err) => format!("could not be awaited: {err}"),
            };
            log::error!("cloudflared {reason}");
            *error.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(format!("the Cloudflare Tunnel {reason}"));
        }
        _ = stop.changed() => {
            if let Err(err) = child.kill().await {
                log::warn!("cloudflared: failed to stop the tunnel: {err}");
            }
            let _ = child.wait().await;
        }
    }
}

/// `cloudflared` on the `PATH` or where Homebrew puts it — a GUI launch
/// often has neither `/opt/homebrew/bin` nor `/usr/local/bin` on its `PATH`.
fn find_cloudflared() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("cloudflared");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    [
        "/opt/homebrew/bin/cloudflared",
        "/usr/local/bin/cloudflared",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|candidate| candidate.is_file())
}

/// Drains `cloudflared`'s output until it registers a tunnel connection,
/// then keeps draining in the background so the pipe never blocks the child.
async fn wait_for_tunnel_ready(child: &mut Child) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<String>(128);
    if let Some(stdout) = child.stdout.take() {
        forward_lines(stdout, tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        forward_lines(stderr, tx);
    }
    let mut recent: Vec<String> = Vec::new();
    let found = tokio::time::timeout(
        Duration::from_secs(30),
        read_until_registered(&mut rx, &mut recent),
    )
    .await;
    match found {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = child.kill().await;
            return Err(err);
        }
        Err(_) => {
            let _ = child.kill().await;
            bail!(
                "cloudflared did not register a tunnel connection in 30s; its last output:\n{}",
                recent.join("\n")
            );
        }
    }
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            log::debug!("cloudflared: {line}");
        }
    });
    Ok(())
}

async fn read_until_registered(
    rx: &mut mpsc::Receiver<String>,
    recent: &mut Vec<String>,
) -> Result<()> {
    while let Some(line) = rx.recv().await {
        log::debug!("cloudflared: {line}");
        if tunnel_registered(&line) {
            return Ok(());
        }
        recent.push(line);
        if recent.len() > 20 {
            recent.remove(0);
        }
    }
    bail!(
        "cloudflared exited before registering a tunnel connection; its last output:\n{}",
        recent.join("\n")
    )
}

fn forward_lines<R>(reader: R, tx: mpsc::Sender<String>)
where
    R: AsyncRead + Send + Unpin + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).await.is_err() {
                break;
            }
        }
    });
}

/// Whether a line of `cloudflared` output says a tunnel connection is up.
fn tunnel_registered(line: &str) -> bool {
    line.contains("Registered tunnel connection")
}

/// The WebSocket shim the tunnel points at: each upgrade dials the bridge's
/// own TLS listener on loopback and pumps bytes between WebSocket binary
/// payloads and the TCP stream, so the pairing lines and wire frames inside
/// the TLS session never know the tunnel exists.
///
/// Tunneled connections reach the TLS listener from 127.0.0.1, so the per-IP
/// pairing throttle buckets them all together. That is acceptable: failed
/// pairings are still delayed, the bucket just is not per-phone.
async fn ws_shim_loop(listener: TcpListener, tls_port: u16) {
    let slots = Arc::new(Semaphore::new(MAX_SHIM_CONNECTIONS));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = handle_ws_connection(stream, tls_port).await {
                log::info!("tunneled connection ended: {err:#}");
            }
        });
    }
}

/// Answers the HTTP request: a WebSocket upgrade gets a 101 (and `true`),
/// anything else a plain health-check response.
async fn ws_upgrade(stream: &mut TcpStream) -> Result<bool> {
    let headers = read_http_headers(stream).await?;
    let Some(key) = header_value(&headers, "sec-websocket-key") else {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nkil bridge",
            )
            .await?;
        return Ok(false);
    };
    let accept = ws_accept(&key);
    stream
        .write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    Ok(true)
}

async fn handle_ws_connection(mut stream: TcpStream, tls_port: u16) -> Result<()> {
    let upgraded = tokio::time::timeout(AUTH_TIMEOUT, ws_upgrade(&mut stream))
        .await
        .context("WebSocket upgrade timed out")??;
    if !upgraded {
        return Ok(());
    }

    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, tls_port))
        .await
        .context("dial the bridge's TLS listener")?;
    let (mut ws_read, mut ws_write) = stream.into_split();
    let (mut tcp_read, mut tcp_write) = tcp.into_split();

    // One writer task owns the WebSocket side: TCP bytes become binary
    // frames, and pongs/close from the frame loop go through the same queue.
    // A written-out frame comes back through `free`, so steady traffic moves
    // two buffers instead of allocating one per frame (DESIGN.md §6.4).
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer = tokio::spawn(async move {
        while let Some(mut frame) = out_rx.recv().await {
            let written = ws_write.write_all(&frame).await.is_ok();
            frame.clear();
            let _ = free_tx.try_send(frame);
            if !written {
                break;
            }
        }
    });
    let pump_tx = out_tx.clone();
    let pump = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 << 10];
        let mut frame = Vec::new();
        loop {
            match tcp_read.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    log::debug!("ws shim: tcp read ended");
                    // The TLS side ended: close the WebSocket too, so the
                    // phone does not hang on a dead tunnel.
                    let _ = pump_tx.send(encode_ws_frame(8, &[])).await;
                    break;
                }
                Ok(n) => {
                    encode_ws_frame_into(2, &buf[..n], &mut frame);
                    if pump_tx.send(std::mem::take(&mut frame)).await.is_err() {
                        break;
                    }
                    frame = free_rx.try_recv().unwrap_or_default();
                }
            }
        }
    });

    // The payloads are one byte stream: continuation and binary (and,
    // defensively, text) payloads just append to the TCP side — there is no
    // message to reassemble.
    let mut scratch = Vec::new();
    loop {
        let (opcode, len) = match read_ws_frame(&mut ws_read, &mut scratch).await {
            Ok(frame) => frame,
            Err(err) => {
                log::debug!("ws shim: frame read ended: {err:#}");
                break;
            }
        };
        if (0..=2).contains(&opcode) {
            if tcp_write.write_all(&scratch[..len]).await.is_err() {
                break;
            }
        } else if opcode == 8 {
            let _ = out_tx.send(encode_ws_frame(8, &scratch[..len])).await;
            break;
        } else if opcode == 9
            && out_tx
                .send(encode_ws_frame(10, &scratch[..len]))
                .await
                .is_err()
        {
            break;
        }
    }
    pump.abort();
    writer.abort();
    Ok(())
}

/// HTTP headers up to the blank line, read a byte at a time so nothing past
/// the headers is swallowed before the frame loop takes over.
async fn read_http_headers<R>(stream: &mut R) -> Result<String>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await?;
        bytes.push(byte[0]);
        if bytes.len() > (16 << 10) {
            bail!("HTTP headers too large");
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// The `Sec-WebSocket-Accept` answer for a client's key (RFC 6455 §1.3):
/// SHA-1 of the key and the protocol's fixed GUID, base64-encoded.
fn ws_accept(key: &str) -> String {
    let mut input = key.to_owned();
    input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes()).as_ref())
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        for shift in [18, 12, 6, 0] {
            out.push(BASE64[usize::try_from((triple >> shift) & 0x3f).unwrap_or(0)] as char);
        }
        for _ in chunk.len()..3 {
            out.pop();
        }
        for _ in chunk.len()..3 {
            out.push('=');
        }
    }
    out
}

/// One client frame, unmasked: its opcode and the payload's length in `scratch`, which the
/// caller keeps between frames — a steady stream then allocates nothing (DESIGN.md §6.4).
/// Client frames are masked; a single frame is capped at 16 MiB.
async fn read_ws_frame<R>(reader: &mut R, scratch: &mut Vec<u8>) -> Result<(u8, usize)>
where
    R: AsyncRead + Unpin,
{
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).await?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let len: u64 = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            u64::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            u64::from_be_bytes(ext)
        }
        len => u64::from(len),
    };
    if len > (16 << 20) {
        bail!("WebSocket frame too large");
    }
    let mask = if masked {
        let mut mask = [0u8; 4];
        reader.read_exact(&mut mask).await?;
        Some(mask)
    } else {
        None
    };
    let len = usize::try_from(len).map_err(|_| anyhow::anyhow!("WebSocket frame too large"))?;
    scratch.clear();
    scratch.resize(len, 0);
    reader.read_exact(scratch).await?;
    if let Some(mask) = mask {
        unmask(scratch, mask);
    }
    Ok((opcode, len))
}

/// The bridge's runtime: one worker thread, since it only shuttles bytes — a default
/// runtime parks one per core (DESIGN.md §6.4).
fn bridge_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
}

/// Undoes a client frame's masking: the four mask bytes repeat across the payload, so the
/// XOR runs four bytes at a time.
fn unmask(payload: &mut [u8], mask: [u8; 4]) {
    let key = u32::from_ne_bytes(mask);
    let (chunks, remainder) = payload.as_chunks_mut::<4>();
    for chunk in chunks {
        let word = u32::from_ne_bytes(*chunk);
        *chunk = (word ^ key).to_ne_bytes();
    }
    for (byte, mask) in remainder.iter_mut().zip(mask.iter().cycle()) {
        *byte ^= mask;
    }
}

/// One unmasked server frame (FIN set) carrying `payload`, built into the caller's buffer.
fn encode_ws_frame_into(opcode: u8, payload: &[u8], frame: &mut Vec<u8>) {
    frame.clear();
    frame.reserve(payload.len() + 10);
    frame.push(0x80 | opcode);
    match payload.len() {
        0..=125 => frame.push(u8::try_from(payload.len()).unwrap_or(125)),
        126..=65_535 => {
            frame.push(126);
            let len = u16::try_from(payload.len()).unwrap_or(u16::MAX);
            frame.extend_from_slice(&len.to_be_bytes());
        }
        _ => {
            frame.push(127);
            let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            frame.extend_from_slice(&len.to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
}

/// One unmasked server frame (FIN set) carrying `payload`.
fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    encode_ws_frame_into(opcode, payload, &mut frame);
    frame
}

/// Makes sure Kil's session server is up: the Kil app normally runs it, and
/// `kil --remote` can start it itself (the standalone binary cannot). The
/// server daemonizes, so after launching we wait for its socket to appear.
async fn ensure_server(socket_path: &Path, launcher: Option<&Path>, dir: &Path) -> Result<()> {
    if UnixStream::connect(socket_path).await.is_ok() {
        log::info!(
            "session server already running at {}",
            socket_path.display()
        );
        return Ok(());
    }
    log::info!("session server not running; starting it");
    let Some(exe) = launcher else {
        bail!(
            "Kil's session server is not running ({}); open Kil first",
            socket_path.display()
        )
    };
    kil_term::server::launch(exe, dir).context("start Kil's session server")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            bail!(
                "Kil's session server did not start ({}); open Kil first",
                socket_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Holds one idle connection to the session server so it does not hit its
/// idle timeout and exit between the QR being printed and a phone connecting.
/// The server treats it as a client; it sends only a `Hello` frame.
async fn keep_alive(socket_path: &Path) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path).await?;
    log::info!("keep-alive connected to {}", socket_path.display());
    // Hello { protocol: 2 } — the wire protocol's very first frame: a u32
    // length of 5 (one kind byte + four protocol bytes), kind 1, payload.
    stream.write_all(&[5, 0, 0, 0, 1, 2, 0, 0, 0]).await?;
    tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    Ok(())
}

/// What the bridge needs before it accepts a phone: the session server up, whether it tags
/// remote clients (probed once, not once per phone connection: the app's presence poll needs
/// the answer too), and the tunnel, if one is configured.
async fn prepare(
    socket_path: &Path,
    config: &Config,
    tunnel_token: Option<&str>,
    tls_port: u16,
    tags_remote: &AtomicBool,
    error: Arc<Mutex<Option<String>>>,
) -> Result<(bool, Option<PublicTunnel>)> {
    ensure_server(socket_path, config.launcher.as_deref(), &config.dir).await?;
    keep_alive(socket_path).await?;
    let tags = server_tags_remote(socket_path).await;
    tags_remote.store(tags, Ordering::Release);
    let tunnel = match tunnel_token {
        Some(token) => Some(PublicTunnel::start(tls_port, token, error).await?),
        None => None,
    };
    Ok((tags, tunnel))
}

/// Runs `work` unless shutdown is signalled first: `None` then, with `work` dropped.
async fn until_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<Option<T>> {
    let stopped = async {
        // A closed channel means the bridge handle is gone: nobody is left to serve.
        while !*stop.borrow_and_update() && stop.changed().await.is_ok() {}
    };
    tokio::select! {
        done = work => done.map(Some),
        () = stopped => Ok(None),
    }
}

async fn serve(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    relay: Relay,
    auth: Arc<Mutex<Auth>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let auth_gate = Arc::new(Semaphore::new(1));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (tcp, peer) = accepted?;
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                let acceptor = acceptor.clone();
                let auth = Arc::clone(&auth);
                let relay = relay.clone();
                let gate = Arc::clone(&auth_gate);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = handle_connection(acceptor, tcp, peer, relay, auth, gate).await {
                        log::info!("remote connection from {peer} ended: {err:#}");
                    }
                });
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow_and_update() {
                    log::info!("stopping (shutdown)");
                    return Ok(());
                }
            }
        }
    }
}

/// Waits out one failed attempt's penalty. Called with the auth gate held,
/// so the delay is a real attempt-rate limit, not a courtesy sleep in an
/// unbounded spawned task.
async fn fail_penalty(auth: &Mutex<Auth>, ip: IpAddr) {
    let delay = {
        let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.failure_delay(ip, std::time::Instant::now())
    };
    tokio::time::sleep(delay).await;
}

/// One auth line: at most [`MAX_AUTH_LINE`] bytes, newline-terminated,
/// within [`AUTH_TIMEOUT`]. `None` on EOF, oversize, timeout or error.
async fn read_auth_line<R>(reader: &mut R) -> Option<String>
where
    R: AsyncRead + Unpin,
{
    let read = async {
        let mut bytes = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match reader.read(&mut byte).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
            if byte[0] == b'\n' {
                break;
            }
            bytes.push(byte[0]);
            if bytes.len() > MAX_AUTH_LINE {
                return None;
            }
        }
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        Some(String::from_utf8_lossy(&bytes).into_owned())
    };
    tokio::time::timeout(AUTH_TIMEOUT, read).await.ok()?
}

async fn handle_connection(
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
    relay: Relay,
    auth: Arc<Mutex<Auth>>,
    auth_gate: Arc<Semaphore>,
) -> Result<()> {
    // A silent TCP peer must not stop other sockets from completing TLS. Only
    // the KIL exchange is serialized, keeping password attempts under one gate.
    let deadline = tokio::time::Instant::now() + AUTH_TIMEOUT;
    let Ok(Ok(tls)) = tokio::time::timeout_at(deadline, acceptor.accept(tcp)).await else {
        if let Ok(Ok(_permit)) = tokio::time::timeout(AUTH_TIMEOUT, auth_gate.acquire_owned()).await
        {
            fail_penalty(&auth, peer.ip()).await;
        }
        return Ok(());
    };
    let mut reader = BufReader::new(tls);
    let Ok(Ok(auth_permit)) = tokio::time::timeout_at(deadline, auth_gate.acquire_owned()).await
    else {
        return Ok(());
    };
    let outcome = tokio::time::timeout_at(deadline, authenticate(&mut reader, &auth))
        .await
        .ok()
        .flatten();
    let Some(authenticated) = outcome else {
        fail_penalty(&auth, peer.ip()).await;
        let _ = reply(&mut reader, "ERR rejected").await;
        return Ok(());
    };
    let ok_reply = authenticated.reply;
    let device_id = authenticated.device_id;
    let revoked = {
        let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.note_success(peer.ip());
        guard.note_connected(&device_id);
        guard.revoke_signal(&device_id)
    };
    let _active = ActiveConnection::new(Arc::clone(&auth), device_id.clone());

    // Authentication is complete; deliver its reply before fallible relay setup.
    tokio::time::timeout(AUTH_TIMEOUT, reply(&mut reader, &ok_reply))
        .await
        .context("send the authentication reply")??;
    drop(auth_permit);

    let mut unix = UnixStream::connect(&relay.socket_path)
        .await
        .context("connect to Kil's session server")?;
    // A supporting server tags the connection a phone's from this declaration, so its
    // input reads as driving; an older one never sees it, and the relay then behaves
    // exactly as before.
    if relay.tags_remote {
        unix.write_all(REMOTE_DECLARATION)
            .await
            .context("declare the relay a phone's")?;
    }

    // A client may pipeline its first wire frame with KIL3's RESP. Preserve
    // anything the line reader buffered instead of dropping it at into_inner.
    let pending = reader.buffer().to_vec();
    let tls = reader.into_inner();
    if !pending.is_empty() {
        unix.write_all(&pending)
            .await
            .context("forward pipelined wire bytes")?;
    }
    pump_bidirectional(tls, unix, revoked).await;
    Ok(())
}

async fn pump<R, W>(reader: &mut R, writer: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; RELAY_BUFFER_SIZE];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return writer.flush().await;
        }
        writer.write_all(&buffer[..read]).await?;
    }
}

async fn pump_bidirectional<A, B>(a: A, b: B, mut revoked: watch::Receiver<bool>)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut a_reader, mut a_writer) = split(a);
    let (mut b_reader, mut b_writer) = split(b);
    // A revoked device's connection ends mid-pump: the select arm fires and the
    // streams drop, closing both sides.
    let revoke = async {
        loop {
            if *revoked.borrow_and_update() || revoked.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        biased;
        () = revoke => {}
        _ = pump(&mut a_reader, &mut b_writer) => {}
        _ = pump(&mut b_reader, &mut a_writer) => {}
    }
}

/// An authenticated phone connection, counted in [`Auth::active`] until it
/// ends (normally, by revocation, or on an error).
struct ActiveConnection {
    auth: Arc<Mutex<Auth>>,
    device_id: String,
}

impl ActiveConnection {
    fn new(auth: Arc<Mutex<Auth>>, device_id: String) -> Self {
        Self { auth, device_id }
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        let mut guard = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
        guard.note_disconnected(&self.device_id);
    }
}

/// The wire protocol's `Remote` frame (kind 19, empty): a u32 length of 1, the kind, no
/// payload. Sent on a relay connection before the phone's own bytes.
const REMOTE_DECLARATION: &[u8] = &[1, 0, 0, 0, 19];

/// Whether the session server understands the `Remote` declaration: a probe connection
/// says hello, declares itself remote, and asks for the sessions. A server from before
/// the declaration hangs up on the unknown frame instead of answering, which reads as
/// no support.
///
/// Asked once when the bridge starts: a server from the same generation answers the
/// app's `Watchers` query too, so this one probe decides whether a phone is reported
/// on the panes at all.
async fn server_tags_remote(socket_path: &Path) -> bool {
    tokio::time::timeout(Duration::from_secs(2), probe_remote(socket_path))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
}

async fn probe_remote(socket_path: &Path) -> Result<bool> {
    let mut stream = UnixStream::connect(socket_path).await?;
    // Hello { protocol: 2 }.
    stream.write_all(&[5, 0, 0, 0, 1, 2, 0, 0, 0]).await?;
    if read_kind(&mut stream).await? != 1 {
        return Ok(false);
    }
    stream.write_all(REMOTE_DECLARATION).await?;
    // List; answered with Sessions (kind 9) only if the declaration didn't hang up.
    stream.write_all(&[1, 0, 0, 0, 2]).await?;
    Ok(read_kind(&mut stream).await? == 9)
}

/// The kind byte of the next frame, discarding its payload.
async fn read_kind(stream: &mut UnixStream) -> Result<u8> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > (16 << 20) {
        bail!("bad frame length");
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok(body[0])
}

async fn reply(reader: &mut TlsReader, text: &str) -> Result<()> {
    let writer = reader.get_mut();
    writer.write_all(text.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

type TlsReader = BufReader<tokio_rustls::server::TlsStream<TcpStream>>;

/// A completed auth exchange: the `OK …` reply and the device it proved.
struct Authenticated {
    reply: String,
    device_id: String,
}

/// Runs one auth exchange over the TLS stream. `KIL1`/`KIL4` spend a pending
/// pairing code and issue the device token (`KIL4` also names the device and
/// reports its new id); `KIL2` is the legacy bearer reconnect; `KIL3` proves
/// the token by HMAC challenge-response so it never crosses the wire again —
/// bare against every paired device, `KIL3 <id>` against that device only.
async fn authenticate(reader: &mut TlsReader, auth: &Mutex<Auth>) -> Option<Authenticated> {
    let line = read_auth_line(reader).await?;
    if let Some(code) = line.strip_prefix("KIL1 ") {
        let (token, device_id) = pair_with_code(code, DEFAULT_DEVICE_NAME, auth)?;
        return Some(Authenticated {
            reply: format!("OK {token}"),
            device_id,
        });
    }
    if let Some(rest) = line.strip_prefix("KIL4 ") {
        let (code, name) = rest.split_once(' ').unwrap_or((rest, ""));
        let (token, device_id) = pair_with_code(code, name, auth)?;
        return Some(Authenticated {
            reply: format!("OK {token} {device_id}"),
            device_id,
        });
    }
    if let Some(token) = line.strip_prefix("KIL2 ") {
        // Legacy clients retain the OK payload as their session token.
        let device_id = {
            let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
            let device_id = bearer_device(&guard, token)?;
            guard.note_seen(&device_id);
            device_id
        };
        return Some(Authenticated {
            reply: format!("OK {}", token.trim()),
            device_id,
        });
    }
    let requested_id = if line == "KIL3" {
        None
    } else {
        Some(line.strip_prefix("KIL3 ")?.trim().to_owned())
    };
    let nonce = random_bytes32().ok()?;
    reply(reader, &format!("CHAL {}", to_hex(&nonce)))
        .await
        .ok()?;
    let response = read_auth_line(reader).await?;
    let presented = decode_hex32(response.strip_prefix("RESP ")?)?;
    let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
    let device_id = kil3_device(&guard, requested_id.as_deref(), &presented, &nonce)?;
    guard.note_seen(&device_id);
    let reply = match requested_id {
        Some(_) => {
            let name = guard
                .devices
                .iter()
                .find(|device| device.id == device_id)
                .map_or("", |device| device.name.as_str());
            format!("OK device {device_id} {name}")
        }
        None => "OK device".to_owned(),
    };
    Some(Authenticated { reply, device_id })
}

/// `KIL1`/`KIL4`: each pairing code works once, ever, until a local reset.
/// The new device's verifier is persisted before the token is handed out; if
/// that write fails, the pairing does not happen. Returns the token and the
/// new device's id.
fn pair_with_code(code: &str, name: &str, auth: &Mutex<Auth>) -> Option<(String, String)> {
    let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.devices.len() >= MAX_DEVICES {
        return None;
    }
    let mut matched = None;
    for (index, pending) in guard.codes.iter().enumerate() {
        if constant_time_eq(code.as_bytes(), pending.as_bytes()) {
            matched.get_or_insert(index);
        }
    }
    let index = matched?;
    let token_bytes = random_bytes32().ok()?;
    let verifier = verifier_of(&token_bytes);
    let mut id = random_hex16().ok()?;
    while guard.devices.iter().any(|device| device.id == id) {
        id = random_hex16().ok()?;
    }
    let now = unix_now();
    let device = Device {
        id: id.clone(),
        name: clean_name(name),
        verifier,
        created_at: now,
        last_seen_at: now,
    };
    let pending = guard.codes.remove(index);
    guard.devices.push(device);
    if let Err(err) = guard.save() {
        log::warn!("bridge: could not persist the paired device: {err:#}");
        guard.devices.pop();
        guard.codes.insert(index, pending);
        return None;
    }
    guard.revoked.insert(id.clone(), watch::channel(false).0);
    Some((to_hex(&token_bytes), id))
}

/// `KIL2` legacy bearer: derive the verifier from the presented token and
/// compare against every device in constant time. The bridge holds no token
/// plaintext.
fn bearer_device(auth: &Auth, token: &str) -> Option<String> {
    let bytes = decode_hex32(token)?;
    let presented = verifier_of(&bytes);
    let mut matched: Option<&Device> = None;
    for device in &auth.devices {
        if constant_time_diff(&presented, &device.verifier) == 0 {
            matched = Some(device);
        }
    }
    matched.map(|device| device.id.clone())
}

/// `KIL3`: matches the presented HMAC against every device (or only `id`),
/// looping over all of them without an early exit. An id that names no device
/// still costs one HMAC against a zero verifier, so ids cannot be probed by
/// timing.
fn kil3_device(
    auth: &Auth,
    id: Option<&str>,
    presented: &[u8; 32],
    nonce: &[u8; 32],
) -> Option<String> {
    let fp = &auth.fingerprint_bytes;
    let mut matched: Option<String> = None;
    let mut tried = false;
    for device in &auth.devices {
        if id.is_some_and(|wanted| device.id != wanted) {
            continue;
        }
        tried = true;
        let expected = kil3_response(&device.verifier, nonce, fp);
        if constant_time_eq(presented, &expected) {
            matched = Some(device.id.clone());
        }
    }
    if !tried {
        let expected = kil3_response(&[0u8; 32], nonce, fp);
        let _ = std::hint::black_box(constant_time_eq(presented, &expected));
        return None;
    }
    matched
}

/// The verifier/key bytes for a device token: SHA-256 of its 32 raw bytes.
fn verifier_of(token_bytes: &[u8; 32]) -> [u8; 32] {
    let digest_bytes = digest(&SHA256, token_bytes);
    *digest_bytes
        .as_ref()
        .first_chunk::<32>()
        .unwrap_or(&[0u8; 32])
}

/// The `KIL3` signed message: domain, nonce and the pinned certificate
/// fingerprint, NUL-separated, so a response is bound to this bridge.
fn kil3_message(nonce: &[u8; 32], fingerprint_bytes: &[u8; 32]) -> Vec<u8> {
    let mut message = Vec::with_capacity(11 + 1 + 32 + 1 + 32);
    message.extend_from_slice(b"kil-auth-v3");
    message.push(0);
    message.extend_from_slice(nonce);
    message.push(0);
    message.extend_from_slice(fingerprint_bytes);
    message
}

fn kil3_response(verifier: &[u8; 32], nonce: &[u8; 32], fingerprint_bytes: &[u8; 32]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, verifier);
    let tag = hmac::sign(&key, &kil3_message(nonce, fingerprint_bytes));
    *tag.as_ref().first_chunk::<32>().unwrap_or(&[0u8; 32])
}

/// Exactly 64 hex chars → 32 bytes; anything else is no value.
fn decode_hex32(text: &str) -> Option<[u8; 32]> {
    let text = text.trim();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Compares two byte slices without an early exit on the first difference,
/// returning the XOR accumulation (`0` when equal).
fn constant_time_diff(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 1;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff
}

/// Compares two byte slices without an early exit on the first difference.
/// `verify_slices_are_equal` is deprecated in ring, and this is all we need.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    constant_time_diff(a, b) == 0
}

/// Prints the QR and the human-readable pairing details.
fn print_qr(payload: &str, code: &str, fingerprint: &str, dir: &Path, public: bool) {
    let image = match qrcode::QrCode::new(payload.as_bytes()) {
        Ok(qr) => qr
            .render::<unicode::Dense1x2>()
            .quiet_zone(true)
            .module_dimensions(1, 1)
            .build(),
        Err(err) => format!("(QR failed to render: {err})"),
    };
    println!();
    println!("{image}");
    println!();
    println!("Kil Mobile — direct connection");
    println!("  pairing code:  {code}");
    println!("  fingerprint:  sha256:{fingerprint}");
    println!("  session dir:   {}", dir.display());
    println!("  paste URL:     {payload}");
    if public {
        println!(
            "  public: this bridge is reachable from anywhere through your own Cloudflare Tunnel, on your"
        );
        println!("          account and domain — outbound-only,");
        println!("          no router setup; the tunnel closes when the bridge stops.");
        println!(
            "          Traffic stays end-to-end encrypted to Kil; Cloudflare relays ciphertext only."
        );
    }
    println!(
        "  Each code pairs one device; added and paired devices persist across restarts until revoked or reset."
    );
    println!();
}

/// The LAN address the iPhone should dial; the UDP trick picks the interface
/// used by the default route without sending a packet.
fn lan_ip() -> Result<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect("8.8.8.8:80")?;
    Ok(socket.local_addr()?.ip())
}

fn random_bytes32() -> Result<[u8; 32]> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("system RNG failed"))?;
    Ok(bytes)
}

/// A 256-bit secret as 64 lowercase hex chars (pairing codes, device tokens).
fn random_hex32() -> Result<String> {
    Ok(to_hex(&random_bytes32()?))
}

/// A device id: 64 random bits as 16 lowercase hex chars.
fn random_hex16() -> Result<String> {
    Ok(to_hex(&random_bytes32()?[..8]))
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[usize::from(b >> 4)] as char);
        s.push(HEX[usize::from(b & 0x0f)] as char);
    }
    s
}

fn fingerprint(cert: &CertificateDer<'_>) -> String {
    to_hex(digest(&SHA256, cert.as_ref()).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CODE: &str = "abababababababababababababababababababababababababababababababab";
    // Shared with the Dart KilConnection tests: same token/nonce/fingerprint.
    const VECTOR_TOKEN: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const VECTOR_NONCE: &str = "ffeeddccbbaa9988776655443322110000112233445566778899aabbccddeeff";
    const VECTOR_FP: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    const VECTOR_VERIFIER: &str =
        "630dcd2966c4336691125448bbb25b4ff412a49c732db2c8abc1b8581bd710dd";
    const VECTOR_HMAC: &str = "959d4759b29834e5ad283c5092754532c28650d6db81406f786965127c000822";

    fn auth_with(dir: &Path, codes: &[&str], devices: Vec<Device>) -> Mutex<Auth> {
        Mutex::new(Auth {
            dir: dir.to_owned(),
            fingerprint: VECTOR_FP.to_owned(),
            fingerprint_bytes: decode_hex32(VECTOR_FP).unwrap(),
            codes: codes.iter().map(|code| (*code).to_owned()).collect(),
            revoked: devices
                .iter()
                .map(|device| (device.id.clone(), watch::channel(false).0))
                .collect(),
            active: HashMap::new(),
            devices,
            failures: HashMap::new(),
            global_failures: (0, std::time::Instant::now()),
        })
    }

    fn device(id: &str, name: &str, verifier_hex: &str) -> Device {
        Device {
            id: id.to_owned(),
            name: name.to_owned(),
            verifier: decode_hex32(verifier_hex).unwrap(),
            created_at: 0,
            last_seen_at: 0,
        }
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kil-auth-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn kil1_spends_the_code_persists_only_the_verifier_and_kil2_reconnects() {
        let dir = scratch_dir("kil1");
        let auth = auth_with(&dir, &[TEST_CODE], Vec::new());
        let (token, id) =
            pair_with_code(TEST_CODE, "Tel de Tim", &auth).expect("the code should work");
        assert_eq!(token.len(), 64);
        assert!(decode_hex32(&token).is_some());
        assert_eq!(id.len(), 16);
        // A second phone with the same QR is rejected, forever.
        assert!(pair_with_code(TEST_CODE, "", &auth).is_none());
        // The issued token reconnects via the legacy bearer path.
        assert_eq!(
            bearer_device(&auth.lock().unwrap(), &token),
            Some(id.clone())
        );
        assert_eq!(bearer_device(&auth.lock().unwrap(), TEST_CODE), None);
        // The verifier reached disk before the token was handed out, and the
        // token plaintext is nowhere in the persisted state.
        let persisted = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(persisted.starts_with("v=2\n"));
        assert!(persisted.contains(&to_hex(&verifier_of(&decode_hex32(&token).unwrap()))));
        assert!(persisted.contains(&format!("device={id} ")));
        assert!(persisted.contains(" Tel de Tim\n"));
        assert!(!persisted.contains(&token), "no token plaintext on disk");
        assert!(!persisted.contains("code="), "the spent code is gone");
        let guard = auth.lock().unwrap();
        assert_eq!(guard.devices.len(), 1);
        assert_eq!(guard.devices[0].name, "Tel de Tim");
        assert_eq!(guard.codes.len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_code_is_rejected_and_leaves_no_verifier() {
        let dir = scratch_dir("wrong");
        let auth = auth_with(&dir, &[TEST_CODE], Vec::new());
        assert!(pair_with_code("cdcd", "", &auth).is_none());
        assert!(bearer_device(&auth.lock().unwrap(), TEST_CODE).is_none());
        let guard = auth.lock().unwrap();
        assert!(guard.devices.is_empty());
        assert_eq!(guard.codes, vec![TEST_CODE.to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kil3_matches_the_shared_known_answer_vector() {
        let token = decode_hex32(VECTOR_TOKEN).unwrap();
        let verifier = verifier_of(&token);
        assert_eq!(to_hex(&verifier), VECTOR_VERIFIER);
        let nonce = decode_hex32(VECTOR_NONCE).unwrap();
        let fp = decode_hex32(VECTOR_FP).unwrap();
        assert_eq!(to_hex(&kil3_response(&verifier, &nonce, &fp)), VECTOR_HMAC);
        // A response for another nonce or bridge does not verify.
        let other = kil3_response(&verifier, &[0u8; 32], &fp);
        assert!(!constant_time_eq(
            &other,
            &decode_hex32(VECTOR_HMAC).unwrap()
        ));
    }

    #[test]
    fn new_secrets_are_256_bit_lowercase_hex() {
        let secret = random_hex32().unwrap();
        assert_eq!(secret.len(), 64);
        assert!(
            secret
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn failure_delay_grows_after_the_budget_globally_and_per_ip() {
        let dir = scratch_dir("throttle");
        let auth = auth_with(&dir, &[TEST_CODE], Vec::new());
        let now = std::time::Instant::now();
        let mut guard = auth.lock().unwrap_or_else(PoisonError::into_inner);
        // Five failures from five different IPs still trip the global ledger:
        // tunnel peers collapse to 127.0.0.1, so per-IP alone is not enough.
        for octet in 0..5u8 {
            let ip = IpAddr::from(Ipv4Addr::new(203, 0, 113, octet));
            assert_eq!(guard.failure_delay(ip, now), Duration::from_secs(2));
        }
        let sixth = IpAddr::from(Ipv4Addr::new(198, 51, 100, 9));
        assert_eq!(guard.failure_delay(sixth, now), Duration::from_secs(30));
        // A new window resets the budget.
        let later = now + FAILURE_WINDOW + Duration::from_secs(1);
        assert_eq!(guard.failure_delay(sixth, later), Duration::from_secs(2));
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_pump_reads_64_kib_chunks() {
        struct Probe<'a> {
            bytes: &'a [u8],
            largest_buffer: usize,
        }

        impl AsyncRead for Probe<'_> {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                self.largest_buffer = self.largest_buffer.max(buffer.remaining());
                let count = self.bytes.len().min(buffer.remaining());
                buffer.put_slice(&self.bytes[..count]);
                self.bytes = &self.bytes[count..];
                std::task::Poll::Ready(Ok(()))
            }
        }

        let bytes = vec![7u8; RELAY_BUFFER_SIZE * 2 + 1];
        let mut reader = Probe {
            bytes: &bytes,
            largest_buffer: 0,
        };
        let mut written = Vec::new();
        pump(&mut reader, &mut written).await.unwrap();
        assert_eq!(reader.largest_buffer, RELAY_BUFFER_SIZE);
        assert_eq!(written, bytes);
    }

    #[tokio::test]
    async fn auth_lines_are_bounded_and_need_a_newline() {
        let mut ok: &[u8] = b"KIL3\n";
        assert_eq!(read_auth_line(&mut ok).await.as_deref(), Some("KIL3"));
        let mut crlf: &[u8] = b"KIL3\r\n";
        assert_eq!(read_auth_line(&mut crlf).await.as_deref(), Some("KIL3"));
        let mut no_newline: &[u8] = b"KIL3";
        assert_eq!(read_auth_line(&mut no_newline).await, None);
        let long = vec![b'A'; MAX_AUTH_LINE + 2];
        let mut oversize: &[u8] = &long;
        assert_eq!(read_auth_line(&mut oversize).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn auth_and_websocket_header_reads_time_out() {
        let (_auth_writer, mut auth_reader) = tokio::io::duplex(1);
        assert_eq!(read_auth_line(&mut auth_reader).await, None);

        let (_header_writer, mut header_reader) = tokio::io::duplex(1);
        let result =
            tokio::time::timeout(AUTH_TIMEOUT, read_http_headers(&mut header_reader)).await;
        assert!(result.is_err(), "incomplete HTTP headers hit the 5 s limit");
    }

    #[test]
    fn invalid_persisted_state_requires_an_explicit_reset() {
        let dir = scratch_dir("corrupt");
        let (first, _) = load_or_create_state(&dir, false).unwrap();
        std::fs::write(dir.join(PAIRING_FILE), b"v=1\ncode=nope\n").unwrap();
        assert!(load_or_create_state(&dir, false).is_err());
        // Reset is the only operation that repairs it, rotating the identity.
        let (second, _) = load_or_create_state(&dir, true).unwrap();
        assert_ne!(second.fingerprint, first.fingerprint);
        assert_eq!(second.codes.len(), 1);
        assert_eq!(second.codes[0].len(), 64);
        assert!(second.devices.is_empty());
        let (third, _) = load_or_create_state(&dir, false).unwrap();
        assert_eq!(third.fingerprint, second.fingerprint);
        assert_eq!(third.codes, second.codes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for name in [CERT_FILE, KEY_FILE, PAIRING_FILE] {
                let mode = std::fs::metadata(dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{name} is owner-only");
            }
        }
        // A key that does not belong to the certificate is never served.
        let other = scratch_dir("otherkey");
        load_or_create_state(&other, false).unwrap();
        std::fs::copy(other.join(KEY_FILE), dir.join(KEY_FILE)).unwrap();
        assert!(load_or_create_state(&dir, false).is_err());
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_accept_key_matches_the_rfc6455_vector() {
        assert_eq!(
            ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    /// A client frame as the phone sends it: FIN set, masked with 1,2,3,4.
    fn masked_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [1u8, 2, 3, 4];
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            0..=125 => frame.push(0x80 | u8::try_from(payload.len()).unwrap_or(125)),
            126..=65_535 => {
                frame.push(0xfe);
                let len = u16::try_from(payload.len()).unwrap_or(u16::MAX);
                frame.extend_from_slice(&len.to_be_bytes());
            }
            _ => {
                frame.push(0xff);
                let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
                frame.extend_from_slice(&len.to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, byte)| byte ^ mask[i % 4]),
        );
        frame
    }

    #[tokio::test]
    async fn masked_client_frames_decode_at_every_length() {
        let mut scratch = Vec::new();
        for payload in [vec![7u8; 3], vec![7u8; 200], vec![7u8; 70_000]] {
            let frame = masked_frame(2, &payload);
            let mut reader: &[u8] = &frame;
            let (opcode, len) = read_ws_frame(&mut reader, &mut scratch).await.unwrap();
            assert_eq!(opcode, 2);
            assert_eq!(&scratch[..len], payload);
        }
    }

    #[tokio::test]
    async fn server_frames_encode_unmasked_and_round_trip() {
        let mut scratch = Vec::new();
        for payload in [vec![9u8; 3], vec![9u8; 200], vec![9u8; 70_000]] {
            let frame = encode_ws_frame(2, &payload);
            assert_eq!(frame[0], 0x82);
            assert_eq!(frame[1] & 0x80, 0, "server frames are unmasked");
            let mut reader: &[u8] = &frame;
            let (opcode, len) = read_ws_frame(&mut reader, &mut scratch).await.unwrap();
            assert_eq!(opcode, 2);
            assert_eq!(&scratch[..len], payload);
        }
        assert_eq!(encode_ws_frame(2, &[0u8; 200])[1], 126);
        assert_eq!(encode_ws_frame(2, &vec![0u8; 70_000])[1], 127);
    }

    #[test]
    fn only_the_registration_line_says_the_tunnel_is_up() {
        assert!(tunnel_registered(
            "2026-01-01T00:00:00Z INF Registered tunnel connection connIndex=0 location=sjc"
        ));
        assert!(!tunnel_registered(
            "2026-01-01T00:00:00Z INF Starting tunnel tunnelID=abc"
        ));
        assert!(!tunnel_registered(
            "2026-01-01T00:00:00Z INF Connection 0 registered connIndex=0"
        ));
    }

    /// A scripted session server on a socket of its own: `script` answers the probe's
    /// frames, then the connection hangs up.
    fn fake_server(name: &str, script: Vec<Vec<u8>>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kil-probe-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            for reply in script {
                let mut len = [0u8; 4];
                if stream.read_exact(&mut len).await.is_err() {
                    return;
                }
                let len = u32::from_le_bytes(len) as usize;
                let mut body = vec![0u8; len];
                if stream.read_exact(&mut body).await.is_err() {
                    return;
                }
                if stream.write_all(&reply).await.is_err() {
                    return;
                }
            }
        });
        socket
    }

    #[tokio::test]
    async fn a_stalled_tls_handshake_does_not_block_another() {
        let dir = scratch_dir("concurrent-handshakes");
        let (state, acceptor) = load_or_create_state(&dir, false).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(state.cert_der.clone()))
            .unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let auth = Arc::new(Mutex::new(Auth::from_state(&dir, &state)));
        let relay = Relay {
            socket_path: dir.join("server.sock"),
            tags_remote: false,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(serve(listener, acceptor, relay, auth, shutdown_rx));

        let stalled = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let connected = tokio::time::timeout(
            Duration::from_secs(2),
            connector.connect(rustls::pki_types::ServerName::try_from("kil").unwrap(), tcp),
        )
        .await
        .expect("a stalled handshake does not hold the authentication gate");
        assert!(connected.is_ok());

        drop(stalled);
        shutdown_tx.send(true).unwrap();
        server.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_probe_sees_a_server_that_tags_remote() {
        // Hello answered, the declaration swallowed, List answered with Sessions.
        let socket = fake_server(
            "new",
            vec![
                vec![5, 0, 0, 0, 1, 2, 0, 0, 0],
                vec![],
                vec![5, 0, 0, 0, 9, 0, 0, 0, 0],
            ],
        );
        assert!(server_tags_remote(&socket).await);
    }

    /// A server from before the `Remote` declaration, on a socket of its own: it answers
    /// hello, then hangs up on the frame it doesn't know — as a real one from before
    /// 0.0.32 does, both to the declaration and to the app's `Watchers`.
    fn server_from_before_presence(dir: &Path) -> PathBuf {
        use std::io::{Read as _, Write as _};

        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let socket = dir.join("server.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut stream = stream;
                    // Hello { protocol: 2 }, then nothing: the next frame is unknown.
                    let _ = stream.write_all(&[5, 0, 0, 0, 1, 2, 0, 0, 0]);
                    let mut buf = [0u8; 64];
                    let _ = stream.read(&mut buf);
                });
            }
        });
        socket
    }

    fn bridge_on(dir: &Path) -> Arc<Bridge> {
        bridge_on_reset(dir, false)
    }

    fn bridge_on_reset(dir: &Path, reset_pairing: bool) -> Arc<Bridge> {
        Bridge::start(&Config {
            dir: dir.to_owned(),
            port: 0,
            host: Some("127.0.0.1".to_owned()),
            launcher: None,
            public: false,
            tunnel_hostname: None,
            tunnel_token: None,
            reset_pairing,
        })
        .expect("the bridge starts")
    }

    #[tokio::test]
    async fn a_current_server_reports_a_phone_to_the_bridge() {
        let dir = std::env::temp_dir().join(format!("kil-bridge-new-{}", std::process::id()));
        kil_term::server::serve_in_thread(&dir).unwrap();
        let bridge = bridge_on(&dir);
        wait_for_qr(&bridge, Duration::from_secs(15)).unwrap();
        assert!(
            bridge.reports_presence(),
            "a server that answers the declaration reports the phone"
        );
        bridge.stop();
    }

    #[tokio::test]
    async fn a_server_from_before_presence_reports_no_phone_to_the_bridge() {
        let dir = std::env::temp_dir().join(format!("kil-bridge-old-{}", std::process::id()));
        server_from_before_presence(&dir);
        let bridge = bridge_on(&dir);
        wait_for_qr(&bridge, Duration::from_secs(15)).unwrap();
        assert!(
            !bridge.reports_presence(),
            "a server that hangs up on the declaration reports no phone"
        );
        bridge.stop();
    }

    #[tokio::test]
    async fn setup_should_give_way_to_shutdown() {
        let (tx, mut rx) = watch::channel(false);
        let hung = std::future::pending::<Result<()>>();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(true).unwrap();
            tx
        });
        let started = std::time::Instant::now();
        assert!(until_stopped(&mut rx, hung).await.unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        stopper.await.unwrap();
    }

    #[tokio::test]
    async fn setup_should_give_way_to_a_shutdown_sent_before_it_began() {
        let (tx, mut rx) = watch::channel(false);
        tx.send(true).unwrap();
        let hung = std::future::pending::<Result<()>>();
        assert!(until_stopped(&mut rx, hung).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn setup_should_finish_and_keep_its_error_when_nothing_stops_it() {
        let (_tx, mut rx) = watch::channel(false);
        assert_eq!(
            until_stopped(&mut rx, async { Ok(7) }).await.unwrap(),
            Some(7)
        );
        let failed = until_stopped(&mut rx, async { bail!("no tunnel") as Result<()> }).await;
        assert!(failed.is_err_and(|err| err.to_string() == "no tunnel"));
    }

    #[tokio::test]
    async fn the_probe_falls_back_on_a_server_from_before_remote() {
        // Hello answered, then a hangup on the declaration: no declaration is sent.
        let socket = fake_server("old", vec![vec![5, 0, 0, 0, 1, 2, 0, 0, 0]]);
        assert!(!server_tags_remote(&socket).await);
    }

    fn state_with(codes: Vec<String>, devices: Vec<Device>) -> PairingState {
        PairingState {
            cert_der: Vec::new(),
            key_der: Vec::new(),
            fingerprint: VECTOR_FP.to_owned(),
            fingerprint_bytes: decode_hex32(VECTOR_FP).unwrap(),
            codes,
            devices,
        }
    }

    #[test]
    fn v1_with_a_verifier_migrates_to_a_device_without_revoking_it() {
        let dir = scratch_dir("v1-verifier");
        let (fresh, _) = load_or_create_state(&dir, false).unwrap();
        let verifier = verifier_of(&decode_hex32(VECTOR_TOKEN).unwrap());
        let v1 = format!(
            "v=1\nfingerprint={}\ncode={TEST_CODE}\nverifier={}\n",
            fresh.fingerprint,
            to_hex(&verifier)
        );
        std::fs::write(dir.join(PAIRING_FILE), &v1).unwrap();

        let (state, _acceptor) = load_or_create_state(&dir, false).unwrap();
        assert_eq!(state.fingerprint, fresh.fingerprint, "identity untouched");
        assert_eq!(state.devices.len(), 1);
        assert_eq!(state.devices[0].id.len(), 16);
        assert_eq!(state.devices[0].name, "iPhone");
        assert_eq!(state.devices[0].verifier, verifier);
        assert_eq!(state.devices[0].last_seen_at, 0);
        assert!(state.codes.is_empty(), "the spent v=1 code stays spent");
        assert_eq!(std::fs::read(dir.join(CERT_FILE)).unwrap(), fresh.cert_der);
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), fresh.key_der);
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(text.starts_with("v=2\n"), "rewritten as v=2 at once");
        assert!(!text.contains("verifier="));
        assert!(text.contains(&format!("device={} ", state.devices[0].id)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join(PAIRING_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // The old token still passes bare KIL3 and KIL2.
        let auth = Auth::from_state(&dir, &state);
        let nonce = decode_hex32(VECTOR_NONCE).unwrap();
        let answer = kil3_response(&verifier, &nonce, &state.fingerprint_bytes);
        let id = kil3_device(&auth, None, &answer, &nonce).expect("bare KIL3 accepts it");
        assert_eq!(id, state.devices[0].id);
        assert_eq!(bearer_device(&auth, VECTOR_TOKEN), Some(id.clone()));
        // The old KIL1 code stays rejected forever.
        let auth = Mutex::new(auth);
        assert!(pair_with_code(TEST_CODE, "", &auth).is_none());

        // A second load is stable: no new device, no new identity.
        let (again, _) = load_or_create_state(&dir, false).unwrap();
        assert_eq!(again.devices.len(), 1);
        assert_eq!(again.devices[0].id, id);
        assert_eq!(again.devices[0].verifier, verifier);
        assert_eq!(again.codes.len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_without_a_verifier_migrates_to_a_pending_code() {
        let dir = scratch_dir("v1-unpaired");
        let (fresh, _) = load_or_create_state(&dir, false).unwrap();
        let v1 = format!(
            "v=1\nfingerprint={}\ncode={TEST_CODE}\nverifier=\n",
            fresh.fingerprint
        );
        std::fs::write(dir.join(PAIRING_FILE), &v1).unwrap();
        let (state, _acceptor) = load_or_create_state(&dir, false).unwrap();
        assert_eq!(state.fingerprint, fresh.fingerprint);
        assert!(state.devices.is_empty());
        assert_eq!(state.codes, vec![TEST_CODE.to_owned()]);
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert_eq!(
            text,
            format!("v=2\nfingerprint={}\ncode={TEST_CODE}\n", fresh.fingerprint)
        );
        let auth = Mutex::new(Auth::from_state(&dir, &state));
        assert!(bearer_device(&auth.lock().unwrap(), TEST_CODE).is_none());
        assert!(pair_with_code(TEST_CODE, "", &auth).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_round_trips_codes_and_devices() {
        let id = "a".repeat(16);
        let cert = vec![1u8];
        let fp = to_hex(digest(&SHA256, &cert).as_ref());
        let mut state = state_with(
            vec![TEST_CODE.to_owned(), "cd".repeat(32)],
            vec![device(&id, "Tim's iPhone", VECTOR_VERIFIER)],
        );
        state.cert_der = cert;
        state.key_der = vec![2u8];
        state.fingerprint = fp.clone();
        let text = registry_text(&state.fingerprint, &state.codes, &state.devices);
        let (parsed, migrated) =
            parse_state(state.cert_der.clone(), state.key_der.clone(), &text, 0).unwrap();
        assert!(!migrated);
        assert_eq!(parsed.fingerprint, fp);
        assert_eq!(parsed.codes, state.codes);
        assert_eq!(parsed.devices.len(), 1);
        assert_eq!(parsed.devices[0].id, id);
        assert_eq!(parsed.devices[0].name, "Tim's iPhone");
        assert_eq!(
            parsed.devices[0].verifier,
            decode_hex32(VECTOR_VERIFIER).unwrap()
        );
    }

    #[test]
    fn the_registry_parser_is_strict() {
        let cert = vec![1u8];
        let key = vec![2u8];
        let fp = to_hex(digest(&SHA256, &cert).as_ref());
        let id = "a".repeat(16);
        let good_device = format!("device={id} 1 2 {VECTOR_VERIFIER} iPhone");
        let good = format!("v=2\nfingerprint={fp}\ncode={TEST_CODE}\n{good_device}\n");
        let (parsed, migrated) = parse_state(cert.clone(), key.clone(), &good, 0).unwrap();
        assert!(!migrated);
        assert_eq!(parsed.devices.len(), 1);

        let long_name = "n".repeat(MAX_NAME_BYTES + 1);
        let bad = [
            format!("v=2\nfingerprint={fp}\ncode={TEST_CODE}\nwhat=1\n"),
            format!("v=3\nfingerprint={fp}\ncode={TEST_CODE}\n"),
            format!("fingerprint={fp}\ncode={TEST_CODE}\n"),
            format!("v=2\nfingerprint={fp}\nfingerprint={fp}\ncode={TEST_CODE}\n"),
            format!("v=2\nfingerprint={fp}\n{good_device}\n{good_device}\n"),
            format!("v=2\nfingerprint={fp}\nverifier=\n"),
            format!("v=2\nfingerprint={fp}\ndevice={id} 1 2 zz iPhone\n"),
            format!(
                "v=2\nfingerprint={fp}\ndevice={} 1 2 {VECTOR_VERIFIER} iPhone\n",
                "A".repeat(16)
            ),
            format!(
                "v=2\nfingerprint={fp}\ndevice={} 1 2 {VECTOR_VERIFIER} iPhone\n",
                "a".repeat(15)
            ),
            format!("v=2\nfingerprint={fp}\ndevice={id} x 2 {VECTOR_VERIFIER} iPhone\n"),
            format!("v=2\nfingerprint={fp}\ndevice={id} 1 2 {VECTOR_VERIFIER} iPh\tone\n"),
            format!("v=2\nfingerprint={fp}\ndevice={id} 1 2 {VECTOR_VERIFIER} {long_name}\n"),
            format!("v=2\nfingerprint={fp}\ndevice={id} 1 2 {VECTOR_VERIFIER} \n"),
            format!(
                "v=2\nfingerprint={fp}\n{}",
                format!("code={TEST_CODE}\n").repeat(MAX_PENDING_CODES + 1)
            ),
            format!("v=2\nfingerprint={fp}\ncode=nope\n"),
            format!("v=1\nfingerprint={fp}\ncode={TEST_CODE}\n"),
            format!("v=1\nfingerprint={fp}\ncode={TEST_CODE}\nverifier=\ncode={TEST_CODE}\n"),
            format!("v=1\nfingerprint={fp}\ncode={TEST_CODE}\ncode={TEST_CODE}\nverifier=\n"),
        ];
        for (case, text) in bad.iter().enumerate() {
            assert!(
                parse_state(cert.clone(), key.clone(), text, 0).is_none(),
                "case {case} is not silently repaired"
            );
        }

        // A v=1 file's lines may come in any order.
        let reordered =
            format!("fingerprint={fp}\nverifier={VECTOR_VERIFIER}\ncode={TEST_CODE}\nv=1\n");
        let (parsed, migrated) = parse_state(cert.clone(), key.clone(), &reordered, 0).unwrap();
        assert!(migrated);
        assert_eq!(parsed.devices.len(), 1);
        assert_eq!(
            parsed.devices[0].verifier,
            decode_hex32(VECTOR_VERIFIER).unwrap()
        );
        assert_eq!(parsed.devices[0].name, DEFAULT_DEVICE_NAME);
        assert_eq!(parsed.codes.len(), 0);

        let mut many = format!("v=2\nfingerprint={fp}\n");
        for index in 0..=MAX_DEVICES {
            let _ = writeln!(many, "device={index:016x} 1 2 {VECTOR_VERIFIER} phone");
        }
        assert!(parse_state(cert, key, &many, 0).is_none());
    }

    #[test]
    fn device_names_are_cleaned_and_capped() {
        assert_eq!(clean_name(""), DEFAULT_DEVICE_NAME);
        assert_eq!(clean_name("   "), DEFAULT_DEVICE_NAME);
        assert_eq!(clean_name("  Tim's iPhone \n"), "Tim's iPhone");
        assert_eq!(clean_name("a\tb\x7fc"), "abc");
        assert_eq!(clean_name(&"x".repeat(100)).len(), MAX_NAME_BYTES);
        let long = clean_name(&format!("{}é", "x".repeat(39)));
        assert!(long.len() <= MAX_NAME_BYTES);
        assert!(long.is_char_boundary(long.len()));
    }

    #[test]
    fn pairing_caps_devices_and_pending_codes() {
        let dir = scratch_dir("caps");
        let auth = Mutex::new(Auth::from_state(&dir, &state_with(Vec::new(), Vec::new())));
        for _ in 0..MAX_PENDING_CODES {
            let code = auth.lock().unwrap().mint_code().expect("within the cap");
            assert_eq!(code.len(), 64);
        }
        assert!(auth.lock().unwrap().mint_code().is_err(), "codes cap");

        let devices: Vec<Device> = (0..MAX_DEVICES)
            .map(|index| device(&format!("{index:016x}"), "phone", VECTOR_VERIFIER))
            .collect();
        let full = Mutex::new(Auth::from_state(
            &dir,
            &state_with(vec![TEST_CODE.to_owned()], devices),
        ));
        assert!(
            pair_with_code(TEST_CODE, "", &full).is_none(),
            "devices cap"
        );
        assert_eq!(
            full.lock().unwrap().codes,
            vec![TEST_CODE.to_owned()],
            "the refused code stays pending"
        );
        let devices = full.lock().unwrap().devices.clone();
        let full_codes = Mutex::new(Auth::from_state(&dir, &state_with(Vec::new(), devices)));
        assert!(
            full_codes.lock().unwrap().mint_code().is_err(),
            "no code is minted when every device slot is taken"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kil3_selects_a_device_by_id_and_unknown_ids_cost_one_hmac() {
        let dir = scratch_dir("kil3-multi");
        let id_a = "aaaaaaaaaaaaaaaa";
        let id_b = "bbbbbbbbbbbbbbbb";
        let verifier_a = verifier_of(&decode_hex32(VECTOR_TOKEN).unwrap());
        let verifier_b = verifier_of(&[0x11u8; 32]);
        let auth = Auth::from_state(
            &dir,
            &state_with(
                Vec::new(),
                vec![
                    device(id_a, "A", &to_hex(&verifier_a)),
                    device(id_b, "B", &to_hex(&verifier_b)),
                ],
            ),
        );
        let nonce = decode_hex32(VECTOR_NONCE).unwrap();
        let answer_a = kil3_response(&verifier_a, &nonce, &auth.fingerprint_bytes);
        let answer_b = kil3_response(&verifier_b, &nonce, &auth.fingerprint_bytes);
        assert_eq!(
            kil3_device(&auth, None, &answer_a, &nonce),
            Some(id_a.to_owned())
        );
        assert_eq!(
            kil3_device(&auth, None, &answer_b, &nonce),
            Some(id_b.to_owned())
        );
        assert_eq!(
            kil3_device(&auth, Some(id_a), &answer_a, &nonce),
            Some(id_a.to_owned())
        );
        assert_eq!(kil3_device(&auth, Some(id_a), &answer_b, &nonce), None);
        assert_eq!(kil3_device(&auth, Some(id_b), &answer_a, &nonce), None);
        assert_eq!(
            kil3_device(&auth, Some("cccccccccccccccc"), &answer_a, &nonce),
            None
        );
        assert_eq!(kil3_device(&auth, None, &[0u8; 32], &nonce), None);
    }

    #[test]
    fn bearer_matches_any_device() {
        let dir = scratch_dir("bearer-multi");
        let token_a = VECTOR_TOKEN;
        let token_b = "11".repeat(32);
        let auth = Auth::from_state(
            &dir,
            &state_with(
                Vec::new(),
                vec![
                    device(
                        &"a".repeat(16),
                        "A",
                        &to_hex(&verifier_of(&decode_hex32(token_a).unwrap())),
                    ),
                    device(
                        &"b".repeat(16),
                        "B",
                        &to_hex(&verifier_of(&decode_hex32(&token_b).unwrap())),
                    ),
                ],
            ),
        );
        assert_eq!(bearer_device(&auth, token_a), Some("a".repeat(16)));
        assert_eq!(bearer_device(&auth, &token_b), Some("b".repeat(16)));
        assert_eq!(bearer_device(&auth, &"22".repeat(32)), None);
        assert_eq!(bearer_device(&auth, "nope"), None);
    }

    #[test]
    fn revoke_removes_only_that_device_and_signals_live_connections() {
        let dir = scratch_dir("revoke");
        let second_code = "cd".repeat(32);
        let auth = Mutex::new(Auth::from_state(
            &dir,
            &state_with(vec![TEST_CODE.to_owned(), second_code.clone()], Vec::new()),
        ));
        let (token_a, id_a) = pair_with_code(TEST_CODE, "A", &auth).unwrap();
        let (token_b, id_b) = pair_with_code(&second_code, "B", &auth).unwrap();
        let mut live_a = auth.lock().unwrap().revoke_signal(&id_a);
        assert!(!*live_a.borrow_and_update());

        assert!(auth.lock().unwrap().revoke(&id_a).unwrap());
        assert!(
            *live_a.borrow_and_update(),
            "the live connection is signalled"
        );
        let mut late = auth.lock().unwrap().revoke_signal(&id_a);
        assert!(
            *late.borrow_and_update(),
            "a connection subscribed after the revoke is still cut"
        );
        let mut unknown = auth.lock().unwrap().revoke_signal("ffffffffffffffff");
        assert!(*unknown.borrow_and_update());
        assert!(bearer_device(&auth.lock().unwrap(), &token_a).is_none());
        assert_eq!(
            bearer_device(&auth.lock().unwrap(), &token_b),
            Some(id_b.clone())
        );
        assert!(!auth.lock().unwrap().revoke(&id_a).unwrap(), "already gone");
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(text.contains(&id_b));
        assert!(!text.contains(&id_a));
        assert!(!text.contains(&token_a));
        assert!(!text.contains(&token_b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_report_online_while_an_authenticated_connection_is_open() {
        let dir = scratch_dir("online");
        let auth = Mutex::new(Auth::from_state(
            &dir,
            &state_with(vec![TEST_CODE.to_owned()], Vec::new()),
        ));
        let (_token, id) = pair_with_code(TEST_CODE, "Phone", &auth).unwrap();
        assert!(!auth.lock().unwrap().info()[0].online);
        {
            let mut guard = auth.lock().unwrap();
            guard.note_connected(&id);
            assert!(guard.info()[0].online);
            guard.note_connected(&id);
        }
        assert!(
            auth.lock().unwrap().info()[0].online,
            "still one connection open"
        );
        {
            let mut guard = auth.lock().unwrap();
            guard.note_disconnected(&id);
            assert!(guard.info()[0].online);
            guard.note_disconnected(&id);
            assert!(!guard.info()[0].online);
        }
        assert!(!auth.lock().unwrap().info()[0].online);
    }

    #[test]
    fn last_seen_is_written_at_most_once_per_minute() {
        let dir = scratch_dir("last-seen");
        let id = "a".repeat(16);
        let mut auth = Auth::from_state(
            &dir,
            &state_with(Vec::new(), vec![device(&id, "A", VECTOR_VERIFIER)]),
        );
        auth.note_seen(&id);
        let first = auth.devices[0].last_seen_at;
        assert!(first > 0);
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(text.contains(&format!("device={id} 0 {first} ")));
        auth.note_seen(&id);
        assert_eq!(
            auth.devices[0].last_seen_at, first,
            "not rewritten within a minute"
        );

        auth.devices[0].last_seen_at = first.saturating_sub(LAST_SEEN_WRITE_SECS + 1);
        auth.note_seen(&id);
        let second = auth.devices[0].last_seen_at;
        assert!(second >= first, "rewritten once a minute has passed");
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(text.contains(&format!("device={id} 0 {second} ")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_saves_only_the_pairing_file_and_never_rotates_the_identity() {
        let dir = scratch_dir("save-only");
        let (state, _) = load_or_create_state(&dir, false).unwrap();
        let cert = std::fs::read(dir.join(CERT_FILE)).unwrap();
        let key = std::fs::read(dir.join(KEY_FILE)).unwrap();
        let auth = Mutex::new(Auth::from_state(&dir, &state));
        let code = state.codes[0].clone();
        let (token, id) = pair_with_code(&code, "Phone", &auth).unwrap();
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert!(text.starts_with("v=2\n"));
        assert!(text.contains(&format!("device={id} ")));
        assert!(!text.contains(&token), "no token plaintext on disk");
        assert_eq!(std::fs::read(dir.join(CERT_FILE)).unwrap(), cert);
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), key);

        auth.lock().unwrap().rename(&id, "Renamed").unwrap();
        assert_eq!(auth.lock().unwrap().devices[0].name, "Renamed");
        assert_eq!(std::fs::read(dir.join(CERT_FILE)).unwrap(), cert);
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), key);
        assert!(auth.lock().unwrap().revoke(&id).unwrap());
        assert_eq!(std::fs::read(dir.join(CERT_FILE)).unwrap(), cert);
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), key);
        let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        assert_eq!(text.lines().count(), 2, "only the header remains");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_is_sanitized_when_present() {
        if let Some(name) = mac_name() {
            assert_ne!(name, "");
            assert!(name.len() <= 32);
            assert!(
                name.chars()
                    .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
            );
        }
    }

    #[tokio::test]
    async fn a_tunnel_that_exits_on_its_own_reports_an_error() {
        let error = Arc::new(Mutex::new(None));
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap();
        let (_stop_tx, stop_rx) = watch::channel(false);
        wait_on_tunnel(child, stop_rx, Arc::clone(&error)).await;
        let message = error
            .lock()
            .unwrap()
            .clone()
            .expect("the error slot is set");
        assert!(message.contains("Cloudflare Tunnel"), "{message}");
        assert!(message.contains("exited"), "{message}");
    }

    #[tokio::test]
    async fn stopping_the_tunnel_is_not_an_error() {
        let error = Arc::new(Mutex::new(None));
        let child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .spawn()
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(wait_on_tunnel(child, stop_rx, Arc::clone(&error)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(*error.lock().unwrap(), None);
    }

    #[test]
    fn qr_mac_names_are_sanitized_and_optional() {
        assert_eq!(
            sanitize_hostname("Tims-MacBook-Pro.local\n").as_deref(),
            Some("tims-macbook-prolocal")
        );
        assert_eq!(sanitize_hostname("Tim's Mac!").as_deref(), Some("timsmac"));
        assert_eq!(sanitize_hostname("   "), None);
        assert_eq!(sanitize_hostname("..."), None);
        assert_eq!(sanitize_hostname(&"A".repeat(64)).unwrap().len(), 32);

        let base = QrBase {
            host: "192.168.1.10".to_owned(),
            port: 48231,
            lan_host: "192.168.1.10".to_owned(),
            tls_port: 48231,
            public: false,
            fingerprint: VECTOR_FP.to_owned(),
            name: Some("tims-mac".to_owned()),
        };
        let qr = build_qr(&base, TEST_CODE);
        assert_eq!(
            qr.url,
            format!(
                "kil://192.168.1.10:48231?code={TEST_CODE}&fp=sha256:{VECTOR_FP}&v=1&name=tims-mac"
            )
        );
        assert_eq!(qr.host, "192.168.1.10");
        assert_eq!(qr.port, 48231);
        let unnamed = QrBase {
            name: None,
            ..base.clone()
        };
        assert!(!build_qr(&unnamed, TEST_CODE).url.contains("name="));
        let public = QrBase {
            public: true,
            host: "kil.example.com".to_owned(),
            port: 443,
            ..base
        };
        let url = build_qr(&public, TEST_CODE).url;
        assert!(url.starts_with("kil://kil.example.com:443?"));
        assert!(url.contains("&tun=ws&lan=192.168.1.10:48231&name=tims-mac"));
    }
}
