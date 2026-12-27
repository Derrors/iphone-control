// Implementing the SideStore Anisette v3 protocol

use std::{
    collections::HashMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use crate::adi_proxy::{
    DEFAULT_MAC_SERIAL, GSA_APP_INFO, GSA_CLIENT_APP_NAME, GSA_CLIENT_BUNDLE_ID, GSA_XCODE_VERSION,
};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose;
use chrono::{DateTime, SubsecRound, Utc};
use futures_util::{SinkExt, stream::StreamExt};
use log::debug;
use plist::{Data, Dictionary};
use reqwest::{Certificate, Client, ClientBuilder, RequestBuilder};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::Message,
};
use uuid::Uuid;

use crate::{AnisetteError, anisette_headers_provider::AnisetteHeadersProvider};

fn plist_to_string<T: serde::Serialize>(value: &T) -> Result<String, plist::Error> {
    plist_to_buf(value).map(|val| String::from_utf8(val).unwrap())
}

fn plist_to_buf<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, plist::Error> {
    let mut buf: Vec<u8> = Vec::new();
    let writer = Cursor::new(&mut buf);
    plist::to_writer_xml(writer, &value)?;
    Ok(buf)
}

fn bin_serialize<S>(x: &[u8], s: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    s.serialize_bytes(x)
}

fn bin_serialize_opt<S>(x: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    x.clone().map(|i| Data::new(i)).serialize(s)
}

fn bin_deserialize_opt<'de, D>(d: D) -> Result<Option<Vec<u8>>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<Data> = Deserialize::deserialize(d)?;
    Ok(s.map(|i| i.into()))
}

fn bin_deserialize_16<'de, D>(d: D) -> Result<[u8; 16], D::Error>
where
    D: Deserializer<'de>,
{
    let s: Data = Deserialize::deserialize(d)?;
    let s: Vec<u8> = s.into();
    // iphone-control: return a deserialization error instead of panicking on a corrupt state.plist.
    s.try_into().map_err(|v: Vec<u8>| {
        serde::de::Error::invalid_length(v.len(), &"16-byte keychain identifier")
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        write!(&mut s, "{:02x}", b).unwrap();
    }
    s
}
fn base64_encode(data: &[u8]) -> String {
    general_purpose::STANDARD.encode(data)
}

// iphone-control: propagate invalid base64 from remote responses instead of panicking.
fn base64_decode(data: &str) -> Result<Vec<u8>, AnisetteError> {
    general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| AnisetteError::Anyhow(anyhow::anyhow!("invalid base64 from anisette server: {e}")))
}

#[derive(Deserialize)]
struct AnisetteClientInfo {
    client_info: String,
    user_agent: String,
}

#[derive(Serialize, Deserialize)]
pub struct AnisetteState {
    #[serde(
        serialize_with = "bin_serialize",
        deserialize_with = "bin_deserialize_16"
    )]
    keychain_identifier: [u8; 16],
    #[serde(
        serialize_with = "bin_serialize_opt",
        deserialize_with = "bin_deserialize_opt"
    )]
    adi_pb: Option<Vec<u8>>,
    // iphone-control: the address this state was provisioned with, in the same file so the two never disagree
    // (src/state_file.rs). Absent in a state an older version provisioned; older versions ignore it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provisioned_by: Option<String>,
}

impl Default for AnisetteState {
    fn default() -> Self {
        AnisetteState {
            keychain_identifier: rand::random::<[u8; 16]>(),
            adi_pb: None,
            provisioned_by: None,
        }
    }
}

// iphone-control (#453): redacted Debug so AnisetteState never logs secret adi_pb or keychain_identifier.
impl std::fmt::Debug for AnisetteState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnisetteState")
            .field("provisioned", &self.is_provisioned())
            .field("provisioned_by", &self.provisioned_by)
            .finish_non_exhaustive()
    }
}

impl AnisetteState {
    pub fn new() -> AnisetteState {
        AnisetteState::default()
    }

    pub fn is_provisioned(&self) -> bool {
        self.adi_pb.is_some()
    }

    fn md_lu(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(&self.keychain_identifier);
        hasher.finalize().into()
    }

    fn device_id(&self) -> String {
        Uuid::from_bytes(self.keychain_identifier).to_string()
    }
}
pub struct AnisetteClient {
    client_info: AnisetteClientInfo,
    url: String,
    // iphone-control (#453): Mac serial sent on provisioning requests alongside Xcode headers
    serial: String,
    // iphone-control: reuse per-instance HTTP client configured for this server's loopback/CA policy
    anisette_http: Client,
    anisette_ca_ders: Vec<Vec<u8>>,
    connect_timeout: Duration,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ProvisionBodyData {
    header: Dictionary,
    request: Dictionary,
}

#[derive(Debug)]
pub struct AnisetteData {
    machine_id: String,
    one_time_password: String,
    routing_info: String,
    device_description: String,
    local_user_id: String,
    device_unique_identifier: String,
}

impl AnisetteData {
    pub fn get_headers(&self, serial: String) -> HashMap<String, String> {
        let dt: DateTime<Utc> = Utc::now().round_subsecs(0);

        HashMap::from_iter(
            [
                (
                    "X-Apple-I-Client-Time".to_string(),
                    dt.format("%+").to_string().replace("+00:00", "Z"),
                ),
                ("X-Apple-I-SRL-NO".to_string(), serial),
                ("X-Apple-I-TimeZone".to_string(), "UTC".to_string()),
                ("X-Apple-Locale".to_string(), "en_US".to_string()),
                ("X-Apple-I-MD-RINFO".to_string(), self.routing_info.clone()),
                ("X-Apple-I-MD-LU".to_string(), self.local_user_id.clone()),
                (
                    "X-Mme-Device-Id".to_string(),
                    self.device_unique_identifier.clone(),
                ),
                ("X-Apple-I-MD".to_string(), self.one_time_password.clone()),
                ("X-Apple-I-MD-M".to_string(), self.machine_id.clone()),
                (
                    "X-Mme-Client-Info".to_string(),
                    self.device_description.clone(),
                ),
            ]
            .into_iter(),
        )
    }
}

// iphone-control: bound Anisette HTTP/WSS requests so a hung node fails fast enough to retry
// instead of consuming the caller's entire timeout budget.
pub const REQUEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
// iphone-control: Apple Root CA matching vendor/plume_core/src/apple_root.der, trusted only for Apple endpoints.
const APPLE_ROOT: &[u8] = include_bytes!("./apple_root.der");

fn strip_scheme_ignore_ascii_case<'a>(url: &'a str, scheme: &str) -> Option<&'a str> {
    url.get(..scheme.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
        .map(|_| &url[scheme.len()..])
}

// iphone-control: bypass HTTP(S)_PROXY only for loopback self-hosted/mock Anisette servers;
// public Anisette and Apple endpoints keep system-proxy passthrough.
fn is_loopback_url(url: &str) -> bool {
    let rest = strip_scheme_ignore_ascii_case(url, "https://")
        .or_else(|| strip_scheme_ignore_ascii_case(url, "http://"))
        .or_else(|| strip_scheme_ignore_ascii_case(url, "wss://"))
        .or_else(|| strip_scheme_ignore_ascii_case(url, "ws://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(h) = hostport.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

// iphone-control: parse one or more PEM certificates from ICTL_ANISETTE_CA, rejecting unreadable,
// malformed, or empty files instead of silently falling back or disabling verification.
fn load_ca_pem(path: &Path) -> Result<Vec<Vec<u8>>, AnisetteError> {
    let bytes = fs::read(path)
        .map_err(|e| AnisetteError::InvalidCa(format!("{}: {e}", path.display())))?;
    let mut ders = Vec::new();
    let mut probe_roots = rustls::RootCertStore::empty();
    for item in CertificateDer::pem_slice_iter(&bytes) {
        let cert = item
            .map_err(|e| AnisetteError::InvalidCa(format!("{}: {e}", path.display())))?;
        probe_roots
            .add(cert.clone())
            .map_err(|e| AnisetteError::InvalidCa(format!("{}: {e}", path.display())))?;
        ders.push(cert.as_ref().to_vec());
    }
    if ders.is_empty() {
        return Err(AnisetteError::InvalidCa(format!(
            "{}: no PEM certificates found",
            path.display()
        )));
    }
    Ok(ders)
}

// iphone-control: preflight-validate a configured ICTL_ANISETTE_CA PEM file (e.g. before
// discarding an existing state.plist during `login --reprovision-anisette`).
pub fn validate_ca_pem(path: &Path) -> Result<(), AnisetteError> {
    load_ca_pem(path).map(|_| ())
}

// iphone-control: HTTP client for Apple GSA / provisioning endpoints — verifies TLS certificates
// against system roots + APPLE_ROOT and never loads user-supplied ICTL_ANISETTE_CA.
fn build_apple_http_client(no_proxy: bool) -> Result<Client, AnisetteError> {
    let apple_root = Certificate::from_der(APPLE_ROOT)?;
    let mut builder = ClientBuilder::new()
        .connect_timeout(REQUEST_CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .http1_title_case_headers()
        .tls_certs_merge([apple_root]);
    if no_proxy {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

// iphone-control: reuse a single process-wide HTTP client for Apple GSA / provisioning endpoints
// (TLS config + connection pool). Errors are never stored in OnceLock so a transient build
// failure can retry on the next call.
static APPLE_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();

#[doc(hidden)]
pub fn shared_apple_http_client() -> Result<&'static Client, AnisetteError> {
    if let Some(client) = APPLE_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let client = build_apple_http_client(false)?;
    Ok(APPLE_HTTP_CLIENT.get_or_init(|| client))
}

pub fn make_apple_http_client() -> Result<Client, AnisetteError> {
    Ok(shared_apple_http_client()?.clone())
}

#[doc(hidden)]
pub fn make_apple_http_client_no_proxy() -> Result<Client, AnisetteError> {
    build_apple_http_client(true)
}

// iphone-control: HTTP client for the configured Anisette v3 server — verifies TLS certificates
// against system roots plus any optional user-configured ICTL_ANISETTE_CA PEM.
fn make_anisette_reqwest(
    no_proxy: bool,
    ca_ders: &[Vec<u8>],
    connect_timeout: Duration,
) -> Result<Client, AnisetteError> {
    let mut builder = ClientBuilder::new()
        .connect_timeout(connect_timeout)
        .timeout(REQUEST_TIMEOUT)
        .http1_title_case_headers();
    if no_proxy {
        builder = builder.no_proxy();
    }
    if !ca_ders.is_empty() {
        let mut certs = Vec::with_capacity(ca_ders.len());
        for der in ca_ders {
            certs.push(
                Certificate::from_der(der)
                    .map_err(|e| AnisetteError::InvalidCa(format!("invalid DER certificate: {e}")))?,
            );
        }
        builder = builder.tls_certs_merge(certs);
    }
    Ok(builder.build()?)
}

// iphone-control: rustls Connector for WSS provisioning — trusts webpki-roots plus optional ICTL_ANISETTE_CA.
fn make_ws_connector(ca_ders: &[Vec<u8>]) -> Result<Connector, AnisetteError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in ca_ders {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| AnisetteError::InvalidCa(format!("invalid CA certificate: {e}")))?;
    }
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| {
            #[allow(deprecated)]
            Arc::new(rustls::crypto::ring::default_provider())
        });
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| AnisetteError::Anyhow(anyhow::anyhow!("TLS config error: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(tls_cfg)))
}

async fn send_ws_text(
    connection: &mut WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    text: String,
) -> Result<(), AnisetteError> {
    tokio::time::timeout(REQUEST_TIMEOUT, connection.send(Message::Text(text.into())))
        .await
        .map_err(|_| {
            AnisetteError::Anyhow(anyhow::anyhow!(
                "Anisette provisioning WebSocket send timed out after {} s",
                REQUEST_TIMEOUT.as_secs()
            ))
        })??;
    Ok(())
}

async fn connect_provisioning_ws_with_ders(
    ws_url: &str,
    ca_ders: &[Vec<u8>],
    connect_timeout: Duration,
) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, AnisetteError> {
    let connector = make_ws_connector(ca_ders)?;
    let (connection, _) = tokio::time::timeout(
        connect_timeout,
        connect_async_tls_with_config(ws_url, None, false, Some(connector)),
    )
    .await
    .map_err(|_| {
        AnisetteError::Anyhow(anyhow::anyhow!(
            "Anisette provisioning WebSocket connect timed out after {} ms",
            connect_timeout.as_millis()
        ))
    })??;
    Ok(connection)
}

impl AnisetteClient {
    pub async fn new(url: String) -> Result<AnisetteClient, AnisetteError> {
        Self::new_with_ca(url, None, REQUEST_CONNECT_TIMEOUT).await
    }

    // iphone-control: constructs an AnisetteClient with optional custom CA PEM and connect timeout.
    pub async fn new_with_ca(
        url: String,
        ca_path: Option<&Path>,
        connect_timeout: Duration,
    ) -> Result<AnisetteClient, AnisetteError> {
        let ca_ders = match ca_path {
            Some(p) => load_ca_pem(p)?,
            None => Vec::new(),
        };
        // iphone-control: normalize trailing slash and fail fast on non-2xx /v3/client_info responses.
        let url = url.trim_end_matches('/').to_string();
        let path = format!("{}/v3/client_info", url);
        let anisette_http = make_anisette_reqwest(is_loopback_url(&url), &ca_ders, connect_timeout)?;
        let mut client_info = anisette_http
            .get(path)
            .send()
            .await?
            .error_for_status()?
            .json::<AnisetteClientInfo>()
            .await?;
        // iphone-control (#432): Apple's SRP endpoint 503s the "macOS" OS spelling and refuses old Mac OS X
        // identities at the 2FA endpoints. Normalize the remote identity once here so provisioning, the anisette
        // headers and the SRP login all use the accepted form.
        let (normalized, user_agent) =
            crate::adi_proxy::normalize_remote_identity(&client_info.client_info);
        client_info.client_info = normalized;
        if let Some(ua) = user_agent {
            client_info.user_agent = ua;
        }
        Ok(AnisetteClient {
            client_info,
            url,
            serial: DEFAULT_MAC_SERIAL.to_string(),
            anisette_http,
            anisette_ca_ders: ca_ders,
            connect_timeout,
        })
    }

    // iphone-control (#453): configure the Mac serial sent during Apple provisioning.
    pub fn with_serial(mut self, serial: String) -> Self {
        self.serial = serial;
        self
    }

    // iphone-control (#453): normalized User-Agent matching `X-Mme-Client-Info`.
    pub fn user_agent(&self) -> &str {
        &self.client_info.user_agent
    }

    fn build_apple_request(
        &self,
        state: &AnisetteState,
        builder: RequestBuilder,
        client_info: &str,
    ) -> RequestBuilder {
        let dt: DateTime<Utc> = Utc::now().round_subsecs(0);

        // iphone-control (#453): send the coherent Xcode/GSA headers and Mac serial during
        // provisioning (`lookup`, `midStartProvisioning`, `midFinishProvisioning`) as well as
        // sign-in; provisioning without them triggers SRP `-29004` environment mismatch.
        builder
            .header("X-Mme-Client-Info", client_info)
            .header("User-Agent", &self.client_info.user_agent)
            .header("Content-Type", "text/x-xml-plist")
            .header("Accept", "text/x-xml-plist")
            .header("X-Apple-Client-App-Name", GSA_CLIENT_APP_NAME)
            .header("X-Apple-I-Client-Bundle-Id", GSA_CLIENT_BUNDLE_ID)
            .header("X-Xcode-Version", GSA_XCODE_VERSION)
            .header("X-Apple-App-Info", GSA_APP_INFO)
            .header("X-Apple-I-SRL-NO", &self.serial)
            .header("X-Apple-I-MD-LU", encode_hex(&state.md_lu()))
            .header("X-Mme-Device-Id", state.device_id())
            .header(
                "X-Apple-I-Client-Time",
                dt.format("%+").to_string().replace("+00:00", "Z"),
            )
            .header("X-Apple-I-TimeZone", "UTC")
            .header("X-Apple-Locale", "en_US")
    }

    pub async fn get_headers(&self, state: &AnisetteState) -> Result<AnisetteData, AnisetteError> {
        let path = format!("{}/v3/get_headers", self.url);
        let http_client = &self.anisette_http;

        #[derive(Serialize)]
        struct GetHeadersBody {
            identifier: String,
            adi_pb: String,
        }
        let body = GetHeadersBody {
            identifier: base64_encode(&state.keychain_identifier),
            adi_pb: base64_encode(
                state
                    .adi_pb
                    .as_ref()
                    .ok_or(AnisetteError::AnisetteNotProvisioned)?,
            ),
        };

        #[derive(Deserialize)]
        #[serde(tag = "result")]
        enum AnisetteHeaders {
            GetHeadersError {
                message: String,
            },
            Headers {
                #[serde(rename = "X-Apple-I-MD-M")]
                machine_id: String,
                #[serde(rename = "X-Apple-I-MD")]
                one_time_password: String,
                #[serde(rename = "X-Apple-I-MD-RINFO")]
                routing_info: String,
            },
        }

        // iphone-control: still parse JSON GetHeadersError on non-2xx responses (so -45061 keeps
        // triggering re-provisioning), surface non-JSON HTTP errors cleanly, and never panic on
        // unexpected server errors.
        let resp = http_client.post(path).json(&body).send().await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        let headers: AnisetteHeaders = match serde_json::from_slice(&bytes) {
            Ok(h) => h,
            Err(e) => {
                if !status.is_success() {
                    let snippet: String =
                        String::from_utf8_lossy(&bytes).chars().take(200).collect();
                    return Err(AnisetteError::Anyhow(anyhow::anyhow!(
                        "Anisette get_headers HTTP {}: {}",
                        status,
                        snippet.trim()
                    )));
                }
                return Err(AnisetteError::SerdeError(e));
            }
        };
        match headers {
            AnisetteHeaders::GetHeadersError { message } => {
                if message.contains("-45061") {
                    Err(AnisetteError::AnisetteNotProvisioned)
                } else {
                    Err(AnisetteError::Anyhow(anyhow::anyhow!(
                        "Anisette get_headers error: {}",
                        message
                    )))
                }
            }
            AnisetteHeaders::Headers {
                machine_id,
                one_time_password,
                routing_info,
            } => Ok(AnisetteData {
                machine_id,
                one_time_password,
                routing_info,
                device_description: self.client_info.client_info.clone(),
                local_user_id: encode_hex(&state.md_lu()),
                device_unique_identifier: state.device_id(),
            }),
        }
    }

    fn provisioning_ws_url(&self) -> String {
        if let Some(rest) = strip_scheme_ignore_ascii_case(&self.url, "https://") {
            format!("wss://{rest}/v3/provisioning_session")
        } else if let Some(rest) = strip_scheme_ignore_ascii_case(&self.url, "http://") {
            format!("ws://{rest}/v3/provisioning_session")
        } else {
            format!("{}/v3/provisioning_session", self.url)
        }
    }

    // iphone-control: connects to this client's provisioning WebSocket using the exact URL
    // derivation, custom CA DERs, and connect timeout stored on `self`.
    pub async fn connect_provisioning_ws(
        &self,
    ) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, AnisetteError> {
        let provision_ws_url = self.provisioning_ws_url();
        connect_provisioning_ws_with_ders(
            &provision_ws_url,
            &self.anisette_ca_ders,
            self.connect_timeout,
        )
        .await
    }

    pub async fn provision(&self, state: &mut AnisetteState) -> Result<(), AnisetteError> {
        let apple_http = shared_apple_http_client()?;
        self.provision_with(
            state,
            "https://gsa.apple.com/grandslam/GsService2/lookup",
            apple_http,
        )
        .await
    }

    // iphone-control: shared provisioning body so integration tests can drive the real
    // `AnisetteClient` -> WSS -> Apple flow against local stubs without bypassing `self`.
    #[doc(hidden)]
    pub async fn provision_with(
        &self,
        state: &mut AnisetteState,
        lookup_url: &str,
        apple_http: &Client,
    ) -> Result<(), AnisetteError> {
        debug!("Provisioning Anisette");
        let resp = self
            .build_apple_request(&state, apple_http.get(lookup_url), &self.client_info.client_info)
            .send()
            .await?
            .error_for_status()?;
        let text = resp.text().await?;

        // iphone-control: return structured errors instead of panicking on malformed Apple/server responses.
        let protocol_val = plist::Value::from_reader(Cursor::new(text.as_str()))?;
        let urls = protocol_val
            .as_dictionary()
            .and_then(|d| d.get("urls"))
            .and_then(|v| v.as_dictionary())
            .ok_or_else(|| {
                AnisetteError::Anyhow(anyhow::anyhow!("Apple lookup plist missing urls dictionary"))
            })?;

        let start_provisioning_url = urls
            .get("midStartProvisioning")
            .and_then(|v| v.as_string())
            .ok_or_else(|| {
                AnisetteError::Anyhow(anyhow::anyhow!("Apple lookup plist missing midStartProvisioning"))
            })?;
        let end_provisioning_url = urls
            .get("midFinishProvisioning")
            .and_then(|v| v.as_string())
            .ok_or_else(|| {
                AnisetteError::Anyhow(anyhow::anyhow!("Apple lookup plist missing midFinishProvisioning"))
            })?;
        debug!(
            "Got provisioning urls: {} and {}",
            start_provisioning_url, end_provisioning_url
        );

        let mut connection = self.connect_provisioning_ws().await?;

        #[derive(Deserialize)]
        #[serde(tag = "result")]
        enum ProvisionInput {
            GiveIdentifier,
            GiveStartProvisioningData,
            GiveEndProvisioningData {
                #[allow(dead_code)] // it's not even dead, rust just has problems
                cpim: String,
            },
            ProvisioningSuccess {
                #[allow(dead_code)] // it's not even dead, rust just has problems
                adi_pb: String,
            },
        }

        loop {
            // iphone-control: bound each WebSocket read and fail out when the provisioning socket
            // drops or errors instead of hanging or spinning forever.
            let next_item = tokio::time::timeout(REQUEST_TIMEOUT, connection.next())
                .await
                .map_err(|_| {
                    AnisetteError::Anyhow(anyhow::anyhow!(
                        "Anisette provisioning WebSocket read timed out after {} s",
                        REQUEST_TIMEOUT.as_secs()
                    ))
                })?;
            let data = match next_item {
                Some(Ok(data)) => data,
                Some(Err(e)) => return Err(AnisetteError::WsError(e)),
                None => {
                    return Err(AnisetteError::Anyhow(anyhow::anyhow!(
                        "Anisette provisioning socket closed before completion"
                    )));
                }
            };
            if data.is_text() {
                let txt = data.to_text()?;
                let msg: ProvisionInput = serde_json::from_str(txt)?;
                match msg {
                    ProvisionInput::GiveIdentifier => {
                        #[derive(Serialize)]
                        struct Identifier {
                            identifier: String, // base64
                        }
                        let identifier = Identifier {
                            identifier: base64_encode(&state.keychain_identifier),
                        };
                        send_ws_text(&mut connection, serde_json::to_string(&identifier)?).await?;
                    }
                    ProvisionInput::GiveStartProvisioningData => {
                        let body_data = ProvisionBodyData {
                            header: Dictionary::new(),
                            request: Dictionary::new(),
                        };
                        let resp = self
                            .build_apple_request(
                                state,
                                apple_http.post(start_provisioning_url),
                                &self.client_info.client_info,
                            )
                            .body(plist_to_string(&body_data)?)
                            .send()
                            .await?
                            .error_for_status()?;
                        let text = resp.text().await?;

                        let protocol_val = plist::Value::from_reader(Cursor::new(text.as_str()))?;
                        let spim = protocol_val
                            .as_dictionary()
                            .and_then(|d| d.get("Response"))
                            .and_then(|v| v.as_dictionary())
                            .and_then(|d| d.get("spim"))
                            .and_then(|v| v.as_string())
                            .ok_or_else(|| {
                                AnisetteError::Anyhow(anyhow::anyhow!(
                                    "Apple start provisioning response missing Response.spim"
                                ))
                            })?;

                        debug!("GiveStartProvisioningData");
                        #[derive(Serialize)]
                        struct Spim {
                            spim: String, // base64
                        }
                        let spim = Spim {
                            spim: spim.to_string(),
                        };
                        send_ws_text(&mut connection, serde_json::to_string(&spim)?).await?;
                    }
                    ProvisionInput::GiveEndProvisioningData { cpim } => {
                        let body_data = ProvisionBodyData {
                            header: Dictionary::new(),
                            request: Dictionary::from_iter([("cpim", cpim)].into_iter()),
                        };
                        let resp = self
                            .build_apple_request(
                                state,
                                apple_http.post(end_provisioning_url),
                                &self.client_info.client_info,
                            )
                            .body(plist_to_string(&body_data)?)
                            .send()
                            .await?
                            .error_for_status()?;
                        let text = resp.text().await?;

                        let protocol_val = plist::Value::from_reader(Cursor::new(text.as_str()))?;
                        let response = protocol_val
                            .as_dictionary()
                            .and_then(|d| d.get("Response"))
                            .and_then(|v| v.as_dictionary())
                            .ok_or_else(|| {
                                AnisetteError::Anyhow(anyhow::anyhow!(
                                    "Apple finish provisioning response missing Response dictionary"
                                ))
                            })?;

                        debug!("GiveEndProvisioningData");

                        #[derive(Serialize)]
                        struct EndProvisioning<'t> {
                            ptm: &'t str,
                            tk: &'t str,
                        }
                        let ptm = response
                            .get("ptm")
                            .and_then(|v| v.as_string())
                            .ok_or_else(|| {
                                AnisetteError::Anyhow(anyhow::anyhow!(
                                    "Apple finish provisioning response missing Response.ptm"
                                ))
                            })?;
                        let tk = response
                            .get("tk")
                            .and_then(|v| v.as_string())
                            .ok_or_else(|| {
                                AnisetteError::Anyhow(anyhow::anyhow!(
                                    "Apple finish provisioning response missing Response.tk"
                                ))
                            })?;
                        let end_provisioning = EndProvisioning { ptm, tk };
                        send_ws_text(&mut connection, serde_json::to_string(&end_provisioning)?).await?;
                    }
                    ProvisionInput::ProvisioningSuccess { adi_pb } => {
                        debug!("ProvisioningSuccess");
                        state.adi_pb = Some(base64_decode(&adi_pb)?);
                        let _ = tokio::time::timeout(Duration::from_secs(5), connection.close(None)).await;
                        break;
                    }
                }
            } else if data.is_close() {
                break;
            }
        }

        if !state.is_provisioned() {
            return Err(AnisetteError::Anyhow(anyhow::anyhow!(
                "Anisette provisioning closed before receiving adi_pb"
            )));
        }

        Ok(())
    }

    // iphone-control (#453): provision a fresh candidate Anisette state strictly in memory (never
    // touching `state.plist` on disk) and return `(state, headers, user_agent)` so sign-in can
    // retry after `-29004` without clobbering an existing working state until Apple accepts it.
    pub async fn provision_candidate(
        &self,
    ) -> Result<(AnisetteState, HashMap<String, String>, String), AnisetteError> {
        let apple_http = shared_apple_http_client()?;
        self.provision_candidate_with(
            "https://gsa.apple.com/grandslam/GsService2/lookup",
            apple_http,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn provision_candidate_with(
        &self,
        lookup_url: &str,
        apple_http: &Client,
    ) -> Result<(AnisetteState, HashMap<String, String>, String), AnisetteError> {
        let mut state = AnisetteState::new();
        self.provision_with(&mut state, lookup_url, apple_http).await?;
        state.provisioned_by = Some(self.url.clone());
        let headers = self.get_headers(&state).await?.get_headers(self.serial.clone());
        Ok((state, headers, self.client_info.user_agent.clone()))
    }
}

pub struct RemoteAnisetteProviderV3 {
    client_url: String,
    anisette_ca: Option<PathBuf>,
    client: Option<AnisetteClient>,
    pub state: Option<AnisetteState>,
    configuration_path: PathBuf,
    serial: String,
    require_known_origin: bool,
}

impl RemoteAnisetteProviderV3 {
    // iphone-control: a state is sent only to the address it was provisioned with, checked on the very state about
    // to be sent (not on a copy read earlier): one of another address never, one without a recorded address only
    // while that is allowed
    fn check_origin(&self, state: &AnisetteState) -> Result<(), AnisetteError> {
        match &state.provisioned_by {
            Some(u) if crate::state_file::same_address(u, &self.client_url) => Ok(()),
            Some(u) => Err(AnisetteError::OriginMismatch { recorded: u.clone(), configured: self.client_url.clone() }),
            None if self.require_known_origin => Err(AnisetteError::OriginUnknown),
            None => Ok(()),
        }
    }

    pub fn requiring_known_origin(mut self, required: bool) -> Self {
        self.require_known_origin = required;
        self
    }

    // iphone-control: optional custom CA PEM trusted only for this Anisette server
    pub fn with_ca(mut self, anisette_ca: Option<PathBuf>) -> Self {
        self.anisette_ca = anisette_ca;
        self
    }

    // iphone-control: provisions under the state lock. The state on disk is read again first: if another process
    // provisioned it meanwhile (and, when `rejected`, it isn't the one the server just refused), that one is used
    // instead of writing a new one over it
    async fn provision_shared(&mut self, rejected: bool) -> Result<(), AnisetteError> {
        let _lock = crate::state_file::lock(&self.configuration_path).await?;
        let ours = self.state.as_ref().and_then(|s| s.adi_pb.clone());
        let disk = crate::state_file::read(&self.configuration_path)?;
        if let Some(d) = &disk
            && d.is_provisioned()
            && !(rejected && d.adi_pb == ours)
        {
            self.state = disk;
            return Ok(());
        }
        let mut state = disk.or(self.state.take()).unwrap_or_else(AnisetteState::new);
        state.adi_pb = None;
        state.provisioned_by = None;
        let client = self.client.as_ref().ok_or(AnisetteError::Misc)?;
        client.provision(&mut state).await?;
        state.provisioned_by = Some(self.client_url.clone());
        crate::state_file::write(&self.configuration_path, &state)?;
        self.state = Some(state);
        Ok(())
    }

    pub fn new(
        url: String,
        configuration_path: PathBuf,
        serial: String,
    ) -> RemoteAnisetteProviderV3 {
        RemoteAnisetteProviderV3 {
            client_url: url,
            anisette_ca: None,
            client: None,
            state: None,
            configuration_path,
            serial,
            require_known_origin: false,
        }
    }
}

#[async_trait]
impl AnisetteHeadersProvider for RemoteAnisetteProviderV3 {
    async fn get_anisette_headers(
        &mut self,
        _skip_provisioning: bool,
    ) -> Result<HashMap<String, String>, AnisetteError> {
        // iphone-control: the state is shared with other processes: read again, provisioned and written under a lock,
        // with the address it was provisioned with (src/state_file.rs), instead of read once and written in place
        fs::create_dir_all(&self.configuration_path)?;
        if self.state.is_none() {
            self.state = Some(crate::state_file::read(&self.configuration_path)?.unwrap_or_else(AnisetteState::new));
        }
        // iphone-control: a provisioned state of another origin goes nowhere, not even to ask the server for its info
        if let Some(s) = self.state.as_ref().filter(|s| s.is_provisioned()) {
            self.check_origin(s)?;
        }
        if self.client.is_none() {
            self.client = Some(
                AnisetteClient::new_with_ca(
                    self.client_url.clone(),
                    self.anisette_ca.as_deref(),
                    REQUEST_CONNECT_TIMEOUT,
                )
                .await?
                .with_serial(self.serial.clone()),
            );
        }
        if !self.state.as_ref().is_some_and(|s| s.is_provisioned()) {
            self.provision_shared(false).await?;
        }
        let client = self.client.as_ref().ok_or(AnisetteError::Misc)?;
        let state = self.state.as_ref().ok_or(AnisetteError::Misc)?;
        self.check_origin(state)?;
        let data = match client.get_headers(state).await {
            Ok(data) => data,
            Err(AnisetteError::AnisetteNotProvisioned) => {
                // the server no longer knows this state: provisioned again, unless another process did meanwhile
                self.provision_shared(true).await?;
                let client = self.client.as_ref().ok_or(AnisetteError::Misc)?;
                let state = self.state.as_ref().ok_or(AnisetteError::Misc)?;
                self.check_origin(state)?;
                client.get_headers(state).await?
            }
            // iphone-control: propagate network/server errors instead of panicking the thread.
            Err(err) => return Err(err),
        };
        Ok(data.get_headers(self.serial.clone()))
    }

    fn user_agent(&self) -> Option<&str> {
        self.client.as_ref().map(AnisetteClient::user_agent)
    }
}

#[cfg(test)]
mod tests {
    use crate::anisette_headers_provider::AnisetteHeadersProvider;
    use crate::remote_anisette_v3::RemoteAnisetteProviderV3;
    use crate::{AnisetteError, DEFAULT_ANISETTE_URL_V3};
    use log::info;

    #[tokio::test]
    async fn fetch_anisette_remote_v3() -> Result<(), AnisetteError> {
        crate::tests::init_logger();

        let mut provider = RemoteAnisetteProviderV3::new(
            DEFAULT_ANISETTE_URL_V3.to_string(),
            "anisette_test".into(),
            "0".to_string(),
        );
        info!(
            "Remote headers: {:?}",
            (&mut provider as &mut dyn AnisetteHeadersProvider)
                .get_authentication_headers()
                .await?
        );
        Ok(())
    }
}
