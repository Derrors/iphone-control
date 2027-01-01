//! HTTPS for the control page opened from the local network (docs/task-control.md 7.1, item 4; D32).
//!
//! Browsers only offer WebCodecs (and some other APIs) in a secure context: HTTPS, or `localhost`. Opened at
//! `http://<LAN address>` the page can't decode H.264 or the phone's HEVC and falls back to MJPEG, and everything,
//! taps and typed text included, crosses the network in the clear. So with `--lan` the same port also speaks TLS:
//! the first byte of a connection tells (a TLS handshake starts with 0x16, an HTTP request with a letter). Plain
//! HTTP stays for `127.0.0.1`; from the network it is redirected to HTTPS.
//!
//! The certificate is the user's (`--tls-cert`, `--tls-key`: mkcert, `tailscale cert`, an internal CA), or issued by
//! a persistent local self-signed root CA kept in `<data_dir>/viewer-tls/ca.pem` (0600) and exported to `cert.pem`
//! (0644) for remote `--ca` clients and browsers to trust once. The server leaf certificate (`bundle.pem`, 0600) is
//! signed by that local root CA with a dedicated leaf keypair and dynamic SANs covering localhost, hostnames,
//! `--lan-host`, and current NIC IPv4 addresses. When `lan::Access` discovers a new local IPv4 address at runtime,
//! `Tls::accept` hot-resigns `bundle.pem` under the unchanged local root CA without restarting the viewer or changing
//! `cert.pem`.
//!
//! All `viewer-tls/` files are shared across instances on one host (docs/dev/multi-instance-plan.md 4.7) and updated
//! atomically under `viewer-tls.lock`. Legacy `key.pem` and `names.json` from older versions are read once for SAN
//! preservation during one-way upgrade and then actively removed once `ca.pem`, `bundle.pem`, and `cert.pem` are on
//! disk (D26 / B10-tls).
//!
//! Not a login: anyone who can reach the page can still use it.

use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Days the persistent local root CA is valid (~10 years)
const CA_VALID_DAYS: u64 = 3650;
/// A local root CA this close to expiry is rotated
const CA_RENEW_DAYS: u64 = 90;
const CA_CN: &str = "iphone-control viewer Root CA";
const LEAF_CN: &str = "iphone-control viewer";
/// Days a made leaf certificate is valid: under Apple's 825-day limit for TLS server certificates
const VALID_DAYS: u64 = 800;
/// A made leaf certificate this close to its end is re-signed
const RENEW_DAYS: u64 = 30;
const DAY: u64 = 24 * 60 * 60;
/// A TLS record starts with its content type; 22 is a handshake (the client's hello)
const HANDSHAKE: u8 = 0x16;
/// For the first byte and for the handshake: a connection that says nothing is dropped
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Under the data directory: the local root CA and dynamic leaf certificate made here
const DIR: &str = "viewer-tls";
const CA_BUNDLE: &str = "ca.pem";
const BUNDLE: &str = "bundle.pem";
/// Beside [`DIR`], held while the CA or leaf certificate made here is written
const LOCK: &str = "viewer-tls.lock";
/// A bundle that didn't load is tried again no sooner than this
const RELOAD_EVERY: Duration = Duration::from_secs(1);

/// `--tls`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum Mode {
    /// HTTPS with `--lan` or with a certificate of the user's
    Auto,
    On,
    Off,
}

/// `--tls`, `--tls-cert`, `--tls-key`
#[derive(Debug, Clone)]
pub struct Setting {
    pub mode: Mode,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl Setting {
    /// Whether the page speaks HTTPS
    pub fn enabled(&self, lan: bool) -> bool {
        match self.mode {
            Mode::On => true,
            Mode::Off => false,
            Mode::Auto => lan || self.cert.is_some(),
        }
    }

    /// The certificate: the user's files, or the one made here for `names`
    pub fn load(&self, data_dir: &Path, names: &[String]) -> anyhow::Result<Tls> {
        match (&self.cert, &self.key) {
            (Some(c), Some(k)) => Tls::from_files(c, k),
            (None, None) => Tls::made(data_dir, names),
            _ => bail!(ictl_l10n::tr!("--tls-cert 和 --tls-key 要一起给", "--tls-cert and --tls-key go together")),
        }
    }

    /// Like [`Self::load`], attaching `access` so the made leaf certificate hot-resigns under the persistent local
    /// root CA whenever `access` discovers a new host LAN IPv4 address at runtime (B7).
    pub(crate) fn load_for_access(&self, data_dir: &Path, access: crate::lan::Access) -> anyhow::Result<Tls> {
        match (&self.cert, &self.key) {
            (Some(c), Some(k)) => Tls::from_files(c, k),
            (None, None) => Tls::made_for_access(data_dir, access),
            _ => bail!(ictl_l10n::tr!("--tls-cert 和 --tls-key 要一起给", "--tls-cert and --tls-key go together")),
        }
    }
}

pub struct Tls {
    serving: std::sync::RwLock<Serving>,
    /// Data directory root holding `viewer-tls/` for made certificates; `None` for user-provided files
    data_dir: Option<PathBuf>,
    /// The bundle followed for a new certificate (the one made here); `None`: the user's, loaded once
    bundle: Option<PathBuf>,
    /// Optional live LAN access handle whose dynamically discovered IPv4s trigger hot leaf SAN re-signing
    access: Option<crate::lan::Access>,
    /// Coalesces concurrent hot-resign / reload attempts inside one viewer process
    refresh_lock: tokio::sync::Mutex<()>,
    /// The certificate's file (for made certs: the persistent local root CA exported to `cert.pem` for `--ca`)
    pub cert: PathBuf,
    /// Made here (issued by the local root CA): browsers warn until `cert.pem` is trusted
    pub made: bool,
}

/// What a [`Tls`] serves now
struct Serving {
    acceptor: tokio_rustls::TlsAcceptor,
    fingerprint: String,
    ca_fingerprint: Option<String>,
    names: Vec<String>,
    /// The bundle's (modified, length, inode) it was loaded from
    stamp: Option<(SystemTime, u64, u64)>,
    tried: std::time::Instant,
    /// When a hot-resign attempt failed (e.g. read-only disk), throttle subsequent retries to `RELOAD_EVERY`.
    resign_failed_at: Option<std::time::Instant>,
    /// When the leaf served here re-signs: `not_after` minus `RENEW_DAYS`
    renew_at: Option<SystemTime>,
}

/// Why a refresh replaced the leaf served
#[derive(Clone, Copy)]
enum Resigned {
    /// Hot-resigned: `access` found a new LAN IPv4 address
    Lan,
    /// Re-signed here: the leaf's remaining validity entered `RENEW_DAYS`
    Renew,
    /// Re-read: the bundle was written by another viewer
    Reload,
}

impl Tls {
    /// The user's certificate (PEM, may hold the chain after it) and key (PEM)
    pub fn from_files(cert: &Path, key: &Path) -> anyhow::Result<Self> {
        let c = std::fs::read(cert).with_context(|| cert.display().to_string())?;
        let k = std::fs::read(key).with_context(|| key.display().to_string())?;
        let (acceptor, fingerprint) = acceptor(&c, &k, cert)?;
        let serving = Serving {
            acceptor,
            fingerprint,
            ca_fingerprint: None,
            names: Vec::new(),
            stamp: None,
            tried: std::time::Instant::now(),
            resign_failed_at: None,
            renew_at: None,
        };
        Ok(Self {
            serving: std::sync::RwLock::new(serving),
            data_dir: None,
            bundle: None,
            access: None,
            refresh_lock: tokio::sync::Mutex::new(()),
            cert: cert.to_owned(),
            made: false,
        })
    }

    /// The certificate made here, made (again) when there is none, it doesn't cover all of `names`, or it ends soon
    pub fn made(data_dir: &Path, names: &[String]) -> anyhow::Result<Self> {
        Self::made_at(data_dir, names, None, std::time::Instant::now())
    }

    /// Like [`Self::made`], binding `access` so newly discovered LAN IPv4 addresses trigger hot leaf SAN re-signing
    /// under the persistent local root CA without restarting the viewer.
    pub(crate) fn made_for_access(data_dir: &Path, access: crate::lan::Access) -> anyhow::Result<Self> {
        let names = access.names();
        Self::made_at(data_dir, &names, Some(access), std::time::Instant::now())
    }

    fn made_at(
        data_dir: &Path,
        names: &[String],
        access: Option<crate::lan::Access>,
        tried: std::time::Instant,
    ) -> anyhow::Result<Self> {
        let dir = data_dir.join(DIR);
        let out = ensure_made(data_dir, names, now())?;
        let bundle = dir.join(BUNDLE);
        let (acceptor, fingerprint) = acceptor(&out.bundle_pem, &out.bundle_pem, &bundle)?;
        let serving = Serving {
            acceptor,
            fingerprint,
            ca_fingerprint: Some(out.ca_fingerprint),
            names: out.names,
            stamp: stamp(&bundle),
            tried,
            resign_failed_at: None,
            renew_at: leaf_renew_at(&out.bundle_pem),
        };
        Ok(Self {
            serving: std::sync::RwLock::new(serving),
            data_dir: Some(data_dir.to_owned()),
            bundle: Some(bundle),
            access,
            refresh_lock: tokio::sync::Mutex::new(()),
            cert: dir.join("cert.pem"),
            made: true,
        })
    }

    /// SHA-256 of the leaf certificate served now, as browsers show it (`AB:CD:…`)
    pub fn fingerprint(&self) -> String {
        self.serving.read().unwrap_or_else(|p| p.into_inner()).fingerprint.clone()
    }

    /// SHA-256 of the persistent local root CA (`cert.pem`), `None` for user-provided certificates
    pub fn ca_fingerprint(&self) -> Option<String> {
        self.serving.read().unwrap_or_else(|p| p.into_inner()).ca_fingerprint.clone()
    }

    /// Refreshes the served leaf certificate: hot-resigns under the local root CA when `access` discovered a new
    /// local IPv4 address not yet in the served leaf's SANs, or reloads `bundle.pem` written by another viewer.
    /// Offloads blocking filesystem/crypto work to a blocking thread so async workers never stall.
    async fn reload(&self, local_ip: Option<IpAddr>) {
        self.reload_at(std::time::Instant::now(), local_ip).await;
    }

    async fn reload_at(&self, at: std::time::Instant, local_ip: Option<IpAddr>) {
        let (Some(data_dir), Some(bundle)) = (self.data_dir.clone(), self.bundle.clone()) else { return };
        let live_names = self.access.as_ref().map(|a| a.names_for_tls(local_ip));
        let should_run = |s: &Serving| -> (bool, bool) {
            let missing_name = live_names.as_ref().is_some_and(|ns| ns.iter().any(|n| !s.names.contains(n)));
            let throttled =
                s.resign_failed_at.is_some_and(|failed_at| at.saturating_duration_since(failed_at) < RELOAD_EVERY);
            let renewal_due = !throttled && s.renew_at.is_some_and(|due| SystemTime::now() >= due);
            let want_resign = missing_name && !throttled;
            let want_reload = renewal_due || (!missing_name && at.saturating_duration_since(s.tried) >= RELOAD_EVERY);
            (want_resign, want_reload)
        };
        {
            let s = self.serving.read().unwrap_or_else(|p| p.into_inner());
            let (want_resign, want_reload) = should_run(&s);
            if !want_resign && !want_reload {
                return;
            }
        }
        let _single_flight = self.refresh_lock.lock().await;
        let (want_resign, prev_stamp, renewal_due, serving_names) = {
            let s = self.serving.read().unwrap_or_else(|p| p.into_inner());
            let (want_resign, want_reload) = should_run(&s);
            if !want_resign && !want_reload {
                return;
            }
            let renewal_due = s.renew_at.is_some_and(|due| SystemTime::now() >= due);
            (want_resign, s.stamp, renewal_due, s.names.clone())
        };
        let bundle_for_log = bundle.clone();
        let loaded = if want_resign {
            let wanted = live_names.unwrap_or_default();
            tokio::task::spawn_blocking(move || {
                let out = ensure_made(&data_dir, &wanted, now())?;
                let (acc, fp) = acceptor(&out.bundle_pem, &out.bundle_pem, &bundle)?;
                Ok::<_, anyhow::Error>(Some((
                    acc,
                    fp,
                    Some(out.ca_fingerprint),
                    out.names,
                    stamp(&bundle),
                    Resigned::Lan,
                    leaf_renew_at(&out.bundle_pem),
                )))
            })
            .await
        } else {
            let live = live_names.clone();
            tokio::task::spawn_blocking(move || {
                let now_stamp = stamp(&bundle);
                if now_stamp == prev_stamp {
                    let pem = std::fs::read(&bundle).ok();
                    // Stamp unchanged: skip unless the made leaf entered its renewal window.
                    if pem.as_deref().is_none_or(|p| leaf_renew_at(p).is_none_or(|due| SystemTime::now() < due)) {
                        return Ok(None);
                    }
                    let out = ensure_made(&data_dir, &live.unwrap_or(serving_names), now())?;
                    let (acc, fp) = acceptor(&out.bundle_pem, &out.bundle_pem, &bundle)?;
                    return Ok(Some((
                        acc,
                        fp,
                        Some(out.ca_fingerprint),
                        out.names,
                        stamp(&bundle),
                        Resigned::Renew,
                        leaf_renew_at(&out.bundle_pem),
                    )));
                }
                let pem = std::fs::read(&bundle).map_err(anyhow::Error::from)?;
                let parsed = Bundle::parse(&pem);
                let (acc, fp) = acceptor(&pem, &pem, &bundle)?;
                let (ca_fp, names) = match parsed {
                    Some(b) => ((!b.made.ca_fingerprint.is_empty()).then_some(b.made.ca_fingerprint), b.made.names),
                    None => (None, Vec::new()),
                };
                Ok::<_, anyhow::Error>(Some((acc, fp, ca_fp, names, now_stamp, Resigned::Reload, leaf_renew_at(&pem))))
            })
            .await
        };
        let mut s = self.serving.write().unwrap_or_else(|p| p.into_inner());
        s.tried = at;
        match loaded {
            Ok(Ok(Some((acceptor, fingerprint, ca_fp, names, now_stamp, replaced, renew_at)))) => {
                if fingerprint != s.fingerprint {
                    match replaced {
                        Resigned::Lan => {
                            tracing::info!(
                                "{}",
                                ictl_l10n::log_trf!(
                                    "检测到新局域网地址，已用本机根 CA 热重签控制台叶子证书（SHA-256 指纹 {fingerprint}，根 CA 未变）",
                                    "Detected new LAN address; hot-resigned viewer leaf certificate under local root CA (SHA-256 fingerprint {fingerprint}, root CA unchanged)"
                                )
                            );
                        }
                        Resigned::Renew => {
                            tracing::info!(
                                "{}",
                                ictl_l10n::log_trf!(
                                    "控制台叶子证书快到期，已用本机根 CA 重新签发（SHA-256 指纹 {fingerprint}，根 CA 未变）",
                                    "The viewer's leaf certificate is near expiry; re-signed it under the local root CA (SHA-256 fingerprint {fingerprint}, root CA unchanged)"
                                )
                            );
                        }
                        Resigned::Reload => {
                            tracing::info!(
                                "{}",
                                ictl_l10n::log_trf!(
                                    "控制台证书换了（别的控制台写的），SHA-256 指纹 {fingerprint}",
                                    "The viewer's certificate changed (written by another viewer), SHA-256 fingerprint {fingerprint}"
                                )
                            );
                        }
                    }
                }
                s.acceptor = acceptor;
                s.fingerprint = fingerprint;
                if ca_fp.is_some() {
                    s.ca_fingerprint = ca_fp;
                }
                if !names.is_empty() {
                    s.names = names;
                }
                s.stamp = now_stamp;
                s.renew_at = renew_at;
                s.resign_failed_at = None;
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => {
                if want_resign || renewal_due {
                    s.resign_failed_at = Some(at);
                }
                tracing::warn!("{}: {e}", bundle_for_log.display());
            }
            Err(e) => {
                if want_resign || renewal_due {
                    s.resign_failed_at = Some(at);
                }
                tracing::warn!("TLS bundle reload task failed: {e}");
            }
        }
    }

    /// The connection as it comes: TLS when it starts with a handshake, plain HTTP otherwise
    pub async fn accept(&self, tcp: TcpStream) -> io::Result<Conn> {
        let timed_out = |_| io::Error::from(io::ErrorKind::TimedOut);
        let mut first = [0u8; 1];
        let n = tokio::time::timeout(HANDSHAKE_TIMEOUT, tcp.peek(&mut first)).await.map_err(timed_out)??;
        if n == 0 || first[0] != HANDSHAKE {
            return Ok(Conn::Plain(tcp));
        }
        let local_ip = tcp.local_addr().ok().map(|a| a.ip());
        self.reload(local_ip).await;
        let acceptor = self.serving.read().unwrap_or_else(|p| p.into_inner()).acceptor.clone();
        let s = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await.map_err(timed_out)??;
        Ok(Conn::Tls(Box::new(s)))
    }
}

/// A TLS acceptor for the certificate (chain) in `cert_pem` and the key in `key_pem` (the same bundle may hold both),
/// with the certificate's fingerprint
fn acceptor(cert_pem: &[u8], key_pem: &[u8], path: &Path) -> anyhow::Result<(tokio_rustls::TlsAcceptor, String)> {
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{}: {e:?}", path.display()))?;
    let Some(first) = certs.first() else {
        bail!(ictl_l10n::trf!("{} 里没有证书", "No certificate in {}", path.display()));
    };
    let fingerprint = fingerprint(first);
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| anyhow::anyhow!("key: {e:?}"))?;
    let provider = ring_provider();
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .with_context(|| {
            ictl_l10n::trf!("证书和私钥对不上（{}）", "The certificate and key don't match ({})", path.display())
        })?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((tokio_rustls::TlsAcceptor::from(Arc::new(cfg)), fingerprint))
}

fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    // rustls 0.23.48+ deprecated ring::default_provider (no PQ support); intentionally kept per Cargo.toml.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

fn stamp(p: &Path) -> Option<(SystemTime, u64, u64)> {
    let f = std::fs::File::open(p).ok()?;
    let m = f.metadata().ok()?;
    Some((m.modified().ok()?, m.len(), ictl_fs::unixfs::open_file_id(&f).ok()?.1))
}

/// When the made leaf in `pem` re-signs: its `not_after` minus `RENEW_DAYS`
fn leaf_renew_at(pem: &[u8]) -> Option<SystemTime> {
    let not_after = Bundle::parse(pem)?.made.not_after;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(not_after.saturating_sub(RENEW_DAYS * DAY)))
}

/// The fingerprint of the leaf certificate served here, if there is one (for `service status`)
pub fn made_fingerprint(data_dir: &Path) -> Option<String> {
    let dir = data_dir.join(DIR);
    let pem = std::fs::read(dir.join(BUNDLE)).or_else(|_| std::fs::read(dir.join("cert.pem"))).ok()?;
    let first = CertificateDer::pem_slice_iter(&pem).next()?.ok()?;
    Some(fingerprint(&first))
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_serial_bytes() -> anyhow::Result<[u8; 16]> {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("CSPRNG failed generating X.509 serial number"))?;
    // Clear MSB so X.509 ASN.1 INTEGER is strictly positive, and set LSB so it is never zero.
    bytes[0] &= 0x7f;
    bytes[15] |= 0x01;
    Ok(bytes)
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.is_ascii() || (s.len() & 1) != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn extract_pem_sections(text: &str, kind: &str) -> Vec<Vec<u8>> {
    let (begin, end) = (format!("-----BEGIN {kind}-----"), format!("-----END {kind}-----"));
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&begin) {
        let after_begin = &rest[start..];
        let Some(end_pos) = after_begin.find(&end) else { break };
        let stop = end_pos + end.len();
        out.push(format!("{}\n", &after_begin[..stop]).into_bytes());
        rest = &after_begin[stop..];
    }
    out
}

fn extract_pem_section(text: &str, kind: &str) -> Option<Vec<u8>> {
    extract_pem_sections(text, kind).into_iter().next()
}

/// Header metadata for the persistent local root CA (`ca.pem`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct CaMeta {
    not_before: u64,
    not_after: u64,
    serial_hex: String,
    cn: String,
}

const CA_LINE: &str = "iphone-control viewer ca: ";

struct CaBundle {
    meta: CaMeta,
    cert: Vec<u8>,
    key: Vec<u8>,
    fingerprint: String,
}

impl CaBundle {
    fn render(&self) -> anyhow::Result<Vec<u8>> {
        let mut out = format!("{CA_LINE}{}\n", serde_json::to_string(&self.meta)?).into_bytes();
        out.extend_from_slice(&self.cert);
        out.extend_from_slice(&self.key);
        Ok(out)
    }

    fn parse(pem: &[u8], path: &Path) -> Option<Self> {
        let text = std::str::from_utf8(pem).ok()?;
        let meta: CaMeta = serde_json::from_str(text.lines().next()?.strip_prefix(CA_LINE)?).ok()?;
        decode_hex(&meta.serial_hex)?;
        let cert = extract_pem_section(text, "CERTIFICATE")?;
        let key = extract_pem_section(text, "PRIVATE KEY")?;
        // Verify the CA keypair parses for rcgen signing and matches the stored CA certificate cryptographically.
        let key_str = std::str::from_utf8(&key).ok()?;
        rcgen::KeyPair::from_pem(key_str).ok()?;
        let (_, fp) = acceptor(&cert, &key, path).ok()?;
        Some(Self { meta, cert, key, fingerprint: fp })
    }

    fn is_valid(&self, now: u64) -> bool {
        self.meta.not_after > now + CA_RENEW_DAYS * DAY
    }
}

fn ca_cert_params(meta: &CaMeta) -> anyhow::Result<rcgen::CertificateParams> {
    let mut p = rcgen::CertificateParams::new(Vec::<String>::new())?;
    let (y, m, d) = ymd(meta.not_before);
    p.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = ymd(meta.not_after);
    p.not_after = rcgen::date_time_ymd(y, m, d);
    p.distinguished_name = rcgen::DistinguishedName::new();
    p.distinguished_name.push(rcgen::DnType::CommonName, meta.cn.as_str());
    p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    p.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
    let serial_bytes = decode_hex(&meta.serial_hex).ok_or_else(|| anyhow::anyhow!("invalid CA serial hex"))?;
    p.serial_number = Some(rcgen::SerialNumber::from_slice(&serial_bytes));
    Ok(p)
}

/// Loads or creates the persistent local root CA (`viewer-tls/ca.pem`, mode 0600). Caller must hold `viewer-tls.lock`.
fn ensure_ca(dir: &Path, now: u64) -> anyhow::Result<CaBundle> {
    let ca_f = dir.join(CA_BUNDLE);
    // A read error keeps the existing CA, so a transient disk failure can't swap the root.
    let existing = match std::fs::read(&ca_f) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(anyhow::Error::new(e)).with_context(|| {
                ictl_l10n::trf!(
                    "读不了本机根 CA {}，这次不重建，以免换掉已有的根",
                    "The local root CA {} cannot be read; keeping it rather than replacing it",
                    ca_f.display()
                )
            });
        }
    };
    if let Some(ca) = existing.as_deref().and_then(|b| CaBundle::parse(b, &ca_f)).filter(|ca| ca.is_valid(now)) {
        return Ok(ca);
    }
    let serial_bytes = random_serial_bytes()?;
    let meta = CaMeta {
        not_before: now.saturating_sub(DAY),
        not_after: now + CA_VALID_DAYS * DAY,
        serial_hex: encode_hex(&serial_bytes),
        cn: CA_CN.to_owned(),
    };
    let params = ca_cert_params(&meta)?;
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    let fp = fingerprint(cert.der());
    let ca = CaBundle {
        meta,
        cert: cert.pem().replace("\r\n", "\n").into_bytes(),
        key: key.serialize_pem().replace("\r\n", "\n").into_bytes(),
        fingerprint: fp,
    };
    let rendered = ca.render()?;
    ictl_fs::write_atomic_path_existing(&ca_f, &rendered, 0o600)?;
    Ok(ca)
}

/// What a made leaf certificate covers: header of `bundle.pem`
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Made {
    names: Vec<String>,
    not_after: u64,
    /// SHA-256 fingerprint of the local root CA that signed this leaf (`""` in legacy single-leaf bundles)
    #[serde(default)]
    ca_fingerprint: String,
    /// Hex-encoded 128-bit cryptographic random leaf serial number (prevents same-second `(issuer, serial)` reuse)
    #[serde(default)]
    serial_hex: String,
}

/// The bundle's header line that holds [`Made`] (text outside a PEM block is left alone by readers)
const MADE_LINE: &str = "iphone-control viewer certificate: ";

/// A leaf bundle: what it covers, its `[leaf_cert, ca_cert]` PEM chain, and its leaf private key (PEM)
struct Bundle {
    made: Made,
    cert: Vec<u8>,
    ca_cert: Option<Vec<u8>>,
    key: Vec<u8>,
}

impl Bundle {
    fn render(&self) -> anyhow::Result<Vec<u8>> {
        let mut out = format!("{MADE_LINE}{}\n", serde_json::to_string(&self.made)?).into_bytes();
        out.extend_from_slice(&self.cert);
        if let Some(ca) = &self.ca_cert {
            out.extend_from_slice(ca);
        }
        out.extend_from_slice(&self.key);
        Ok(out)
    }

    fn parse(pem: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(pem).ok()?;
        let made = serde_json::from_str(text.lines().next()?.strip_prefix(MADE_LINE)?).ok()?;
        let certs = extract_pem_sections(text, "CERTIFICATE");
        let cert = certs.first()?.clone();
        let ca_cert = match certs.len() {
            1 => None,
            2 => Some(certs[1].clone()),
            _ => return None,
        };
        Some(Self { made, cert, ca_cert, key: extract_pem_section(text, "PRIVATE KEY")? })
    }

    fn covers(&self, names: &[String], ca: &CaBundle, now: u64) -> bool {
        !ca.fingerprint.is_empty()
            && self.made.ca_fingerprint == ca.fingerprint
            && self.ca_cert.as_deref() == Some(ca.cert.as_slice())
            && names.iter().all(|n| self.made.names.contains(n))
            && self.made.not_after > now + RENEW_DAYS * DAY
    }
}

struct MadeOutput {
    bundle_pem: Vec<u8>,
    names: Vec<String>,
    ca_fingerprint: String,
}

/// Ensures the persistent local root CA (`ca.pem`), a CA-signed leaf certificate chain (`bundle.pem`) covering `names`,
/// and the exported root CA certificate (`cert.pem` for `--ca`) are atomically persisted under `viewer-tls.lock`, and
/// removes any legacy `key.pem` / `names.json` files (B7 + B10-tls).
fn ensure_made(data_dir: &Path, names: &[String], now: u64) -> anyhow::Result<MadeOutput> {
    let dir = data_dir.join(DIR);
    ictl_fs::ensure_private_dir(&dir)?;
    // waited for: a certificate is made in milliseconds
    let _lock = ictl_fs::FileLock::lock_exclusive(&data_dir.join(LOCK))?;
    let ca = ensure_ca(&dir, now)?;
    let bundle_f = dir.join(BUNDLE);
    let current = std::fs::read(&bundle_f)
        .ok()
        .and_then(|b| Bundle::parse(&b))
        .filter(|b| acceptor(&b.cert, &b.key, &bundle_f).is_ok());
    if let Some(b) = &current
        && b.covers(names, &ca, now)
        && let Ok(pem) = b.render()
        && acceptor(&pem, &pem, &bundle_f).is_ok()
    {
        export_ca_and_cleanup_legacy(&dir, &ca)?;
        return Ok(MadeOutput { bundle_pem: pem, names: b.made.names.clone(), ca_fingerprint: ca.fingerprint });
    }
    // Preserve previously covered names across SAN growth and one-way upgrade from legacy `names.json` / old bundles.
    let mut all: Vec<String> =
        current.as_ref().map(|b| b.made.names.clone()).or_else(|| legacy_names(&dir)).unwrap_or_default();
    for n in names {
        if !all.contains(n) {
            all.push(n.clone());
        }
    }
    let not_after = now + VALID_DAYS * DAY;
    let prev_serial_hex = current.as_ref().map(|b| b.made.serial_hex.as_str()).unwrap_or("");
    let mut serial_bytes = random_serial_bytes()?;
    while encode_hex(&serial_bytes) == prev_serial_hex {
        serial_bytes = random_serial_bytes()?;
    }
    let serial_hex = encode_hex(&serial_bytes);
    let mut p = rcgen::CertificateParams::new(all.clone())?;
    let (y, m, d) = ymd(now.saturating_sub(DAY));
    p.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = ymd(not_after);
    p.not_after = rcgen::date_time_ymd(y, m, d);
    p.distinguished_name = rcgen::DistinguishedName::new();
    p.distinguished_name.push(rcgen::DnType::CommonName, LEAF_CN);
    p.is_ca = rcgen::IsCa::ExplicitNoCa;
    p.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    // 128-bit cryptographic random serial so even same-second dynamic SAN re-signs never collide in Firefox/NSS.
    p.serial_number = Some(rcgen::SerialNumber::from_slice(&serial_bytes));
    // Reuse an existing CA-signed leaf keypair across SAN updates; never reuse legacy `key.pem` or the CA's key.
    let kept_leaf = current
        .as_ref()
        .filter(|b| !b.made.ca_fingerprint.is_empty())
        .and_then(|b| rcgen::KeyPair::from_pem(std::str::from_utf8(&b.key).ok()?).ok());
    let leaf_key = match kept_leaf {
        Some(k) => k,
        None => rcgen::KeyPair::generate()?,
    };
    let ca_params = ca_cert_params(&ca.meta)?;
    let ca_key = rcgen::KeyPair::from_pem(std::str::from_utf8(&ca.key)?)?;
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
    let cert = p.signed_by(&leaf_key, &issuer)?;
    let b = Bundle {
        made: Made { names: all.clone(), not_after, ca_fingerprint: ca.fingerprint.clone(), serial_hex },
        // rcgen ends lines with CRLF on Windows, which `parse` of what was rendered doesn't give back
        cert: cert.pem().replace("\r\n", "\n").into_bytes(),
        ca_cert: Some(ca.cert.clone()),
        key: leaf_key.serialize_pem().replace("\r\n", "\n").into_bytes(),
    };
    let pem = b.render()?;
    ictl_fs::write_atomic_path_existing(&bundle_f, &pem, 0o600)?;
    export_ca_and_cleanup_legacy(&dir, &ca)?;
    Ok(MadeOutput { bundle_pem: pem, names: all, ca_fingerprint: ca.fingerprint })
}

/// Exports the persistent local root CA to `cert.pem` (0644, for remote `--ca` and browsers) and actively deletes
/// legacy `key.pem` and `names.json` once `ca.pem`, `bundle.pem`, and `cert.pem` are safely persisted (B10-tls / D26).
/// Caller must hold `viewer-tls.lock`.
fn export_ca_and_cleanup_legacy(dir: &Path, ca: &CaBundle) -> anyhow::Result<()> {
    let cert_f = dir.join("cert.pem");
    if std::fs::read(&cert_f).ok().as_deref() != Some(&ca.cert[..]) {
        ictl_fs::write_atomic_path_existing(&cert_f, &ca.cert, 0o644)?;
    }
    for legacy_file in ["key.pem", "names.json"] {
        ictl_fs::remove(dir, legacy_file)?;
    }
    Ok(())
}

/// Reads previously covered hostnames/IPs from a legacy `names.json` during one-way upgrade migration.
fn legacy_names(dir: &Path) -> Option<Vec<String>> {
    let made: Made = serde_json::from_slice(&ictl_fs::read_no_follow(&dir.join("names.json")).ok()?).ok()?;
    Some(made.names)
}

/// Year, month, day of a Unix time (UTC)
fn ymd(secs: u64) -> (i32, u8, u8) {
    use chrono::Datelike;
    let t = chrono::DateTime::from_timestamp(secs as i64, 0).unwrap_or_default();
    (t.year(), t.month() as u8, t.day() as u8)
}

/// A connection to the page: plain HTTP or HTTPS
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl Conn {
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Tls(s) => s.get_ref().0,
        }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }
}

impl AsyncRead for Conn {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(s) => s.is_write_vectored(),
            Self::Tls(s) => s.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A key written over an old one is all new and only this user's, whatever the umask, and nothing is left beside it
    #[test]
    fn a_key_replaces_the_old_one_whole_and_private() {
        use ictl_fs::unixfs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.pem");
        std::fs::write(&key, "old").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        ictl_fs::write_atomic_path_existing(&key, b"new", 0o600).unwrap();
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "new");
        assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["key.pem"]);
    }

    fn self_signed_pem(sans: &[&str]) -> (Vec<u8>, Vec<u8>) {
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(names(sans)).unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem().replace("\r\n", "\n").into_bytes(), key.serialize_pem().replace("\r\n", "\n").into_bytes())
    }

    fn tls_connector_for_ca(ca_pem: &[u8]) -> tokio_rustls::TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::pem_slice_iter(ca_pem).next().unwrap().unwrap()).unwrap();
        let cfg = rustls::ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
    }

    /// Extracts raw DER bytes of the BasicConstraints extension value (OID 2.5.29.19) if present.
    fn basic_constraints_ext_bytes(der: &[u8]) -> Option<&[u8]> {
        // OID 2.5.29.19 = 06 03 55 1d 13
        let oid = [0x06, 0x03, 0x55, 0x1d, 0x13];
        let pos = der.windows(oid.len()).position(|w| w == oid)?;
        let rest = &der[pos + oid.len()..];
        // Skip optional critical BOOLEAN (01 01 ff), then expect OCTET STRING (04 <len> <val>).
        let oct = if rest.starts_with(&[0x01, 0x01, 0xff]) { &rest[3..] } else { rest };
        if oct.first() != Some(&0x04) {
            return None;
        }
        let len = *oct.get(1)? as usize;
        oct.get(2..2 + len)
    }

    #[test]
    fn the_made_certificate_is_kept_and_grows_with_new_names() {
        use ictl_fs::unixfs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIR);
        let a = Tls::made(tmp.path(), &names(&["localhost", "127.0.0.1"])).unwrap();
        assert!(a.made);
        assert_eq!(a.fingerprint().len(), 32 * 3 - 1);
        let ca_fp_a = a.ca_fingerprint().expect("made cert must have a local root CA fingerprint");
        assert_ne!(ca_fp_a, a.fingerprint(), "served leaf certificate must be distinct from local root CA");
        let ca_cert_a = std::fs::read(dir.join("cert.pem")).unwrap();
        let ca_bundle_a = std::fs::read(dir.join(CA_BUNDLE)).unwrap();
        let bundle_raw_a = std::fs::read(dir.join(BUNDLE)).unwrap();
        let leaf_bundle_a = Bundle::parse(&bundle_raw_a).unwrap();
        assert!(!dir.join("key.pem").exists(), "B10-tls: must not write legacy key.pem");
        assert!(!dir.join("names.json").exists(), "B10-tls: must not write legacy names.json");

        // Verify X.509 extensions: cert.pem is CA:TRUE without ServerAuth EKU; leaf is ExplicitNoCa (CA:FALSE) with
        // ServerAuth EKU; bundle.pem carries the full [leaf_cert, ca_cert] chain.
        let ca_der = CertificateDer::pem_slice_iter(&ca_cert_a).next().unwrap().unwrap();
        let bundle_ders: Vec<_> = CertificateDer::pem_slice_iter(&bundle_raw_a).collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(bundle_ders.len(), 2, "bundle.pem must contain [leaf_cert, ca_cert] chain");
        assert_eq!(bundle_ders[1].as_ref(), ca_der.as_ref(), "second cert in bundle.pem must be the local root CA");
        let server_auth_oid = [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
        let ca_bc = basic_constraints_ext_bytes(ca_der.as_ref()).expect("root CA must carry BasicConstraints");
        assert!(ca_bc.windows(3).any(|w| w == [0x01, 0x01, 0xff]), "root CA BasicConstraints must have CA:TRUE");
        assert!(
            !ca_der.as_ref().windows(server_auth_oid.len()).any(|w| w == server_auth_oid),
            "root CA must NOT carry ServerAuth EKU"
        );
        let leaf_bc =
            basic_constraints_ext_bytes(bundle_ders[0].as_ref()).expect("leaf must carry explicit BasicConstraints");
        assert_eq!(leaf_bc, [0x30, 0x00], "leaf BasicConstraints must be ExplicitNoCa (empty SEQUENCE => CA:FALSE)");
        assert!(
            bundle_ders[0].as_ref().windows(server_auth_oid.len()).any(|w| w == server_auth_oid),
            "leaf must carry ServerAuth EKU"
        );

        let b = Tls::made(tmp.path(), &names(&["127.0.0.1"])).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint(), "covered: the same leaf certificate");
        assert_eq!(b.ca_fingerprint().as_deref(), Some(ca_fp_a.as_str()));

        let c = Tls::made(tmp.path(), &names(&["localhost", "192.168.1.9"])).unwrap();
        assert_ne!(a.fingerprint(), c.fingerprint(), "a new address: a new leaf certificate");
        assert_eq!(
            c.ca_fingerprint().as_deref(),
            Some(ca_fp_a.as_str()),
            "root CA must stay unchanged across SAN updates"
        );
        assert_eq!(
            std::fs::read(dir.join("cert.pem")).unwrap(),
            ca_cert_a,
            "exported root CA cert.pem must stay identical"
        );
        assert_eq!(std::fs::read(dir.join(CA_BUNDLE)).unwrap(), ca_bundle_a, "ca.pem must stay identical");
        let leaf_bundle_c = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        assert_eq!(
            leaf_bundle_c.key, leaf_bundle_a.key,
            "CA-signed leaf keeps its dedicated keypair across SAN growth"
        );
        assert_eq!(leaf_bundle_c.made.serial_hex.len(), 32, "leaf serial must be 128-bit hex");
        assert_ne!(
            leaf_bundle_c.made.serial_hex, leaf_bundle_a.made.serial_hex,
            "leaf serial must be freshly randomized on re-sign"
        );
        assert_eq!(
            leaf_bundle_c.made.names,
            names(&["localhost", "127.0.0.1", "192.168.1.9"]),
            "keeping the old names"
        );
        assert_eq!(made_fingerprint(tmp.path()), Some(c.fingerprint()));
        for (f, want) in [(CA_BUNDLE, 0o600), (BUNDLE, 0o600), ("cert.pem", 0o644)] {
            let mode = std::fs::metadata(dir.join(f)).unwrap().permissions().mode();
            assert!(mode & 0o777 == want || cfg!(windows), "{f}");
        }

        // Two consecutive SAN additions within the EXACT SAME SECOND must produce distinct 128-bit serial numbers
        // while keeping the local root CA (`cert.pem`) completely unchanged.
        let same_sec = now();
        let r1 = ensure_made(tmp.path(), &names(&["localhost", "192.168.50.88"]), same_sec).unwrap();
        let b1 = Bundle::parse(&r1.bundle_pem).unwrap();
        let r2 = ensure_made(tmp.path(), &names(&["localhost", "192.168.50.89"]), same_sec).unwrap();
        let b2 = Bundle::parse(&r2.bundle_pem).unwrap();
        assert_ne!(b1.made.serial_hex, b2.made.serial_hex, "same-second re-signs must never reuse serial numbers");
        assert_ne!(b1.cert, b2.cert);
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), ca_cert_a, "root CA must stay identical");

        // Leaf renewal boundary (`RENEW_DAYS`): test directly against the currently active on-disk bundle `b2`.
        let b2_fp = fingerprint(&CertificateDer::pem_slice_iter(&r2.bundle_pem).next().unwrap().unwrap());
        let stay = ensure_made(tmp.path(), &names(&["localhost"]), b2.made.not_after - RENEW_DAYS * DAY - 1).unwrap();
        let stay_bundle = Bundle::parse(&stay.bundle_pem).unwrap();
        assert_eq!(
            fingerprint(&CertificateDer::pem_slice_iter(&stay.bundle_pem).next().unwrap().unwrap()),
            b2_fp,
            "leaf must NOT be re-signed 1 second before the RENEW_DAYS window"
        );
        assert_eq!(stay_bundle.made.serial_hex, b2.made.serial_hex);

        let renewed = ensure_made(tmp.path(), &names(&["localhost"]), b2.made.not_after - RENEW_DAYS * DAY).unwrap();
        let renewed_bundle = Bundle::parse(&renewed.bundle_pem).unwrap();
        assert_ne!(
            fingerprint(&CertificateDer::pem_slice_iter(&renewed.bundle_pem).next().unwrap().unwrap()),
            b2_fp,
            "leaf must be re-signed once entering the RENEW_DAYS window"
        );
        assert_ne!(renewed_bundle.made.serial_hex, b2.made.serial_hex, "renewed leaf must receive a fresh serial");
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), ca_cert_a, "leaf renewal must keep root CA cert.pem");

        // Root CA renewal boundary (`CA_RENEW_DAYS`): stays unchanged 1 second outside the window, and rotates
        // `ca.pem`, updates exported `cert.pem`, and re-signs `bundle.pem` under the new CA at the boundary.
        let ca_cur = CaBundle::parse(&std::fs::read(dir.join(CA_BUNDLE)).unwrap(), &dir.join(CA_BUNDLE)).unwrap();
        let before_ca_renew = ca_cur.meta.not_after - CA_RENEW_DAYS * DAY - 1;
        let ca_kept = ensure_made(tmp.path(), &names(&["localhost"]), before_ca_renew).unwrap();
        assert_eq!(ca_kept.ca_fingerprint, ca_cur.fingerprint, "root CA must stay unchanged before CA_RENEW_DAYS");
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), ca_cert_a);

        let at_ca_renew = ca_cur.meta.not_after - CA_RENEW_DAYS * DAY;
        let ca_rotated = ensure_made(tmp.path(), &names(&["localhost"]), at_ca_renew).unwrap();
        assert_ne!(
            ca_rotated.ca_fingerprint, ca_cur.fingerprint,
            "root CA must rotate once entering CA_RENEW_DAYS window"
        );
        let new_ca_pem = std::fs::read(dir.join("cert.pem")).unwrap();
        assert_ne!(new_ca_pem, ca_cert_a, "exported cert.pem must update to the rotated root CA");
        let new_ca_bundle =
            CaBundle::parse(&std::fs::read(dir.join(CA_BUNDLE)).unwrap(), &dir.join(CA_BUNDLE)).unwrap();
        assert_eq!(new_ca_bundle.fingerprint, ca_rotated.ca_fingerprint);
        assert_ne!(new_ca_bundle.meta.serial_hex, ca_cur.meta.serial_hex);
        let rot_leaf_bundle = Bundle::parse(&ca_rotated.bundle_pem).unwrap();
        assert_eq!(rot_leaf_bundle.made.ca_fingerprint, ca_rotated.ca_fingerprint);
        assert_eq!(rot_leaf_bundle.ca_cert.as_deref(), Some(new_ca_pem.as_slice()));
        assert!(acceptor(&ca_rotated.bundle_pem, &ca_rotated.bundle_pem, &dir.join(BUNDLE)).is_ok());
        use rustls::client::danger::ServerCertVerifier as _;
        let rot_chain: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(&ca_rotated.bundle_pem).map(Result::unwrap).collect();
        assert_eq!(rot_chain.len(), 2);
        let new_ca_der = CertificateDer::pem_slice_iter(&new_ca_pem).next().unwrap().unwrap();
        assert_eq!(rot_chain[1].as_ref(), new_ca_der.as_ref(), "bundle chain must carry the rotated root CA");
        let mut new_roots = rustls::RootCertStore::empty();
        new_roots.add(new_ca_der).unwrap();
        let new_verifier =
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(new_roots), ring_provider())
                .build()
                .unwrap();
        let check_time = rustls::pki_types::UnixTime::since_unix_epoch(Duration::from_secs(at_ca_renew));
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        new_verifier
            .verify_server_cert(&rot_chain[0], &rot_chain[1..], &server_name, &[], check_time)
            .expect("re-signed leaf must cryptographically verify against the rotated root CA");
        let mut old_roots = rustls::RootCertStore::empty();
        old_roots.add(ca_der).unwrap();
        let old_verifier =
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(old_roots), ring_provider())
                .build()
                .unwrap();
        assert!(
            old_verifier.verify_server_cert(&rot_chain[0], &rot_chain[1..], &server_name, &[], check_time).is_err(),
            "re-signed leaf must NOT verify against the expired old root CA"
        );
    }

    /// Upgrading from an older version's three-file layout (or a halfway-written legacy layout) creates a clean
    /// persistent local root CA + CA-signed leaf bundle, preserves legacy names, removes `key.pem`/`names.json`, and
    /// leaves no `.tmp` files behind.
    #[test]
    fn an_older_versions_pair_is_taken_over_or_made_again() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIR);
        std::fs::create_dir_all(&dir).unwrap();

        // Simulate legacy 3-file directory (`cert.pem` + `key.pem` + `names.json`, no `ca.pem` or `bundle.pem`).
        let (legacy_cert, legacy_key) = self_signed_pem(&["localhost", "legacy.local"]);
        let legacy_meta = Made {
            names: names(&["localhost", "legacy.local"]),
            not_after: now() + VALID_DAYS * DAY,
            ca_fingerprint: String::new(),
            serial_hex: String::new(),
        };
        std::fs::write(dir.join("cert.pem"), &legacy_cert).unwrap();
        std::fs::write(dir.join("key.pem"), &legacy_key).unwrap();
        std::fs::write(dir.join("names.json"), serde_json::to_vec_pretty(&legacy_meta).unwrap()).unwrap();

        let upgraded = Tls::made(tmp.path(), &names(&["localhost"])).unwrap();
        assert!(dir.join(CA_BUNDLE).is_file());
        assert!(dir.join(BUNDLE).is_file());
        assert!(dir.join("cert.pem").is_file());
        assert!(!dir.join("key.pem").exists(), "legacy key.pem must be deleted after upgrade");
        assert!(!dir.join("names.json").exists(), "legacy names.json must be deleted after upgrade");
        assert_ne!(std::fs::read(dir.join("cert.pem")).unwrap(), legacy_cert, "cert.pem must now be the new root CA");
        let parsed = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        assert!(parsed.made.names.contains(&"legacy.local".to_owned()), "upgrade must preserve legacy SAN names");
        assert_eq!(Some(parsed.made.ca_fingerprint), upgraded.ca_fingerprint());

        // Corrupting `bundle.pem` re-signs a fresh leaf under the EXISTING root CA (never falling back to legacy).
        let ca_bytes = std::fs::read(dir.join("cert.pem")).unwrap();
        std::fs::write(dir.join(BUNDLE), b"corrupted").unwrap();
        let recovered = Tls::made(tmp.path(), &names(&["localhost"])).expect("re-signed under existing CA");
        assert_ne!(recovered.fingerprint(), upgraded.fingerprint());
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), ca_bytes, "root CA must survive bundle corruption");

        // Corrupting ONLY the 2nd CERTIFICATE PEM block (`ca_cert`) while leaving the 1st leaf cert & key valid must
        // self-heal under the existing root CA rather than failing `Tls::made` startup.
        let valid_bundle = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        let mut corrupt_ca_block = valid_bundle.made.clone();
        let corrupt_pem = format!(
            "{MADE_LINE}{}\n{}-----BEGIN CERTIFICATE-----\nNOT!VALID!BASE64!\n-----END CERTIFICATE-----\n{}",
            serde_json::to_string(&corrupt_ca_block).unwrap(),
            String::from_utf8(valid_bundle.cert.clone()).unwrap(),
            String::from_utf8(valid_bundle.key.clone()).unwrap(),
        );
        std::fs::write(dir.join(BUNDLE), corrupt_pem).unwrap();
        let healed_corrupt =
            Tls::made(tmp.path(), &names(&["localhost"])).expect("corrupt 2nd cert in bundle.pem must self-heal");
        assert_ne!(healed_corrupt.fingerprint(), recovered.fingerprint());
        assert_eq!(
            std::fs::read(dir.join("cert.pem")).unwrap(),
            ca_bytes,
            "self-healing corrupt 2nd cert must preserve existing root CA"
        );
        let healed_parsed = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        assert_eq!(healed_parsed.ca_cert.as_deref(), Some(ca_bytes.as_slice()));

        // Replacing the 2nd CERTIFICATE block with a valid certificate from a DIFFERENT CA must also self-heal.
        let (other_ca_cert, _) = self_signed_pem(&["other-ca.local"]);
        corrupt_ca_block = healed_parsed.made.clone();
        let mismatched_pem = format!(
            "{MADE_LINE}{}\n{}{}{}",
            serde_json::to_string(&corrupt_ca_block).unwrap(),
            String::from_utf8(healed_parsed.cert.clone()).unwrap(),
            String::from_utf8(other_ca_cert).unwrap(),
            String::from_utf8(healed_parsed.key.clone()).unwrap(),
        );
        std::fs::write(dir.join(BUNDLE), mismatched_pem).unwrap();
        let healed_mismatch =
            Tls::made(tmp.path(), &names(&["localhost"])).expect("mismatched 2nd cert in bundle.pem must self-heal");
        assert_ne!(healed_mismatch.fingerprint(), healed_corrupt.fingerprint());
        assert_eq!(
            std::fs::read(dir.join("cert.pem")).unwrap(),
            ca_bytes,
            "self-healing mismatched 2nd cert must preserve existing root CA"
        );
        let healed_mismatch_parsed = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        assert_eq!(healed_mismatch_parsed.ca_cert.as_deref(), Some(ca_bytes.as_slice()));

        // Tampering with the `ca_fingerprint` header even when the 2nd certificate bytes match `ca.cert` must also
        // self-heal so `Serving.ca_fingerprint` cannot drift from the actual root CA.
        let mut stale_fp_bundle = healed_mismatch_parsed;
        stale_fp_bundle.made.ca_fingerprint = "00:11:22".into();
        std::fs::write(dir.join(BUNDLE), stale_fp_bundle.render().unwrap()).unwrap();
        let healed_fp =
            Tls::made(tmp.path(), &names(&["localhost"])).expect("tampered ca_fingerprint header must self-heal");
        assert_ne!(healed_fp.fingerprint(), healed_mismatch.fingerprint());
        assert_eq!(healed_fp.ca_fingerprint(), upgraded.ca_fingerprint());
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), ca_bytes);

        let left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| !n.ends_with(".tmp")), "{left:?}");
    }

    /// B7 + B10-tls acceptance test: upgrading from a legacy 3-file directory (`cert.pem` + `key.pem` + `names.json`)
    /// or an older single-leaf `bundle.pem` produces a working local root CA (`cert.pem`) + CA-signed leaf
    /// (`bundle.pem`) verified end-to-end over real TLS, and actively deletes legacy `key.pem` and `names.json`.
    #[tokio::test]
    async fn legacy_three_file_and_single_leaf_upgrade_creates_ca_and_deletes_legacy_files() {
        // 1. Legacy 3-file layout (`cert.pem` + `key.pem` + `names.json`, no `ca.pem` / `bundle.pem`).
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let (old_cert, old_key) = self_signed_pem(&["localhost", "old-nas.local"]);
        std::fs::write(dir.join("cert.pem"), &old_cert).unwrap();
        std::fs::write(dir.join("key.pem"), &old_key).unwrap();
        std::fs::write(
            dir.join("names.json"),
            serde_json::to_vec_pretty(
                &serde_json::json!({"names": ["localhost", "old-nas.local"], "not_after": now() + 500 * DAY}),
            )
            .unwrap(),
        )
        .unwrap();

        let tls = Arc::new(Tls::made(tmp.path(), &names(&["localhost", "127.0.0.1"])).unwrap());
        assert!(dir.join(CA_BUNDLE).is_file());
        assert!(dir.join(BUNDLE).is_file());
        assert!(dir.join("cert.pem").is_file());
        assert!(!dir.join("key.pem").exists(), "legacy key.pem must be removed after atomic CA/bundle write");
        assert!(!dir.join("names.json").exists(), "legacy names.json must be removed after atomic CA/bundle write");

        // Real TLS handshake verifying the served leaf against `cert.pem` (the new local root CA) for BOTH preserved
        // legacy name `old-nas.local` and `127.0.0.1`.
        let ca_pem = std::fs::read(&tls.cert).unwrap();
        let connector = tls_connector_for_ca(&ca_pem);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = {
            let tls = tls.clone();
            tokio::spawn(async move {
                for _ in 0..2 {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut conn = tls.accept(tcp).await.unwrap();
                    assert!(conn.is_tls());
                    conn.write_all(b"ok").await.unwrap();
                    conn.shutdown().await.unwrap();
                }
            })
        };
        for host in ["old-nas.local", "127.0.0.1"] {
            let mut s = connector
                .connect(
                    rustls::pki_types::ServerName::try_from(host).unwrap(),
                    TcpStream::connect(addr).await.unwrap(),
                )
                .await
                .unwrap_or_else(|e| panic!("TLS handshake for {host} against new root CA failed: {e}"));
            let mut reply = String::new();
            s.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply, "ok");
        }
        srv.await.unwrap();

        // 2. Legacy 0.5.5 single-leaf `bundle.pem` (no `ca_fingerprint`, no `ca.pem`) + `key.pem` + `names.json`.
        let tmp2 = tempfile::tempdir().unwrap();
        let dir2 = tmp2.path().join(DIR);
        std::fs::create_dir_all(&dir2).unwrap();
        let (old_c2, old_k2) = self_signed_pem(&["localhost", "v055.local"]);
        let old_bundle = format!(
            "{MADE_LINE}{{\"names\":[\"localhost\",\"v055.local\"],\"not_after\":{}}}\n{}{}",
            now() + 500 * DAY,
            String::from_utf8(old_c2.clone()).unwrap(),
            String::from_utf8(old_k2.clone()).unwrap()
        );
        std::fs::write(dir2.join(BUNDLE), old_bundle).unwrap();
        std::fs::write(dir2.join("cert.pem"), &old_c2).unwrap();
        std::fs::write(dir2.join("key.pem"), &old_k2).unwrap();
        std::fs::write(dir2.join("names.json"), b"{}").unwrap();

        let tls2 = Tls::made(tmp2.path(), &names(&["localhost"])).unwrap();
        assert!(dir2.join(CA_BUNDLE).is_file());
        assert!(!dir2.join("key.pem").exists());
        assert!(!dir2.join("names.json").exists());
        let b2 = Bundle::parse(&std::fs::read(dir2.join(BUNDLE)).unwrap()).unwrap();
        assert!(b2.made.names.contains(&"v055.local".to_owned()));
        assert_eq!(Some(b2.made.ca_fingerprint.clone()), tls2.ca_fingerprint());

        // 3. CA rotation / removal while a valid 2-cert `bundle.pem` remains: `Bundle::covers` must detect the
        //    `ca_fingerprint` mismatch and re-sign `bundle.pem` under the newly created root CA.
        std::fs::remove_file(dir2.join(CA_BUNDLE)).unwrap();
        let tls3 = Tls::made(tmp2.path(), &names(&["localhost"])).unwrap();
        assert_ne!(tls3.ca_fingerprint(), tls2.ca_fingerprint(), "removing ca.pem must mint a fresh root CA");
        assert_ne!(tls3.fingerprint(), tls2.fingerprint(), "leaf must be re-signed under the rotated root CA");
        let b3 = Bundle::parse(&std::fs::read(dir2.join(BUNDLE)).unwrap()).unwrap();
        assert_eq!(
            Some(b3.made.ca_fingerprint),
            tls3.ca_fingerprint(),
            "re-signed bundle must record the new root CA fingerprint"
        );
    }

    /// Stopped after the bundle was written and before `cert.pem` was: the next start re-exports the exact local root
    /// CA `cert.pem`, keeps the leaf bundle unchanged, and deletes any stray legacy `key.pem` / `names.json`.
    #[test]
    fn a_bundle_written_without_its_export_is_exported_again() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Tls::made(tmp.path(), &names(&["localhost"])).unwrap();
        let dir = tmp.path().join(DIR);
        let cert = std::fs::read(dir.join("cert.pem")).unwrap();
        std::fs::remove_file(dir.join("cert.pem")).unwrap();
        std::fs::write(dir.join("key.pem"), b"stale").unwrap();
        std::fs::write(dir.join("names.json"), b"stale").unwrap();
        let b = Tls::made(tmp.path(), &names(&["localhost"])).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint(), "the same leaf bundle");
        assert_eq!(std::fs::read(dir.join("cert.pem")).unwrap(), cert, "root CA exported again");
        assert!(!dir.join("key.pem").exists(), "stale legacy key.pem must be cleaned up");
        assert!(!dir.join("names.json").exists(), "stale legacy names.json must be cleaned up");
        assert_eq!(made_fingerprint(tmp.path()), Some(a.fingerprint()));
    }

    /// A viewer takes the certificate another one made since, at its next TLS connection; a bundle that doesn't load
    /// leaves the one served before
    #[tokio::test]
    async fn a_certificate_another_viewer_made_is_taken_without_a_restart() {
        let t0 = std::time::Instant::now();
        let tmp = tempfile::tempdir().unwrap();
        let a = Tls::made_at(tmp.path(), &names(&["localhost"]), None, t0).unwrap();
        let before = a.fingerprint();
        let other = Tls::made_at(tmp.path(), &names(&["localhost", "nas.local"]), None, t0).unwrap();
        a.reload_at(t0 + RELOAD_EVERY - Duration::from_millis(1), None).await;
        assert_eq!(a.fingerprint(), before, "not tried again within RELOAD_EVERY");
        a.reload_at(t0 + RELOAD_EVERY, None).await;
        assert_eq!(a.fingerprint(), other.fingerprint(), "taken once RELOAD_EVERY elapses");
        // Write a third valid certificate so the throttle assertion actually proves `s.tried = at` was updated.
        let third = Tls::made_at(tmp.path(), &names(&["localhost", "nas.local", "nas2.local"]), None, t0).unwrap();
        assert_ne!(third.fingerprint(), other.fingerprint());
        a.reload_at(t0 + RELOAD_EVERY * 2 - Duration::from_millis(1), None).await;
        assert_eq!(a.fingerprint(), other.fingerprint(), "throttled until next RELOAD_EVERY window");
        a.reload_at(t0 + RELOAD_EVERY * 2, None).await;
        assert_eq!(a.fingerprint(), third.fingerprint(), "third certificate taken once second window elapses");
        ictl_fs::write_atomic_path_existing(&tmp.path().join(DIR).join(BUNDLE), b"broken", 0o600).unwrap();
        a.reload_at(t0 + RELOAD_EVERY * 3, None).await;
        assert_eq!(a.fingerprint(), third.fingerprint(), "broken bundle keeps previous certificate");
    }

    /// A long-lived viewer whose made leaf enters the `RENEW_DAYS` window (simulated wall clock) re-signs it on the
    /// next refresh even though the `bundle.pem` stamp is unchanged, under the unchanged local root CA.
    #[tokio::test]
    async fn a_made_leaf_is_renewed_when_its_renewal_window_is_reached() {
        let t0 = std::time::Instant::now();
        let tmp = tempfile::tempdir().unwrap();
        let a = Tls::made_at(tmp.path(), &names(&["localhost"]), None, t0).unwrap();
        let before = a.fingerprint();
        let dir = tmp.path().join(DIR);
        // The same leaf reported with 15 days left (< RENEW_DAYS): a wall clock that has reached the window.
        let mut b = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        b.made.not_after = now() + (RENEW_DAYS / 2) * DAY;
        ictl_fs::write_atomic_path_existing(&dir.join(BUNDLE), &b.render().unwrap(), 0o600).unwrap();
        a.reload_at(t0 + RELOAD_EVERY, None).await;
        assert_eq!(a.fingerprint(), before, "a plain reload of the same file");
        a.reload_at(t0 + RELOAD_EVERY * 2, None).await;
        assert_ne!(a.fingerprint(), before, "re-signed once the remaining validity is under RENEW_DAYS");
        let renewed = Bundle::parse(&std::fs::read(dir.join(BUNDLE)).unwrap()).unwrap();
        assert!(renewed.made.not_after > now() + RENEW_DAYS * DAY, "the renewed leaf is fresh");
        let fresh = a.fingerprint();
        a.reload_at(t0 + RELOAD_EVERY * 3, None).await;
        assert_eq!(a.fingerprint(), fresh, "a stamp-unchanged reload keeps the fresh leaf");
    }

    /// A transient read error on an existing `ca.pem` propagates instead of minting a replacement root CA, leaving
    /// every file intact until the read succeeds again.
    #[test]
    fn an_unreadable_ca_is_kept_and_not_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIR);
        let a = Tls::made(tmp.path(), &names(&["localhost"])).unwrap();
        let bundle_a = std::fs::read(dir.join(BUNDLE)).unwrap();
        // Simulate a one-off read error: the name is there but unreadable (a directory where the file should be).
        let backup = dir.join("ca.bak");
        std::fs::rename(dir.join(CA_BUNDLE), &backup).unwrap();
        std::fs::create_dir(dir.join(CA_BUNDLE)).unwrap();
        let err = ensure_made(tmp.path(), &names(&["localhost"]), now());
        assert!(err.is_err(), "a read error must not silently mint a new root CA");
        assert!(dir.join(CA_BUNDLE).is_dir(), "the unreadable CA is left as-is");
        assert_eq!(std::fs::read(dir.join(BUNDLE)).unwrap(), bundle_a, "the leaf bundle is untouched");
        // The disk recovers: the same CA is read back and nothing is re-minted.
        std::fs::remove_dir(dir.join(CA_BUNDLE)).unwrap();
        std::fs::rename(&backup, dir.join(CA_BUNDLE)).unwrap();
        let ok = ensure_made(tmp.path(), &names(&["localhost"]), now()).unwrap();
        assert_eq!(ok.ca_fingerprint, a.ca_fingerprint().unwrap(), "the same root CA");
        assert_eq!(std::fs::read(dir.join(BUNDLE)).unwrap(), bundle_a, "the same leaf bundle");
    }

    /// B7 (Q3-A) acceptance test: with production TTLs (`REFRESH_TTL = 15s`, `MISS_REFRESH_MIN = 2s`), when the host
    /// gains a new LAN IPv4 (`192.168.50.88`) right after viewer startup, the first TLS handshake on that local IP
    /// triggers an immediate miss probe and hot-resigns the leaf certificate under the unchanged persistent local root
    /// CA (`cert.pem` bytes 100% identical, no restart) so a client trusting only `--ca cert.pem` passes strict IP SAN
    /// + chain verification (while unknown IPs are rate-limited to at most 1 probe per `MISS_REFRESH_MIN` and rejected).
    #[tokio::test]
    async fn dynamic_lan_ip_hot_resigns_leaf_under_unchanged_root_ca_without_restart() {
        use std::net::Ipv4Addr;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let nic_ips = Arc::new(Mutex::new(vec![Ipv4Addr::new(192, 168, 1, 10)]));
        let probes = Arc::new(AtomicUsize::new(0));
        let probe_ips = nic_ips.clone();
        let probe_cnt = probes.clone();
        let access = crate::lan::Access::lan_with_probe(
            &[],
            Arc::new(move || {
                probe_cnt.fetch_add(1, Ordering::AcqRel);
                probe_ips.lock().unwrap().clone()
            }),
        );
        assert_eq!(probes.load(Ordering::Acquire), 1, "initial probe at Access::lan startup");

        let tls = Arc::new(Tls::made_for_access(tmp.path(), access).unwrap());
        assert_eq!(probes.load(Ordering::Acquire), 1, "Tls::made_for_access reuses startup snapshot");
        let ca_bytes_before = std::fs::read(&tls.cert).unwrap();
        let ca_fp_before = tls.ca_fingerprint().expect("root CA fingerprint");
        let leaf_fp_before = tls.fingerprint();

        // Client trusts ONLY the initial `cert.pem` root CA bytes captured at startup (`--ca cert.pem`).
        let connector = tls_connector_for_ca(&ca_bytes_before);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = {
            let tls = tls.clone();
            tokio::spawn(async move {
                // Handle 3 TLS connections on the SAME live `Tls` instance (zero restart).
                for _ in 0..3 {
                    let (tcp, _) = listener.accept().await.unwrap();
                    if let Ok(mut conn) = tls.accept(tcp).await {
                        let _ = conn.write_all(b"hello-lan").await;
                        let _ = conn.shutdown().await;
                    }
                }
            })
        };

        // 1. Initial IP `192.168.1.10` succeeds against startup `cert.pem`.
        {
            let name = rustls::pki_types::ServerName::try_from("192.168.1.10").unwrap();
            let mut s = connector.connect(name, TcpStream::connect(addr).await.unwrap()).await.unwrap();
            let mut body = String::new();
            s.read_to_string(&mut body).await.unwrap();
            assert_eq!(body, "hello-lan");
        }

        // 2. Host dynamically acquires new LAN IP `192.168.50.88` immediately after startup (< 2 s, inside both
        //    REFRESH_TTL and MISS_REFRESH_MIN): `reload_at` with that local IP discovers it immediately and hot-resigns.
        nic_ips.lock().unwrap().push(Ipv4Addr::new(192, 168, 50, 88));
        tls.reload_at(std::time::Instant::now(), Some("192.168.50.88".parse().unwrap())).await;
        assert_eq!(probes.load(Ordering::Acquire), 2, "first miss right after startup must probe immediately");
        assert_ne!(tls.fingerprint(), leaf_fp_before, "leaf certificate must have been hot-resigned for new SAN");
        {
            let name = rustls::pki_types::ServerName::try_from("192.168.50.88").unwrap();
            let mut s = connector
                .connect(name, TcpStream::connect(addr).await.unwrap())
                .await
                .expect("hot-resigned leaf SAN must validate 192.168.50.88 against startup root CA cert.pem");
            let mut body = String::new();
            s.read_to_string(&mut body).await.unwrap();
            assert_eq!(body, "hello-lan");
        }
        assert_eq!(
            tls.ca_fingerprint().as_deref(),
            Some(ca_fp_before.as_str()),
            "root CA fingerprint must stay unchanged"
        );
        assert_eq!(
            std::fs::read(&tls.cert).unwrap(),
            ca_bytes_before,
            "cert.pem bytes must remain 100% identical across dynamic SAN hot-resigns"
        );

        // 3. Uncovered IP `192.168.50.99` stays throttled within MISS_REFRESH_MIN (zero extra probes here) and is
        //    rejected by strict hostname/IP SAN verification.
        for _ in 0..5 {
            tls.reload_at(std::time::Instant::now(), Some("192.168.50.99".parse().unwrap())).await;
        }
        assert_eq!(probes.load(Ordering::Acquire), 2, "subsequent misses within 2 s must remain throttled");
        {
            let bad_name = rustls::pki_types::ServerName::try_from("192.168.50.99").unwrap();
            let res = connector.connect(bad_name, TcpStream::connect(addr).await.unwrap()).await;
            assert!(res.is_err(), "uncovered IP must fail strict SAN verification");
        }

        srv.await.unwrap();

        // 4. Fresh viewer with production TTLs receiving repeated unknown-IP probes within 2 s executes at most 1
        //    miss probe (never re-probing on every connection, and never signing the unknown IP).
        let tmp2 = tempfile::tempdir().unwrap();
        let probes2 = Arc::new(AtomicUsize::new(0));
        let p2 = probes2.clone();
        let access2 = crate::lan::Access::lan_with_probe(
            &[],
            Arc::new(move || {
                p2.fetch_add(1, Ordering::AcqRel);
                vec![Ipv4Addr::new(192, 168, 1, 10)]
            }),
        );
        let tls2 = Tls::made_for_access(tmp2.path(), access2).unwrap();
        let fp2 = tls2.fingerprint();
        for _ in 0..5 {
            tls2.reload_at(std::time::Instant::now(), Some("192.168.50.99".parse().unwrap())).await;
        }
        assert_eq!(
            probes2.load(Ordering::Acquire),
            2,
            "1 startup probe + at most 1 miss probe within MISS_REFRESH_MIN (2 s)"
        );
        assert_eq!(tls2.fingerprint(), fp2, "unknown IP must never trigger a leaf re-sign");
    }

    #[test]
    fn the_user_s_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (cert1, key1) = self_signed_pem(&["localhost"]);
        let (cert2, key2) = self_signed_pem(&["localhost"]);
        let cert1_p = tmp.path().join("user-cert.pem");
        let key1_p = tmp.path().join("user-key.pem");
        let key2_p = tmp.path().join("other-key.pem");
        std::fs::write(&cert1_p, &cert1).unwrap();
        std::fs::write(&key1_p, &key1).unwrap();
        std::fs::write(&key2_p, &key2).unwrap();
        let _ = cert2;

        let own = Tls::from_files(&cert1_p, &key1_p).unwrap();
        assert_eq!(own.fingerprint(), fingerprint(&CertificateDer::pem_slice_iter(&cert1).next().unwrap().unwrap()));
        assert!(!own.made);
        assert!(own.ca_fingerprint().is_none());
        std::fs::write(tmp.path().join("bad.pem"), "not a certificate").unwrap();
        assert!(Tls::from_files(&tmp.path().join("bad.pem"), &key1_p).is_err());
        assert!(Tls::from_files(&tmp.path().join("missing.pem"), &key1_p).is_err());
        // a key of another certificate
        assert!(Tls::from_files(&cert1_p, &key2_p).is_err());
        let half = Setting { mode: Mode::On, cert: Some(cert1_p), key: None };
        assert!(half.load(tmp.path(), &[]).is_err());
    }

    #[test]
    fn when_https_is_on() {
        let s = |mode, cert: bool| Setting { mode, cert: cert.then(|| "c.pem".into()), key: None };
        assert!(s(Mode::Auto, false).enabled(true));
        assert!(!s(Mode::Auto, false).enabled(false));
        assert!(s(Mode::Auto, true).enabled(false));
        assert!(s(Mode::On, false).enabled(false));
        assert!(!s(Mode::Off, true).enabled(true));
    }

    /// One port: a TLS client gets HTTPS, a plain one plain HTTP, and the first byte isn't lost to either
    #[tokio::test]
    async fn the_same_port_speaks_both() {
        let tmp = tempfile::tempdir().unwrap();
        let tls = Arc::new(Tls::made(tmp.path(), &names(&["localhost", "127.0.0.1"])).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let tls = tls.clone();
            tokio::spawn(async move {
                for _ in 0..2 {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut conn = tls.accept(tcp).await.unwrap();
                    let mut buf = [0u8; 14];
                    conn.read_exact(&mut buf).await.unwrap();
                    let reply = if conn.is_tls() { "secure" } else { "plain" };
                    conn.write_all(format!("{}:{reply}", String::from_utf8_lossy(&buf)).as_bytes()).await.unwrap();
                    conn.flush().await.unwrap();
                    conn.shutdown().await.unwrap();
                }
            })
        };

        let mut plain = TcpStream::connect(addr).await.unwrap();
        plain.write_all(b"GET / HTTP/1.1").await.unwrap();
        let mut got = String::new();
        plain.read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "GET / HTTP/1.1:plain");

        let mut roots = rustls::RootCertStore::empty();
        let pem = std::fs::read(&tls.cert).unwrap();
        roots.add(CertificateDer::pem_slice_iter(&pem).next().unwrap().unwrap()).unwrap();
        let cfg = rustls::ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let mut secure = connector.connect(name, TcpStream::connect(addr).await.unwrap()).await.unwrap();
        secure.write_all(b"GET / HTTP/1.1").await.unwrap();
        let mut got = String::new();
        secure.read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "GET / HTTP/1.1:secure");
        server.await.unwrap();
    }

    /// Both `Conn::Plain` and `Conn::Tls` forward `is_write_vectored` and `poll_write_vectored` through the full
    /// `hyper_util::rt::TokioIo<Timed<Tapped<Conn>>>` stack so hyper uses its vectored write path instead of
    /// flattening chunked responses into an extra contiguous buffer.
    #[tokio::test]
    async fn conn_forwards_vectored_writes_for_plain_and_tls() {
        let tmp = tempfile::tempdir().unwrap();
        let tls = Arc::new(Tls::made(tmp.path(), &names(&["localhost", "127.0.0.1"])).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = {
            let tls = tls.clone();
            tokio::spawn(async move {
                for expect_tls in [false, true] {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let conn = tls.accept(tcp).await.unwrap();
                    assert_eq!(conn.is_tls(), expect_tls);
                    assert!(conn.is_write_vectored(), "Conn(tls={expect_tls}) must advertise vectored writes");

                    let heads = Arc::new(std::sync::Mutex::new(crate::io::HeadTap::default()));
                    let mut io = crate::io::Timed::new(crate::io::Tapped::new(conn, heads), crate::WRITE_TIMEOUT);
                    assert!(
                        io.is_write_vectored(),
                        "Timed<Tapped<Conn(tls={expect_tls})>> must advertise vectored writes"
                    );
                    let tokio_io = hyper_util::rt::TokioIo::new(io);
                    assert!(
                        hyper::rt::Write::is_write_vectored(&tokio_io),
                        "TokioIo<Timed<Tapped<Conn(tls={expect_tls})>>> must advertise vectored writes to hyper"
                    );
                    io = tokio_io.into_inner();

                    let mut req = [0u8; 4];
                    io.read_exact(&mut req).await.unwrap();
                    assert_eq!(&req, b"PING");

                    // Include leading/interior empty slices alongside multiple non-empty slices: the default
                    // AsyncWrite::poll_write_vectored fallback would only write the first non-empty slice (3 bytes),
                    // whereas forwarded vectored writes consume all slices in one call.
                    let bufs = [
                        io::IoSlice::new(b""),
                        io::IoSlice::new(b"5\r\n"),
                        io::IoSlice::new(b""),
                        io::IoSlice::new(b"hello"),
                        io::IoSlice::new(b"\r\n6\r\n"),
                        io::IoSlice::new(b"world!"),
                        io::IoSlice::new(b"\r\n"),
                    ];
                    let expected_len: usize = bufs.iter().map(|b| b.len()).sum();
                    let wrote = io.write_vectored(&bufs).await.unwrap();
                    assert_eq!(
                        wrote, expected_len,
                        "single write_vectored on Conn(tls={expect_tls}) should consume all slices, not fall back to the first slice"
                    );
                    io.flush().await.unwrap();
                    io.shutdown().await.unwrap();
                }
            })
        };

        let mut plain = TcpStream::connect(addr).await.unwrap();
        plain.write_all(b"PING").await.unwrap();
        let mut got = Vec::new();
        plain.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"5\r\nhello\r\n6\r\nworld!\r\n");

        let ca_pem = std::fs::read(&tls.cert).unwrap();
        let connector = tls_connector_for_ca(&ca_pem);
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let mut secure = connector.connect(name, TcpStream::connect(addr).await.unwrap()).await.unwrap();
        secure.write_all(b"PING").await.unwrap();
        let mut got = Vec::new();
        secure.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"5\r\nhello\r\n6\r\nworld!\r\n");

        server.await.unwrap();
    }
}
