//! Apple ID 登录、注册设备、描述文件、签名。
//!
//! 基于 vendor 的 Impactor 组件：`plume_core`（Apple 登录与开发者服务，MPL-2.0）、
//! `plume_store`（账号存储，MIT）、`omnisette`（anisette，MPL-2.0），以及打过权限补丁的 apple-codesign。
//! 签名流程本身在这里重写，修掉了 Impactor 漏签 `.xctest` 的问题（见 [`bundle`]）。
//!
//! 账号目录（数据目录下 `account/`，0700）：`accounts.json`（会话令牌）、`keys/<团队>/key.pem`（开发私钥）、anisette 状态。
//! 几个进程共用它（多个守护进程实例、命令行的 `login`）：写入加锁、原子替换，凭据有代次，anisette 状态记着来源（[`account`]）。
//! 免费账号：描述文件 7 天过期、开发证书 1 年。
//!
//! 证书：每个账号目录有自己的私钥，对应团队里的一张开发证书；同一个团队同时最多两张（免费账号）。没有私钥（新的
//! 数据目录、换了机器）或私钥的证书已不在团队里时，签名会新建一张，满了就先吊销一张旧的，不挑是谁的。证书一被吊销，
//! 用它签的 App 在每台设备上都起不来，而描述文件看上去还有效。所以要能判断设备上的 WDA 是不是本机这把私钥签的
//! （[`AccountDir::local_public_keys`]、[`Profile::signed_with_any`]），本机的证书还在不在（[`Session::own_certificate_listed`]）。

pub mod account;
pub mod bundle;
pub mod ipa;
pub mod profile;

use std::path::{Path, PathBuf};
use std::time::Duration;

use plume_core::{
    AnisetteConfiguration, CertificateIdentity, MobileProvision, SettingsScope, SigningSettings, UnifiedSigner,
    auth::Account as PlumeAccount, developer::DeveloperSession,
};
use plume_store::AccountStore;

pub use plume_core::auth::{TwoFactorAction, TwoFactorMethod, TwoFactorRequest};
pub use profile::Profile;
use rsa::pkcs1::EncodeRsaPublicKey;
use rsa::pkcs8::DecodePrivateKey;

/// Backoff delays before retry attempt 2 and attempt 3 when Anisette or Apple's service hits a transient failure.
pub const SESSION_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];
/// Per-attempt timeout when fetching Anisette headers or establishing a developer session, bounded so up to 3 attempts
/// plus backoff still finish within the daemon's 3-minute session-check timeout.
pub const SESSION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(45);
/// Apple GrandSlam SRP error code returned when Apple refuses an Anisette machine/environment before checking the
/// password ("This action could not be completed due to possible environment mismatch.").
const ENV_MISMATCH_EC: i64 = -29004;
/// Maximum number of fresh in-memory Anisette candidates provisioned and tried after the initial sign-in attempt gets
/// `-29004`. Disk `state.plist` is kept untouched until Apple accepts a candidate, and retries are bounded so bursts
/// do not trip Apple's IP-level provisioning throttling.
const MAX_ENV_MISMATCH_RETRIES: usize = 5;
/// Short pause between candidate provisions after `-29004` (skipped before the first retry so stale states recover
/// immediately).
const ENV_MISMATCH_RETRY_DELAY: Duration = Duration::from_millis(500);

/// 证书（DER）里的公钥（SubjectPublicKeyInfo 的位串，RSA 时是 PKCS#1）。和 plume 认自己证书的比法一样
pub fn certificate_public_key(der: &[u8]) -> Option<Vec<u8>> {
    x509_certificate::X509Certificate::from_der(der).ok().map(|c| c.public_key_data().to_vec())
}

#[derive(Debug, thiserror::Error)]
pub enum SignError {
    #[error("{}", ictl_l10n::tr!("还没有登录 Apple ID：运行 iphone-control login", "Not signed in to an Apple ID yet: run iphone-control login"))]
    NotLoggedIn,
    #[error("{}", ictl_l10n::trf!("Apple ID 会话已失效，需要重新登录（iphone-control login）：{0}", "The Apple ID session expired; sign in again (iphone-control login): {0}", .0))]
    SessionInvalid(String),
    #[error("{}", ictl_l10n::trf!("暂时连不上 Anisette 或苹果服务（可稍后重试）：{0}", "Temporarily unable to reach the Anisette or Apple service (retry later): {0}", .0))]
    Transient(String),
    #[error("{}", ictl_l10n::tr!("账号下没有可用的开发团队", "The account has no usable development team"))]
    NoTeam,
    /// Another process held the account lock for longer than [`account::LOCK_WAIT`]: try again, nothing is wrong
    /// with the session
    #[error("{}", ictl_l10n::tr!("Apple ID 账号正被另一个进程使用（登录、签名），稍后再试", "The Apple ID account is in use by another process (signing in, signing); try again later"))]
    AccountBusy,
    /// The anisette state was provisioned by an older version, with an address it didn't record, and other instances
    /// share the account: it isn't sent anywhere until the user says where it came from
    #[error("{}", ictl_l10n::tr!("Anisette 状态的来源未知（旧版本生成的）：运行 iphone-control login --reprovision-anisette 重新生成；确知它就是用现在的地址生成的，也可以 --confirm-anisette-origin", "Where the anisette state came from is unknown (an older version made it): run iphone-control login --reprovision-anisette to make a new one, or --confirm-anisette-origin if you know it was made with the address configured now"))]
    AnisetteOriginUnknown,
    /// The anisette state was provisioned with another address than the one configured: never sent to this one
    #[error("{}", ictl_l10n::trf!("Anisette 状态是用 {recorded} 生成的，现在配置的是 {configured}：不会发给另一个地址。改回原来的地址，或运行 iphone-control login --reprovision-anisette 用现在的地址重新生成", "The anisette state was made with {recorded}, but {configured} is configured now: it isn't sent to another address. Set the old address again, or run iphone-control login --reprovision-anisette to make a new one with the current address"))]
    AnisetteOriginMismatch { recorded: String, configured: String },
    /// The configured anisette service returned headers that cannot be formatted as valid HTTP headers: a service or
    /// configuration problem, never an expired Apple ID session
    #[error("{}", ictl_l10n::trf!("Anisette 服务返回了无效的请求头（请检查 Anisette 服务配置）：{0}", "The anisette service returned invalid HTTP headers (check your anisette service configuration): {0}", .0))]
    AnisetteHeaderInvalid(String),
    /// The custom CA PEM file configured via `ICTL_ANISETTE_CA` could not be read or contained no valid PEM certificates:
    /// a configuration error, never a transient network glitch or an expired Apple ID session
    #[error("{}", ictl_l10n::trf!("Anisette 自定义 CA 证书配置无效（请检查 ICTL_ANISETTE_CA）：{0}", "Invalid custom CA certificate for Anisette (check ICTL_ANISETTE_CA): {0}", .0))]
    AnisetteCaInvalid(String),
    /// While this login waited (for a verification code), the same Apple ID was signed in again elsewhere, or the
    /// anisette state changed: its result isn't written over the newer one
    #[error("{}", ictl_l10n::tr!("等待验证码期间，同一个 Apple ID 在别处（另一个命令或实例）重新登录过，或者 Anisette 状态变了：这次登录的结果没有写入，以免覆盖更新的凭据；需要的话重新登录", "While this login waited for the verification code, the same Apple ID was signed in again elsewhere (another command or instance), or the anisette state changed: this login's result wasn't written, so the newer credentials aren't overwritten; sign in again if needed"))]
    LoginSuperseded,
    #[error("{}", ictl_l10n::trf!("签名失败：{0}", "Signing failed: {0}", .0))]
    Codesign(ictl_l10n::Text),
    #[error("{}", ictl_l10n::trf!("开发者服务：{0}", "Developer services: {0}", .0))]
    Developer(ictl_l10n::Text),
    #[error("{}", ictl_l10n::trf!("签名结果检查不通过：{0}", "The signed result failed verification: {0}", .0))]
    Verify(ictl_l10n::Text),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl SignError {
    /// Whether this error reflects a transient network, Anisette, or upstream availability problem rather than a
    /// rejected/expired Apple ID session.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_) | Self::AccountBusy)
    }

    /// The configuration or anisette service doesn't let the session be used: nothing is wrong with the session
    /// itself, so it isn't reported as expired
    pub fn is_configuration(&self) -> bool {
        matches!(
            self,
            Self::AnisetteOriginUnknown
                | Self::AnisetteOriginMismatch { .. }
                | Self::AnisetteHeaderInvalid(_)
                | Self::AnisetteCaInvalid(_)
        )
    }
}

/// Returns true when a [`plume_core::Error`] comes from a transient Anisette, network, or upstream availability
/// failure instead of a real Apple ID session expiration or credential rejection.
fn is_transient_plume_error(e: &plume_core::Error) -> bool {
    match e {
        plume_core::Error::Anisette(_) | plume_core::Error::AnisetteExpired(_) => true,
        plume_core::Error::Reqwest(re) => !matches!(re.status().map(|s| s.as_u16()), Some(401 | 403)),
        plume_core::Error::GeneralHttpError { status, .. } => matches!(status, 408 | 429 | 500..=599),
        plume_core::Error::DeveloperApi { http_code: Some(code), .. } => matches!(code, 408 | 429 | 500..=599),
        // `qh_send_request` / `v1_send_request` / GSA auth helpers parse raw response bodies, so a proxy/gateway
        // 502/503 HTML page or unexpected/truncated upstream payload surfaces as Plist/SerdeJson/Parse rather than
        // Reqwest; real Apple session rejections arrive as valid plists/JSON (`DeveloperApi` / `AuthSrpWithMessage`).
        plume_core::Error::Io(_)
        | plume_core::Error::Plist(_)
        | plume_core::Error::SerdeJson(_)
        | plume_core::Error::Parse => true,
        _ => false,
    }
}

fn classify_session_error(e: plume_core::Error) -> SignError {
    if let Some(o) = origin_error(&e) {
        return o;
    }
    if let plume_core::Error::AnisetteHeaderInvalid(msg) = e {
        return SignError::AnisetteHeaderInvalid(msg);
    }
    if is_transient_plume_error(&e) {
        SignError::Transient(e.to_string())
    } else {
        SignError::SessionInvalid(e.to_string())
    }
}

/// Retry `op` up to `delays.len() + 1` times while it returns a transient [`SignError`]. Non-transient errors
/// (such as [`SignError::SessionInvalid`] or [`SignError::NoTeam`]) fail immediately without sleeping.
async fn retry_transient<T, Op, Fut, Sleep, SleepFut>(delays: &[Duration], mut op: Op, mut sleep: Sleep) -> Result<T>
where
    Op: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
    Sleep: FnMut(Duration) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    let total = delays.len() + 1;
    for attempt in 1..=total {
        match op(attempt).await {
            Ok(v) => return Ok(v),
            Err(e) if e.is_transient() && attempt < total => {
                let delay = delays[attempt - 1];
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "Anisette/苹果服务请求临时失败（第 {attempt}/{total} 次），{} 秒后重试：{e}",
                        "Transient Anisette/Apple request failure (attempt {attempt}/{total}), retrying in {} s: {e}",
                        delay.as_secs()
                    )
                );
                sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("loop always returns on attempt == total")
}

/// The anisette provider rejected a configuration error (unknown/mismatched state origin or invalid custom CA PEM):
/// a configuration to fix, never a transient failure or an expired session
fn origin_error(e: &plume_core::Error) -> Option<SignError> {
    match e {
        plume_core::Error::Anisette(omnisette::AnisetteError::OriginMismatch { recorded, configured }) => {
            Some(SignError::AnisetteOriginMismatch { recorded: recorded.clone(), configured: configured.clone() })
        }
        plume_core::Error::Anisette(omnisette::AnisetteError::OriginUnknown) => Some(SignError::AnisetteOriginUnknown),
        plume_core::Error::Anisette(omnisette::AnisetteError::InvalidCa(msg)) => {
            Some(SignError::AnisetteCaInvalid(msg.clone()))
        }
        _ => None,
    }
}

impl From<plume_core::Error> for SignError {
    fn from(e: plume_core::Error) -> Self {
        if let Some(o) = origin_error(&e) {
            return o;
        }
        if is_transient_plume_error(&e) {
            Self::Transient(e.to_string())
        } else {
            Self::Developer(e.to_string().into())
        }
    }
}

impl From<plume_core::AppleCodesignError> for SignError {
    fn from(e: plume_core::AppleCodesignError) -> Self {
        Self::Codesign(e.to_string().into())
    }
}

pub type Result<T> = std::result::Result<T, SignError>;

/// Runs `attempt_login` with `initial`. If Apple refuses the Anisette environment with SRP `-29004`
/// (before checking the password or starting 2FA), provisions up to `max_retries` fresh in-memory candidates
/// and retries without touching `state.plist` on disk; returns the first Apple-accepted candidate state so
/// the caller can commit it atomically before entering interactive 2FA.
async fn start_login_with_env_mismatch_retry<T, P, PFut, A, AFut, S, SFut>(
    initial: T,
    max_retries: usize,
    retry_delay: Duration,
    mut provision_candidate: P,
    mut attempt_login: A,
    mut sleep: S,
) -> Result<(T, plume_core::auth::LoginState, Option<omnisette::remote_anisette_v3::AnisetteState>)>
where
    P: FnMut(usize) -> PFut,
    PFut: std::future::Future<Output = Result<(omnisette::remote_anisette_v3::AnisetteState, T)>>,
    A: FnMut(T) -> AFut,
    AFut: std::future::Future<Output = std::result::Result<(T, plume_core::auth::LoginState), plume_core::Error>>,
    S: FnMut(Duration) -> SFut,
    SFut: std::future::Future<Output = ()>,
{
    let initial_msg = match attempt_login(initial).await {
        Ok((acct, state)) => return Ok((acct, state, None)),
        Err(plume_core::Error::AuthSrpWithMessage(ENV_MISMATCH_EC, msg)) => msg,
        Err(e) => return Err(SignError::from(e)),
    };

    let mut last_env_msg = initial_msg;
    let mut last_transient: Option<SignError> = None;
    for attempt in 1..=max_retries {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "苹果拒绝了当前 Anisette 身份（SRP {ENV_MISMATCH_EC}），正在重新生成候选身份并重试（第 {attempt}/{max_retries} 次）",
                "Apple refused the Anisette identity (SRP {ENV_MISMATCH_EC}); provisioning a fresh candidate to retry (attempt {attempt}/{max_retries})"
            )
        );
        if attempt > 1 && !retry_delay.is_zero() {
            sleep(retry_delay).await;
        }
        let (cand_state, cand_account) = match provision_candidate(attempt).await {
            Ok(pair) => pair,
            Err(e) if e.is_configuration() => return Err(e),
            Err(e) => {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "重新生成 Anisette 候选身份失败（第 {attempt}/{max_retries} 次）：{e}",
                        "Provisioning candidate Anisette identity failed (attempt {attempt}/{max_retries}): {e}"
                    )
                );
                last_transient = Some(e);
                continue;
            }
        };
        match attempt_login(cand_account).await {
            Ok((acct, state)) => return Ok((acct, state, Some(cand_state))),
            Err(plume_core::Error::AuthSrpWithMessage(ENV_MISMATCH_EC, msg)) => {
                last_env_msg = msg;
                last_transient = None;
            }
            Err(e) => return Err(SignError::from(e)),
        }
    }

    if let Some(transient) = last_transient {
        Err(transient)
    } else {
        Err(SignError::from(plume_core::Error::AuthSrpWithMessage(ENV_MISMATCH_EC, last_env_msg)))
    }
}

/// 账号目录及 anisette 设置
#[derive(Debug, Clone)]
pub struct AccountDir {
    pub dir: PathBuf,
    /// 自建 anisette 服务地址；None 用 Impactor 的默认（第三方）服务
    pub anisette_url: Option<String>,
    /// 自建 HTTPS/WSS anisette 服务的可选自定义 CA PEM 文件路径（`ICTL_ANISETTE_CA`）；仅信任用于连接 anisette 服务，不扩大苹果端点信任根
    pub anisette_ca: Option<PathBuf>,
    /// Other instances share this account: an anisette state of unknown origin isn't used ([`account`])
    pub require_known_origin: bool,
}

impl AccountDir {
    fn store_path(&self) -> PathBuf {
        self.dir.join("accounts.json")
    }

    fn anisette(&self) -> AnisetteConfiguration {
        // the origin is checked again by the provider on the very state it sends ([`account`])
        let mut c = AnisetteConfiguration::default()
            .set_configuration_path(self.dir.clone())
            .set_require_known_origin(self.require_known_origin);
        // 启用的是 v3 provider，它只看 v3 地址；原来设的是用不到的 v1 地址，自建服务不生效
        if let Some(url) = &self.anisette_url {
            c = c.set_anisette_url_v3(url.clone());
        }
        if let Some(ca) = &self.anisette_ca {
            c = c.set_anisette_ca(ca.clone());
        }
        c
    }

    async fn fetch_anisette_with<Sleep, SleepFut>(
        &self,
        delays: &[Duration],
        attempt_timeout: Duration,
        sleep: Sleep,
    ) -> Result<plume_core::auth::anisette_data::AnisetteData>
    where
        Sleep: FnMut(Duration) -> SleepFut,
        SleepFut: std::future::Future<Output = ()>,
    {
        retry_transient(
            delays,
            |_attempt| async {
                let cfg = self.anisette();
                match tokio::time::timeout(attempt_timeout, plume_core::auth::anisette_data::AnisetteData::new(cfg))
                    .await
                {
                    Ok(Ok(data)) => Ok(data),
                    Ok(Err(e)) => Err(SignError::from(e)),
                    Err(_) => Err(SignError::Transient(format!(
                        "Anisette request timed out after {} s",
                        attempt_timeout.as_secs()
                    ))),
                }
            },
            sleep,
        )
        .await
    }

    /// 交互式登录。`two_factor` 在需要验证码时被调用（可在里面读终端输入）。成功后会话写入 `accounts.json`。
    pub async fn login(
        &self,
        email: &str,
        password: &str,
        two_factor: impl Fn(TwoFactorRequest) -> std::result::Result<TwoFactorAction, String>,
    ) -> Result<String> {
        restrict_dir(&self.dir)?;
        self.check_origin()?;
        // what this Apple ID's credentials are before (another login may replace them while this one waits)
        let before = self.credentials_of(email)?;
        // the anisette state is provisioned, if it has to be, under its own lock (omnisette's state_file); with it,
        // the state this request used: its content, not only where it came from (provisioned again with the same
        // address is another state)
        let (anisette, mut origin) = self
            .with_state_used(|| {
                self.fetch_anisette_with(&SESSION_RETRY_DELAYS, SESSION_ATTEMPT_TIMEOUT, tokio::time::sleep)
            })
            .await?;
        let initial_account = PlumeAccount::new_with_anisette(anisette)?;
        let cfg = self.anisette();
        let url = cfg.anisette_url_v3().clone();
        let ca = self.anisette_ca.clone();
        let serial = cfg.macos_serial().to_owned();
        let client_cell: std::sync::Arc<tokio::sync::OnceCell<omnisette::remote_anisette_v3::AnisetteClient>> =
            std::sync::Arc::new(tokio::sync::OnceCell::new());
        // not under the account lock: 2FA waits for the user to type a verification code
        let (mut account, initial_state, accepted_candidate) = start_login_with_env_mismatch_retry(
            initial_account,
            MAX_ENV_MISMATCH_RETRIES,
            ENV_MISMATCH_RETRY_DELAY,
            |_attempt| {
                let url = url.clone();
                let ca = ca.clone();
                let serial = serial.clone();
                let cfg = cfg.clone();
                let client_cell = std::sync::Arc::clone(&client_cell);
                async move {
                    let fut = async {
                        let client = client_cell
                            .get_or_try_init(|| async {
                                omnisette::remote_anisette_v3::AnisetteClient::new_with_ca(
                                    url,
                                    ca.as_deref(),
                                    omnisette::remote_anisette_v3::REQUEST_CONNECT_TIMEOUT,
                                )
                                .await
                                .map(|c| c.with_serial(serial))
                                .map_err(|e| SignError::from(plume_core::Error::Anisette(e)))
                            })
                            .await?;
                        let (state, headers, user_agent) = client
                            .provision_candidate()
                            .await
                            .map_err(|e| SignError::from(plume_core::Error::Anisette(e)))?;
                        let data =
                            plume_core::auth::anisette_data::AnisetteData::from_parts(headers, Some(user_agent), cfg);
                        let cand_account = PlumeAccount::new_with_anisette(data)?;
                        Ok::<_, SignError>((state, cand_account))
                    };
                    match tokio::time::timeout(SESSION_ATTEMPT_TIMEOUT, fut).await {
                        Ok(res) => res,
                        Err(_) => Err(SignError::Transient(format!(
                            "Anisette candidate provisioning timed out after {} s",
                            SESSION_ATTEMPT_TIMEOUT.as_secs()
                        ))),
                    }
                }
            },
            |mut acct| async move {
                let state = acct.login_email_pass(email, password).await?;
                Ok((acct, state))
            },
            tokio::time::sleep,
        )
        .await?;
        if let Some(cand_state) = accepted_candidate {
            // Persist the Apple-accepted candidate atomically before interactive 2FA so mid-2FA
            // `AnisetteData::refresh()` (>60 s) and subsequent `DeveloperSession` reuse the same machine. A login
            // superseded meanwhile (another one accepted a candidate, or the credentials moved on) is refused here
            // instead of replacing that newer state, which would leave it paired with the newer tokens.
            origin = self.commit_candidate_state(&cand_state, email, &before, &origin).await?;
        }
        account.finish_login_from_state(email, password, initial_state, two_factor).await?;
        let gsa = plume_store::account_from_session(email.to_owned(), account).await?;
        self.commit_login(gsa, &before, &origin).await?;
        Ok(email.to_owned())
    }

    /// An Apple ID's credentials on disk now, as a login compares them: its ADSID and GS token
    fn credentials_of(&self, email: &str) -> Result<Option<(String, String)>> {
        let store = AccountStore::load_sync(&Some(self.store_path()))
            .map_err(|e| SignError::Developer(e.to_string().into()))?;
        Ok(store.get_account(email).map(|a| (a.adsid().clone(), a.xcode_gs_token().clone())))
    }

    /// A login's result merged into the credentials as they are on disk now, under the account lock, then counted.
    /// The same Apple ID changed since the login began (signed in again elsewhere), or the anisette state it used:
    /// refused, the newer one kept. Other Apple IDs merge as they are
    async fn commit_login(
        &self,
        gsa: plume_store::GsaAccount,
        before: &Option<(String, String)>,
        origin: &account::StateIdentity,
    ) -> Result<()> {
        // the account lock, then the state's (the order everything takes them in): nothing provisions the state
        // while it is compared and the credentials written
        let _lock = self.lock().await?;
        let _state = omnisette::state_file::hold(&self.dir).await.map_err(|e| SignError::Transient(e.to_string()))?;
        if self.credentials_of(gsa.email())? != *before || self.anisette_identity()? != *origin {
            return Err(SignError::LoginSuperseded);
        }
        let mut store = AccountStore::load_sync(&Some(self.store_path()))
            .map_err(|e| SignError::Developer(e.to_string().into()))?;
        store.accounts_add_sync(gsa).map_err(|e| SignError::Developer(e.to_string().into()))?;
        self.commit_locked()?;
        restrict_tree(&self.dir)?;
        Ok(())
    }

    /// 本机签名私钥（`keys/<团队>/key.pem`）的公钥，PKCS#1 DER，可以和 [`certificate_public_key`] 比。还没签过名时为空
    pub fn local_public_keys(&self) -> Vec<Vec<u8>> {
        let Ok(dirs) = std::fs::read_dir(self.dir.join("keys")) else { return Vec::new() };
        dirs.flatten()
            .filter_map(|e| {
                let pem = std::fs::read_to_string(e.path().join("key.pem")).ok()?;
                let key = rsa::PrivateKey::from_pkcs8_pem(&pem).ok()?;
                Some(key.to_public_key().to_pkcs1_der().ok()?.as_bytes().to_vec())
            })
            .collect()
    }

    /// 当前选中账号的邮箱
    pub async fn selected_email(&self) -> Result<String> {
        let store = AccountStore::load(&Some(self.store_path()))
            .await
            .map_err(|e| SignError::Developer(e.to_string().into()))?;
        store.selected_account().map(|a| a.email().clone()).ok_or(SignError::NotLoggedIn)
    }

    /// 用保存的令牌恢复会话，取第一个团队；对 Anisette / 苹果服务的瞬断做有限次退避重试，避免单次抖动误判会话失效
    pub async fn session(&self) -> Result<Session> {
        restrict_dir(&self.dir)?;
        restrict_tree(&self.dir)?;
        self.check_origin()?;
        let store = AccountStore::load(&Some(self.store_path()))
            .await
            .map_err(|e| SignError::Developer(e.to_string().into()))?;
        let acct = store.selected_account().ok_or(SignError::NotLoggedIn)?.clone();
        let adsid = acct.adsid().clone();
        let gs_token = acct.xcode_gs_token().clone();
        retry_transient(
            &SESSION_RETRY_DELAYS,
            |_attempt| async {
                match tokio::time::timeout(SESSION_ATTEMPT_TIMEOUT, self.connect_session(&adsid, &gs_token)).await {
                    Ok(res) => res,
                    Err(_) => Err(SignError::Transient(format!(
                        "session request timed out after {} s",
                        SESSION_ATTEMPT_TIMEOUT.as_secs()
                    ))),
                }
            },
            tokio::time::sleep,
        )
        .await
    }

    async fn connect_session(&self, adsid: &str, gs_token: &str) -> Result<Session> {
        let inner = DeveloperSession::new(adsid.to_owned(), gs_token.to_owned(), self.anisette())
            .await
            .map_err(classify_session_error)?;
        let teams = inner.qh_list_teams().await.map_err(classify_session_error)?.teams;
        let team_id = teams.first().map(|t| t.team_id.clone()).ok_or(SignError::NoTeam)?;
        Ok(Session { inner, team_id, dir: self.clone() })
    }
}

/// 已登录的开发者会话
pub struct Session {
    inner: DeveloperSession,
    pub team_id: String,
    dir: AccountDir,
}

/// 一次签名的结果
#[derive(Debug, Clone)]
pub struct Signed {
    pub team_id: String,
    pub bundle_id: String,
    pub profile: Profile,
    /// 这次新建了签名证书（本机没有私钥，或私钥的证书已不在团队里）：别处用旧证书签的 App 不受影响，除非也吊销了
    pub new_certificate: bool,
    /// 新建时团队里的证书满了，吊销了一张旧的：用它签的 App 在所有设备上都起不来了，要重签
    pub revoked_certificate: bool,
}

impl Session {
    /// 本机的签名证书还在不在团队里（吊销了的不再列出）。本机还没有私钥时为 None
    pub async fn own_certificate_listed(&self) -> Result<Option<bool>> {
        let keys = self.dir.local_public_keys();
        if keys.is_empty() {
            return Ok(None);
        }
        let certs = self.inner.qh_list_certs(&self.team_id).await?.certificates;
        Ok(Some(
            certs
                .iter()
                .filter_map(|c| c.cert_content.as_ref())
                .filter_map(|d| certificate_public_key(d.as_ref()))
                .any(|k| keys.contains(&k)),
        ))
    }

    /// 把设备注册到团队（已注册则跳过）
    pub async fn ensure_device(&self, udid: &str, name: &str) -> Result<()> {
        self.inner.qh_ensure_device(&self.team_id, &name.to_owned(), &udid.to_owned()).await?;
        Ok(())
    }

    /// 签名 .ipa：Bundle ID 改成 `<原 ID>.<团队 ID>`（免费账号不能用别人的 ID），申请描述文件，深度优先签名所有嵌套 bundle。
    /// 签好后自检（每个嵌套 bundle 都有 `_CodeSignature`、描述文件含这台手机且带 get-task-allow）。
    pub async fn sign_ipa(&self, input: &Path, output: &Path, udid: &str) -> Result<Signed> {
        // removed however this ends, also when the caller gives up waiting and drops it
        let work = WorkDir(std::env::temp_dir().join(format!("ictl-sign-{}", uuid::Uuid::new_v4())));
        let result = self.sign_in(&work.0, input, output, udid).await;
        // a key written on the way is locked down even when signing failed after it
        let _ = restrict_tree(&self.dir.dir);
        result
    }

    async fn sign_in(&self, work: &Path, input: &Path, output: &Path, udid: &str) -> Result<Signed> {
        let app = ipa::unpack(input, work)?;
        let bundles = bundle::collect_sorted(&app)?;
        let main =
            bundles.last().cloned().ok_or_else(|| SignError::Codesign(ictl_l10n::text!("空的 .app", "empty .app")))?;
        let orig = main.identifier().ok_or_else(|| {
            SignError::Codesign(ictl_l10n::text!(
                "主程序没有 CFBundleIdentifier",
                "the main executable has no CFBundleIdentifier"
            ))
        })?;
        let team = &self.team_id;
        let new_id = if orig.ends_with(&format!(".{team}")) { orig.clone() } else { format!("{orig}.{team}") };

        // 证书必须在申请描述文件之前定下来：本地没有私钥时这里会吊销旧证书、新建一张，
        // 而描述文件只包含生成那一刻团队里有效的证书，先拿描述文件会装不上（0xe8008015）。
        // 证书满了要吊销旧的之前 plume 调这个回调（返回 true 继续），记下来告诉调用方
        let mut revoked_certificate = false;
        let mut on_reset = || {
            revoked_certificate = true;
            true
        };
        // a new signing key may be written: under the account lock, as long as the certificate takes
        let lock = self.dir.lock().await?;
        let cert = CertificateIdentity::new_with_session(
            &self.inner,
            self.dir.dir.clone(),
            None,
            team,
            false,
            Some(&mut on_reset),
        )
        .await?;
        // a new certificate's private key was just written with the default umask (0644): locked down now, not after
        // the whole package is signed
        restrict_tree(&self.dir.dir)?;
        drop(lock);
        let new_certificate = cert.new;
        if new_certificate {
            tracing::warn!(
                "{}",
                ictl_l10n::log_tr!(
                    "新建了签名证书（本机没有私钥，或它的证书已不在团队里）",
                    "Created a new signing certificate (no local key, or its certificate is no longer in the team)"
                )
            );
        }

        // 只有带 entitlements 的 bundle（App/扩展）需要换 ID 并申请描述文件；WDA 里只有主程序一个
        let mut profiles = Vec::new();
        for b in bundles.iter().filter(|b| b.kind.has_entitlements()) {
            let id = b.identifier().unwrap_or_default().replace(&orig, &new_id);
            b.set_identifier(&id)?;
            let name = b.name().unwrap_or_else(|| id.clone());
            self.inner.qh_ensure_app_id(team, &name, &id).await?;
            let app_id = self.inner.qh_get_app_id(team, &id).await?.ok_or_else(|| {
                SignError::Developer(ictl_l10n::textf!(
                    "刚创建的 App ID {id} 查不到",
                    "The App ID {id} that was just created can't be found"
                ))
            })?;
            let data = self.inner.qh_get_profile(team, &app_id.app_id_id).await?.provisioning_profile.encoded_profile;
            let data: Vec<u8> = data.as_ref().to_vec();
            // 合并 entitlements 后在下面签名前写进 bundle
            profiles.push((b.dir.clone(), MobileProvision::load_with_bytes(data)?));
        }

        for b in bundles.iter().filter(|b| b.kind.should_be_signed()) {
            let mut settings = SigningSettings::default();
            cert.load_into_signing_settings(&mut settings)?;
            settings.set_for_notarization(false);
            settings.set_shallow(true);
            if let Some((_, prov)) = profiles.iter_mut().find(|(d, _)| *d == b.dir) {
                if let (Some(exe), Some(id)) = (b.executable(), b.identifier())
                    && let Err(e) = prov.merge_entitlements(b.dir.join(exe), &id)
                {
                    tracing::warn!(
                        "{}",
                        ictl_l10n::log_trf!(
                            "合并 {} 的 entitlements 失败，只用描述文件里的：{e}",
                            "Merging the entitlements of {} failed, using only those from the provisioning profile: {e}",
                            b.dir.display()
                        )
                    );
                }
                std::fs::write(b.dir.join("embedded.mobileprovision"), &prov.data)?;
                let xml = String::from_utf8_lossy(&prov.entitlements_as_bytes()?).into_owned();
                settings.set_entitlements_xml(SettingsScope::Main, xml)?;
            }
            tracing::info!("{}", ictl_l10n::log_trf!("签名 {}", "Signing {}", b.dir.display()));
            UnifiedSigner::new(settings).sign_path_in_place(&b.dir)?;
        }
        if let Some(key) = &cert.key {
            key.finish()?;
        }
        // 证书新建时 plume 按默认 umask 写私钥（0644），收紧
        restrict_tree(&self.dir.dir)?;

        let profile = verify_signed(&app, udid, cert.cert.as_ref().map(|c| c.constructed_data()))?;
        ipa::pack(work, output)?;
        Ok(Signed { team_id: team.clone(), bundle_id: new_id, profile, new_certificate, revoked_certificate })
    }
}

/// 签名后自检：每个要签名的嵌套 bundle 都要有 `_CodeSignature/CodeResources`（`.xctest` 漏签会在这里暴露），
/// 主程序的描述文件包含这台手机、带 get-task-allow（XCTest 要能附加调试）。
pub fn verify_signed(app_dir: &Path, udid: &str, signing_cert: Option<&[u8]>) -> Result<Profile> {
    for b in bundle::collect_sorted(app_dir)? {
        if matches!(b.kind, bundle::BundleType::Unknown | bundle::BundleType::Dylib) {
            continue;
        }
        if !b.dir.join("_CodeSignature/CodeResources").is_file() {
            return Err(SignError::Verify(ictl_l10n::textf!("{} 没有签名", "{} is not signed", b.dir.display())));
        }
    }
    let p = Profile::load(&app_dir.join("embedded.mobileprovision")).ok_or_else(|| {
        SignError::Verify(ictl_l10n::text!(
            "主程序没有可解析的 embedded.mobileprovision",
            "the main executable has no readable embedded.mobileprovision"
        ))
    })?;
    if !p.devices.iter().any(|d| d == udid) {
        return Err(SignError::Verify(ictl_l10n::text!(
            "描述文件里没有这台手机，先注册设备",
            "this phone is not in the provisioning profile; register the device first"
        )));
    }
    if !p.get_task_allow {
        return Err(SignError::Verify(ictl_l10n::text!(
            "描述文件不带 get-task-allow，WDA 起不来",
            "the provisioning profile lacks get-task-allow, WDA won't start"
        )));
    }
    if let Some(der) = signing_cert
        && !p.certificates.iter().any(|c| c == der)
    {
        return Err(SignError::Verify(ictl_l10n::text!(
            "描述文件里没有签名用的证书（证书在描述文件生成后才换过），手机会拒装",
            "the provisioning profile doesn't contain the signing certificate (the certificate changed after the profile was created); the phone would refuse to install it"
        )));
    }
    Ok(p)
}

/// [`Session::sign_ipa`]'s scratch directory, removed when dropped
struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn restrict_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    ictl_fs::restrict_dir(dir)
}

/// 账号目录下的子目录 0700、文件 0600（里面有会话令牌和开发私钥）
fn restrict_tree(dir: &Path) -> std::io::Result<()> {
    use ictl_fs::unixfs::PermissionsExt;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o700))?;
            restrict_tree(&entry.path())?;
        } else if ft.is_file() {
            std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 自建 anisette 服务地址与自定义 CA 路径要落到 v3 provider 实际读的字段上（原来设到 v1 字段，不生效）
    #[test]
    fn custom_anisette_url_reaches_v3_provider() {
        let dir = AccountDir {
            dir: PathBuf::from("/tmp/x"),
            anisette_url: Some("https://ani.example.com".into()),
            anisette_ca: Some(PathBuf::from("/tmp/anisette-ca.pem")),
            require_known_origin: false,
        };
        let cfg = dir.anisette();
        assert_eq!(cfg.anisette_url_v3(), "https://ani.example.com");
        assert_eq!(cfg.anisette_ca(), Some(Path::new("/tmp/anisette-ca.pem")));
        let default = AccountDir {
            dir: PathBuf::from("/tmp/x"),
            anisette_url: None,
            anisette_ca: None,
            require_known_origin: false,
        };
        assert_eq!(default.anisette().anisette_url_v3(), "https://mac-ani.jkcoxson.com");
        assert_eq!(default.anisette().anisette_ca(), None);
    }

    /// 取 anisette 头只有名字不分大小写，值要原样发：`X-MMe-Client-Info` 里的 `Mac OS X` 变成小写，
    /// 苹果 GSA 直接回 403，登录失败（#171）。plume_core 在 vendor 里、不在 workspace，测试放在这里才会在 CI 跑
    #[test]
    fn anisette_header_values_keep_their_case() {
        use plume_core::auth::anisette_data::AnisetteData;
        let anisette = AnisetteData {
            base_headers: std::collections::HashMap::from([
                (
                    "X-Mme-Client-Info".to_owned(),
                    "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.dt.Xcode/3594.4.19)>"
                        .to_owned(),
                ),
                ("X-Apple-Locale".to_owned(), "en_US".to_owned()),
            ]),
            user_agent: None,
            generated_at: SystemTime::now(),
            config: AnisetteConfiguration::default(),
        };
        assert_eq!(
            anisette.get_header("x-mme-client-info").unwrap(),
            "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
        );
        assert_eq!(anisette.get_header("x-apple-locale").unwrap(), "en_US");
        assert_eq!(anisette.get_header("X-Apple-Locale").unwrap(), "en_US");
    }
    use std::time::SystemTime;

    /// The scratch directory goes with the guard, also when the signing future is dropped (a caller's timeout)
    #[test]
    fn the_scratch_directory_is_removed_when_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        std::fs::create_dir_all(dir.join("Payload/X.app")).unwrap();
        drop(WorkDir(dir.clone()));
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn account_tree_is_locked_down() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("keys/TEAM")).unwrap();
        std::fs::write(root.join("keys/TEAM/key.pem"), b"k").unwrap();
        std::fs::set_permissions(root.join("keys/TEAM/key.pem"), std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_tree(root).unwrap();
        let mode = |p: &str| std::fs::metadata(root.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("keys/TEAM/key.pem"), 0o600);
        assert_eq!(mode("keys"), 0o700);
    }

    fn signed_fake(root: &Path, sign_xctest: bool, devices: &[&str]) -> PathBuf {
        let app = bundle::tests::fake_wda(root);
        let mut dirs =
            vec![app.clone(), app.join("PlugIns/WebDriverAgentRunner.xctest/Frameworks/WebDriverAgentLib.framework")];
        if sign_xctest {
            dirs.push(app.join("PlugIns/WebDriverAgentRunner.xctest"));
        }
        for d in dirs {
            std::fs::create_dir_all(d.join("_CodeSignature")).unwrap();
            std::fs::write(d.join("_CodeSignature/CodeResources"), b"x").unwrap();
        }
        let exp = SystemTime::now() + Duration::from_secs(7 * 86400);
        std::fs::write(app.join("embedded.mobileprovision"), profile::tests::fake(exp, devices)).unwrap();
        app
    }

    #[test]
    fn verify_catches_unsigned_xctest() {
        let tmp = tempfile::tempdir().unwrap();
        let app = signed_fake(tmp.path(), false, &["UDID-1"]);
        let err = verify_signed(&app, "UDID-1", None).unwrap_err().to_string();
        assert!(err.contains(".xctest"), "{err}");
    }

    #[test]
    fn verify_passes_and_checks_device() {
        let tmp = tempfile::tempdir().unwrap();
        let app = signed_fake(tmp.path(), true, &["UDID-1"]);
        assert!(verify_signed(&app, "UDID-1", Some(b"CERT-A")).is_ok());
        assert!(
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || verify_signed(&app, "UDID-2", None).unwrap_err().to_string())
                .contains("没有这台手机")
        );
        // 描述文件生成后证书被换掉（本地无私钥时 plume 会吊销重建）
        let cert_err =
            ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || verify_signed(&app, "UDID-1", Some(b"CERT-B")).unwrap_err());
        assert!(ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || cert_err.to_string()).contains("签名用的证书"));
        let en = ictl_l10n::with_lang(ictl_l10n::Lang::En, || cert_err.to_string());
        assert!(en.contains("The signed result failed verification:") && en.contains("signing certificate"), "{en}");
    }

    /// 现场生成一把 RSA 私钥（PKCS#8 PEM）和用它自签的证书（DER）。dev 构建里大数运算开了优化（工作区 Cargo.toml），
    /// 生成 2048 位密钥不到一秒；仓库里不放私钥文件
    fn key_and_cert() -> (String, Vec<u8>) {
        use rsa::pkcs8::EncodePrivateKey;
        let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
        let pair =
            x509_certificate::InMemorySigningKeyPair::from_pkcs8_der(key.to_pkcs8_der().unwrap().as_bytes()).unwrap();
        let mut b = x509_certificate::X509CertificateBuilder::default();
        b.subject().append_common_name_utf8_string("ictl-sign test").unwrap();
        let cert = b.create_with_key_pair(&pair).unwrap().encode_der().unwrap();
        (key.to_pkcs8_pem(Default::default()).unwrap().to_string(), cert)
    }

    /// 设备上 WDA 的描述文件里有没有本机私钥的证书：iPad 上那份是别处签的（本机的证书是后来才建的），里面没有
    #[test]
    fn tells_whether_a_profile_has_this_machines_certificate() {
        let (pem, mine) = key_and_cert();
        let (_, other) = key_and_cert();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("keys/TEAM1")).unwrap();
        std::fs::write(root.join("keys/TEAM1/key.pem"), pem).unwrap();
        let acct = AccountDir { dir: root.clone(), anisette_url: None, anisette_ca: None, require_known_origin: false };
        let keys = acct.local_public_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(certificate_public_key(&mine).as_ref(), Some(&keys[0]), "the same comparison plume uses");
        assert_ne!(certificate_public_key(&other).as_ref(), Some(&keys[0]));
        let profile = |certs: Vec<Vec<u8>>| Profile {
            expires: SystemTime::now(),
            devices: vec![],
            get_task_allow: true,
            application_identifier: String::new(),
            certificates: certs,
        };
        assert!(!profile(vec![other.clone()]).signed_with_any(&keys), "signed elsewhere");
        assert!(profile(vec![other, mine]).signed_with_any(&keys), "lists every certificate valid at the time");
        assert!(!profile(vec![b"not a certificate".to_vec()]).signed_with_any(&keys));
        let none = AccountDir {
            dir: root.join("nothing"),
            anisette_url: None,
            anisette_ca: None,
            require_known_origin: false,
        };
        assert!(none.local_public_keys().is_empty(), "never signed here");
    }

    #[test]
    fn plume_error_classification_separates_transient_from_session_invalid() {
        let transient_cases = vec![
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 408 },
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 429 },
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 502 },
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 503 },
            plume_core::Error::DeveloperApi {
                url: "https://developerservices2.apple.com".into(),
                result_code: 500,
                http_code: Some(503),
                message: "Service Unavailable".into(),
            },
            plume_core::Error::DeveloperApi {
                url: "https://developerservices2.apple.com".into(),
                result_code: 429,
                http_code: Some(429),
                message: "Too Many Requests".into(),
            },
            plume_core::Error::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")),
            plume_core::Error::Plist(
                plist::from_bytes::<plist::Dictionary>(b"<html>502 Bad Gateway</html>").unwrap_err(),
            ),
            plume_core::Error::SerdeJson(serde_json::from_str::<serde_json::Value>("<html>503</html>").unwrap_err()),
            plume_core::Error::Parse,
        ];
        for err in transient_cases {
            assert!(is_transient_plume_error(&err), "expected transient: {err}");
            let classified = classify_session_error(err);
            assert!(matches!(classified, SignError::Transient(_)), "expected Transient, got {classified:?}");
            assert!(classified.is_transient());
        }

        let invalid_cases = vec![
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 401 },
            plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 403 },
            plume_core::Error::DeveloperApi {
                url: "https://developerservices2.apple.com".into(),
                result_code: 1100,
                http_code: Some(200),
                message: "Your session has expired. Please log in.".into(),
            },
            plume_core::Error::DeveloperApi {
                url: "https://developerservices2.apple.com".into(),
                result_code: 22411,
                http_code: None,
                message: "Unauthorized".into(),
            },
            plume_core::Error::DeveloperSessionRequestFailed,
            plume_core::Error::AuthSrpWithMessage(-20101, "Invalid credentials".into()),
            plume_core::Error::Bad2faCode,
        ];
        for err in invalid_cases {
            assert!(!is_transient_plume_error(&err), "expected non-transient: {err}");
            let classified = classify_session_error(err);
            assert!(matches!(classified, SignError::SessionInvalid(_)), "expected SessionInvalid, got {classified:?}");
            assert!(!classified.is_transient());
        }

        let dev_err = SignError::from(plume_core::Error::DeveloperApi {
            url: "https://developerservices2.apple.com".into(),
            result_code: 9401,
            http_code: Some(200),
            message: "App ID limit reached".into(),
        });
        assert!(matches!(dev_err, SignError::Developer(_)));
        let transient_from =
            SignError::from(plume_core::Error::GeneralHttpError { url: "https://example.com".into(), status: 502 });
        assert!(matches!(transient_from, SignError::Transient(_)));
        ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
            assert!(transient_from.to_string().contains("暂时连不上 Anisette 或苹果服务"));
        });
        ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
            assert!(transient_from.to_string().contains("Temporarily unable to reach the Anisette or Apple service"));
        });
    }

    #[tokio::test]
    async fn retry_transient_backs_off_recovers_and_skips_non_transient_errors() {
        use std::cell::RefCell;

        // Recovers on attempt 3 after two transient failures.
        let slept = RefCell::new(Vec::new());
        let attempts = RefCell::new(0usize);
        let ok = retry_transient(
            &SESSION_RETRY_DELAYS,
            |n| {
                *attempts.borrow_mut() += 1;
                async move { if n < 3 { Err(SignError::Transient(format!("glitch {n}"))) } else { Ok("recovered") } }
            },
            |d| {
                slept.borrow_mut().push(d);
                async {}
            },
        )
        .await
        .unwrap();
        assert_eq!(ok, "recovered");
        assert_eq!(*attempts.borrow(), 3);
        assert_eq!(&*slept.borrow(), &SESSION_RETRY_DELAYS);

        // Exhausts all 3 attempts on persistent transient failures.
        slept.borrow_mut().clear();
        *attempts.borrow_mut() = 0;
        let err = retry_transient::<(), _, _, _, _>(
            &SESSION_RETRY_DELAYS,
            |n| {
                *attempts.borrow_mut() += 1;
                async move { Err(SignError::Transient(format!("down {n}"))) }
            },
            |d| {
                slept.borrow_mut().push(d);
                async {}
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SignError::Transient(ref m) if m == "down 3"), "{err:?}");
        assert_eq!(*attempts.borrow(), 3);
        assert_eq!(&*slept.borrow(), &SESSION_RETRY_DELAYS);

        // Non-transient errors fail immediately without sleeping or retrying.
        for make_err in
            [|| SignError::SessionInvalid("expired".into()), || SignError::NoTeam, || SignError::NotLoggedIn]
        {
            slept.borrow_mut().clear();
            *attempts.borrow_mut() = 0;
            let err = retry_transient::<(), _, _, _, _>(
                &SESSION_RETRY_DELAYS,
                |_n| {
                    *attempts.borrow_mut() += 1;
                    let e = make_err();
                    async move { Err(e) }
                },
                |d| {
                    slept.borrow_mut().push(d);
                    async {}
                },
            )
            .await
            .unwrap_err();
            assert!(!err.is_transient(), "{err:?}");
            assert_eq!(*attempts.borrow(), 1);
            assert!(slept.borrow().is_empty());
        }
    }

    /// Write a pre-provisioned SideStore Anisette v3 `state.plist` so local mock tests exercise `/v3/client_info`
    /// and `/v3/get_headers` without touching Apple's live GSA servers.
    fn write_provisioned_anisette_state(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let mut dict = plist::Dictionary::new();
        dict.insert("keychain_identifier".into(), plist::Value::Data(vec![0x11; 16]));
        dict.insert("adi_pb".into(), plist::Value::Data(vec![0x22; 32]));
        plist::to_file_xml(dir.join("state.plist"), &plist::Value::Dictionary(dict)).unwrap();
    }

    async fn read_http_request_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > 8192 {
                break buf.len();
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end.saturating_add(content_len) {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        head
    }

    async fn write_http_response(stream: &mut tokio::net::TcpStream, status: &str, content_type: &str, body: &str) {
        use tokio::io::AsyncWriteExt;
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    fn install_ring_provider() {
        // rustls 0.23.48+ deprecated ring::default_provider (no PQ support); intentionally kept per Cargo.toml.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[tokio::test]
    async fn anisette_v3_transient_client_info_glitch_recovers_via_retry() {
        install_ring_provider();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut client_info_hits = 0usize;
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request_head(&mut stream).await;
                if req.starts_with("GET /v3/client_info ") {
                    client_info_hits += 1;
                    if client_info_hits == 1 {
                        write_http_response(&mut stream, "502 Bad Gateway", "text/html", "<html>502</html>").await;
                    } else {
                        let body = r#"{"client_info":"<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.dt.Xcode/3594.4.19)>","user_agent":"akd/1.0"}"#;
                        write_http_response(&mut stream, "200 OK", "application/json", body).await;
                    }
                } else if req.starts_with("POST /v3/get_headers ") {
                    let body = r#"{"result":"Headers","X-Apple-I-MD-M":"MID","X-Apple-I-MD":"OTP","X-Apple-I-MD-RINFO":"17106176"}"#;
                    write_http_response(&mut stream, "200 OK", "application/json", body).await;
                    break;
                }
            }
        });

        // Trailing slash verifies URL normalization in omnisette as well.
        let acct = AccountDir {
            dir: dir.clone(),
            anisette_url: Some(format!("http://{addr}/")),
            anisette_ca: None,
            require_known_origin: false,
        };
        let slept = std::cell::RefCell::new(Vec::new());
        let data = acct
            .fetch_anisette_with(&SESSION_RETRY_DELAYS, Duration::from_secs(5), |d| {
                slept.borrow_mut().push(d);
                async {}
            })
            .await
            .unwrap();
        assert_eq!(data.get_header("X-Apple-I-MD").unwrap(), "OTP");
        assert_eq!(data.get_header("X-Apple-I-MD-M").unwrap(), "MID");
        assert_eq!(&*slept.borrow(), &[SESSION_RETRY_DELAYS[0]]);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn anisette_v3_get_headers_errors_and_timeouts_return_transient_without_panicking() {
        install_ring_provider();

        // Scenario A & B: /v3/get_headers returns 503 HTML, then a non--45061 GetHeadersError JSON.
        // Upstream omnisette panicked on both (remote_anisette_v3.rs L266 & L521); verify both become SignError::Transient.
        for (status, ctype, body, expected_substr) in [
            ("503 Service Unavailable", "text/html", "<html>overloaded</html>", "503"),
            (
                "200 OK",
                "application/json",
                r#"{"result":"GetHeadersError","message":"anisette backend busy"}"#,
                "anisette backend busy",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().to_path_buf();
            write_provisioned_anisette_state(&dir);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                // 3 attempts * (GET client_info + POST get_headers)
                for _ in 0..6 {
                    let Ok((mut stream, _)) = listener.accept().await else { break };
                    let req = read_http_request_head(&mut stream).await;
                    if req.starts_with("GET /v3/client_info ") {
                        let ok = r#"{"client_info":"<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.dt.Xcode/3594.4.19)>","user_agent":"akd/1.0"}"#;
                        write_http_response(&mut stream, "200 OK", "application/json", ok).await;
                    } else if req.starts_with("POST /v3/get_headers ") {
                        write_http_response(&mut stream, status, ctype, body).await;
                    }
                }
            });

            let acct = AccountDir {
                dir: dir.clone(),
                anisette_url: Some(format!("http://{addr}")),
                anisette_ca: None,
                require_known_origin: false,
            };
            let slept = std::cell::RefCell::new(Vec::new());
            let err = acct
                .fetch_anisette_with(&SESSION_RETRY_DELAYS, Duration::from_secs(5), |d| {
                    slept.borrow_mut().push(d);
                    async {}
                })
                .await
                .unwrap_err();
            assert!(matches!(err, SignError::Transient(ref msg) if msg.contains(expected_substr)), "{err:?}");
            assert_eq!(&*slept.borrow(), &SESSION_RETRY_DELAYS);
            server.await.unwrap();
        }

        // Scenario C: stalled server never replies; per-attempt timeout cuts it off and retries cleanly.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..3 {
                let Ok((stream, _)) = listener.accept().await else { break };
                held.push(stream);
            }
            std::future::pending::<()>().await;
        });

        let acct = AccountDir {
            dir: dir.clone(),
            anisette_url: Some(format!("http://{addr}")),
            anisette_ca: None,
            require_known_origin: false,
        };
        let slept = std::cell::RefCell::new(Vec::new());
        let err = acct
            .fetch_anisette_with(&SESSION_RETRY_DELAYS, Duration::from_millis(120), |d| {
                slept.borrow_mut().push(d);
                async {}
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SignError::Transient(ref msg) if msg.contains("timed out")), "{err:?}");
        assert_eq!(&*slept.borrow(), &SESSION_RETRY_DELAYS);
        server.abort();
    }

    /// B1-19: expired `AnisetteData` failing refresh inside `DeveloperSession::new_with_anisette` and
    /// `PlumeAccount::login_with_anisette` returns an error classified by `ictl-sign` as `SignError::Transient`
    /// instead of panicking in `plume_core`.
    #[tokio::test]
    async fn expired_anisette_refresh_failure_surfaces_as_sign_error_transient_without_panic() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::SystemTime;
        use tokio::sync::Mutex;

        install_ring_provider();

        // Grab an unused local port and drop the listener so connection attempts fail immediately without internet.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let cfg = AnisetteConfiguration::default()
            .set_configuration_path(dir.clone())
            .set_anisette_url_v3(format!("http://{closed_addr}"));
        let stale = plume_core::auth::anisette_data::AnisetteData {
            base_headers: HashMap::new(),
            user_agent: None,
            generated_at: SystemTime::now() - Duration::from_secs(120),
            config: cfg,
        };

        let dev_err = DeveloperSession::new_with_anisette(
            "adsid-test".into(),
            "token-test".into(),
            Arc::new(Mutex::new(stale.clone())),
        )
        .await
        .err()
        .expect("expired anisette refresh against closed port must error, not panic");
        let mapped_dev = classify_session_error(dev_err);
        assert!(matches!(mapped_dev, SignError::Transient(_)), "expected Transient, got {mapped_dev:?}");

        let login_err = PlumeAccount::login_with_anisette(
            || Ok(("user@example.com".into(), "pass".into())),
            |_| Err("unexpected 2fa".into()),
            stale,
        )
        .await
        .expect_err("login with expired anisette failing refresh must error, not panic");
        let mapped_login = SignError::from(login_err);
        assert!(matches!(mapped_login, SignError::Transient(_)), "expected Transient, got {mapped_login:?}");
    }

    /// B1-19: backward system clock jumps (`generated_at` in the future) and expired `generate_headers` return
    /// `plume_core::Error::AnisetteExpired`, which `ictl-sign` classifies as `SignError::Transient` without panicking;
    /// malformed `X-Mme-Client-Info` also never panics.
    #[test]
    fn clock_rollback_and_expired_generate_headers_return_transient_without_panic() {
        use std::collections::HashMap;
        use std::time::SystemTime;

        let rolled_back = plume_core::auth::anisette_data::AnisetteData {
            base_headers: HashMap::new(),
            user_agent: None,
            generated_at: SystemTime::now() + Duration::from_secs(300),
            config: AnisetteConfiguration::default(),
        };
        assert!(rolled_back.needs_refresh(), "backward clock jump must trigger refresh instead of panicking");
        assert!(!rolled_back.is_valid(), "backward clock jump must mark data invalid instead of panicking");
        let err = rolled_back.generate_headers(false, true, true).unwrap_err();
        assert!(matches!(err, plume_core::Error::AnisetteExpired(_)), "{err:?}");
        assert!(matches!(classify_session_error(err), SignError::Transient(_)));

        let err2 = rolled_back.to_plist(true, false, false).unwrap_err();
        assert!(matches!(SignError::from(err2), SignError::Transient(_)));

        // Malformed X-Mme-Client-Info without expected `<...>` segments never panics.
        let mut malformed_headers = HashMap::new();
        malformed_headers.insert("X-Mme-Client-Info".into(), "plain-without-angle-brackets".into());
        let fresh_malformed = plume_core::auth::anisette_data::AnisetteData {
            base_headers: malformed_headers,
            user_agent: None,
            generated_at: SystemTime::now(),
            config: AnisetteConfiguration::default(),
        };
        let out = fresh_malformed.generate_headers(false, true, true).unwrap();
        assert_eq!(out.get("X-Mme-Client-Info").map(String::as_str), Some("plain-without-angle-brackets"));
    }

    /// B1-19: invalid HTTP header names/values returned by an anisette server surface as
    /// `plume_core::Error::AnisetteHeaderInvalid`, which session checks classify as a configuration error
    /// (`SignError::AnisetteHeaderInvalid`, `is_configuration() == true`, NOT transient and NOT `SessionInvalid`),
    /// while general `From<plume_core::Error>` continues to map it to `SignError::Developer`.
    #[tokio::test]
    async fn anisette_header_invalid_is_classified_as_non_transient() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::SystemTime;
        use tokio::sync::Mutex;

        install_ring_provider();

        let mut bad_headers = HashMap::new();
        bad_headers.insert("X-Bad\r\nHeader".into(), "value".into());
        let fresh_bad = plume_core::auth::anisette_data::AnisetteData {
            base_headers: bad_headers,
            user_agent: None,
            generated_at: SystemTime::now(),
            config: AnisetteConfiguration::default(),
        };

        let dev_err = DeveloperSession::new_with_anisette(
            "adsid-test".into(),
            "token-test".into(),
            Arc::new(Mutex::new(fresh_bad)),
        )
        .await
        .err()
        .expect("invalid anisette header name must fail before network send");
        assert!(matches!(dev_err, plume_core::Error::AnisetteHeaderInvalid(_)), "{dev_err:?}");
        let classified = classify_session_error(dev_err);
        assert!(
            matches!(classified, SignError::AnisetteHeaderInvalid(_)),
            "must classify as AnisetteHeaderInvalid configuration error, got {classified:?}"
        );
        assert!(!classified.is_transient());
        assert!(classified.is_configuration());

        let from_err = SignError::from(plume_core::Error::AnisetteHeaderInvalid("bad header value".into()));
        assert!(matches!(from_err, SignError::Developer(_)), "must remain Developer: {from_err:?}");
        assert!(!from_err.is_transient());
        assert!(!from_err.is_configuration());
    }

    /// B1-19: `plume_core::Error::Parse` from malformed upstream responses is classified as transient so session
    /// checks do not falsely alert the user that their Apple ID session expired.
    #[test]
    fn parse_error_is_classified_as_transient() {
        assert!(is_transient_plume_error(&plume_core::Error::Parse));
        let classified = classify_session_error(plume_core::Error::Parse);
        assert!(matches!(classified, SignError::Transient(_)), "expected Transient, got {classified:?}");
        assert!(classified.is_transient());
        assert!(!classified.is_configuration());

        let from_err = SignError::from(plume_core::Error::Parse);
        assert!(matches!(from_err, SignError::Transient(_)), "expected Transient, got {from_err:?}");
    }

    /// B1-19: malformed GSA/2FA/token server responses and incomplete SPD dictionaries return `Err(Error::Parse)` or
    /// empty/None results instead of panicking inside `plume_core::auth::account`.
    #[tokio::test]
    async fn plume_core_account_response_parsing_returns_error_instead_of_panicking() {
        use std::collections::HashMap;
        use std::time::SystemTime;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        install_ring_provider();

        // 1. `parse_response` with a valid plist missing `"Response"` returns `Error::Parse`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Other</key><string>x</string></dict></plist>"#;
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let resp =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let http_res = plume_core::client().unwrap().get(format!("http://{addr}/")).send().await;
        let parse_err = plume_core::auth::account::parse_response(http_res).await.unwrap_err();
        assert!(matches!(parse_err, plume_core::Error::Parse), "{parse_err:?}");
        server.await.unwrap();

        // 2. `check_error` with missing `ec`, non-integer `ec`, or missing `em` never panics.
        let empty = plist::Dictionary::new();
        assert!(matches!(plume_core::auth::account::check_error(&empty), Err(plume_core::Error::Parse)));

        let mut no_em = plist::Dictionary::new();
        no_em.insert("ec".into(), plist::Value::Integer((-20101i64).into()));
        let srp_err = plume_core::auth::account::check_error(&no_em).unwrap_err();
        assert!(matches!(srp_err, plume_core::Error::AuthSrpWithMessage(-20101, ref m) if m.is_empty()), "{srp_err:?}");

        let mut bad_status = plist::Dictionary::new();
        let mut status = plist::Dictionary::new();
        status.insert("ec".into(), plist::Value::String("not-an-int".into()));
        bad_status.insert("Status".into(), plist::Value::Dictionary(status));
        assert!(matches!(plume_core::auth::account::check_error(&bad_status), Err(plume_core::Error::Parse)));

        // 3. `get_pet`, `get_name`, and `get_app_token` handle missing/incomplete `spd` without panicking.
        let fresh = plume_core::auth::anisette_data::AnisetteData {
            base_headers: HashMap::new(),
            user_agent: None,
            generated_at: SystemTime::now(),
            config: AnisetteConfiguration::default(),
        };
        let mut acct = PlumeAccount::new_with_anisette(fresh).unwrap();
        assert_eq!(acct.get_pet(), None);
        assert_eq!(acct.get_name(), (String::new(), String::new()));
        assert!(matches!(acct.get_app_token("com.apple.gs.xcode.auth").await, Err(plume_core::Error::Parse)));

        let mut partial_spd = plist::Dictionary::new();
        partial_spd.insert("t".into(), plist::Value::Dictionary(plist::Dictionary::new()));
        partial_spd.insert("fn".into(), plist::Value::String("Ada".into()));
        acct.spd = Some(partial_spd);
        assert_eq!(acct.get_pet(), None);
        assert_eq!(acct.get_name(), ("Ada".into(), String::new()));
        assert!(matches!(acct.get_app_token("com.apple.gs.xcode.auth").await, Err(plume_core::Error::Parse)));
    }

    // iphone-control #432 / claration/Impactor#305: Apple's SRP endpoint answers 503 when the OS token is spelled
    // "macOS", and old Mac OS X 10.x identities are refused at the 2FA endpoints. Remote anisette servers still
    // return those identities, so a refused one is replaced with one consistent current Mac client-info + UA pair.
    #[test]
    fn anisette_identity_uses_accepted_mac_os_x_spelling() {
        let modern_macos = "<Mac15,7> <macOS;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        let (info, ua) = omnisette::adi_proxy::normalize_remote_identity(modern_macos);
        assert_eq!(info, omnisette::adi_proxy::CURRENT_MAC_CLIENT_INFO);
        assert_eq!(ua.as_deref(), Some(omnisette::adi_proxy::CURRENT_MAC_USER_AGENT));
        assert!(info.contains("<Mac OS X;"), "replacement must use the accepted spelling");

        // An old Mac OS X 10.x identity passes SRP but is refused at the 2FA endpoints: swap the whole identity.
        let legacy = "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        let (info, ua) = omnisette::adi_proxy::normalize_remote_identity(legacy);
        assert_eq!(info, omnisette::adi_proxy::CURRENT_MAC_CLIENT_INFO);
        assert_eq!(ua.as_deref(), Some(omnisette::adi_proxy::CURRENT_MAC_USER_AGENT));

        // A current "Mac OS X" (major >= 11) identity and malformed strings pass through untouched.
        let ok = "<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        assert_eq!(omnisette::adi_proxy::normalize_remote_identity(ok), (ok.to_owned(), None));
        assert_eq!(omnisette::adi_proxy::normalize_remote_identity("garbage").0, "garbage");
        assert!(omnisette::adi_proxy::LOOKUP_CLIENT_INFO.contains("<Mac OS X;"));
    }

    fn make_self_signed_ca_and_leaf(common_name: &str) -> (String, rustls::ServerConfig) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.distinguished_name.push(rcgen::DnType::CommonName, format!("{common_name} CA"));
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_pem = ca_cert.pem();

        let issuer = Issuer::from_params(&ca_params, &ca_key);
        let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
        leaf_params.distinguished_name.push(rcgen::DnType::CommonName, common_name);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let chain = vec![CertificateDer::from(leaf_cert.der().to_vec()), CertificateDer::from(ca_cert.der().to_vec())];
        let key_der = PrivateKeyDer::from_pem_slice(leaf_key.serialize_pem().as_bytes()).unwrap();
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key_der)
            .unwrap();
        (ca_pem, server_cfg)
    }

    async fn read_http_head_and_body<S>(stream: &mut S) -> (String, Vec<u8>)
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        let head_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP headers");
            raw.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let content_len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
            })
            .unwrap_or(0);
        let mut body = raw[head_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP body");
            body.extend_from_slice(&buf[..n]);
        }
        (head, body)
    }

    async fn write_http_close<S>(stream: &mut S, status: &str, content_type: &str, body: &str)
    where
        S: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn accept_ws_upgrade_from_head<S>(stream: &mut S, head: &str)
    where
        S: tokio::io::AsyncWrite + Unpin,
    {
        use base64::Engine;
        use tokio::io::AsyncWriteExt;
        assert!(head.starts_with("GET /v3/provisioning_session HTTP/1.1\r\n"), "unexpected WS request line: {head:?}");
        let ws_key = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("sec-websocket-key").then(|| v.trim().to_owned())
            })
            .expect("missing Sec-WebSocket-Key");
        let combined = format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, combined.as_bytes());
        let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn write_ws_text_frame<S: tokio::io::AsyncWrite + Unpin>(stream: &mut S, text: &str) {
        use tokio::io::AsyncWriteExt;
        let bytes = text.as_bytes();
        assert!(bytes.len() < 126);
        stream.write_all(&[0x81, bytes.len() as u8]).await.unwrap();
        stream.write_all(bytes).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn read_ws_text_frame<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> String {
        use tokio::io::AsyncReadExt;
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.unwrap();
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7F) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.unwrap();
            len = u16::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await.unwrap();
        }
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.unwrap();
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        String::from_utf8(payload).unwrap()
    }

    #[tokio::test]
    async fn anisette_v3_https_enforces_tls_and_accepts_custom_ca_without_widening_apple_trust() {
        install_ring_provider();

        let (ca_pem, server_cfg) = make_self_signed_ca_and_leaf("anisette-test");
        let (other_ca_pem, _) = make_self_signed_ca_and_leaf("other-untrusted");
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_cfg));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((tcp, _)) = listener.accept().await else { break };
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else { return };
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    let Ok(n) = tls.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let head = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if head.starts_with("GET /v3/client_info ") {
                        (
                            "200 OK",
                            r#"{"client_info":"<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>","user_agent":"akd/1.0"}"#,
                        )
                    } else if head.starts_with("POST /v3/get_headers ") {
                        (
                            "200 OK",
                            r#"{"result":"Headers","X-Apple-I-MD-M":"TLS-MID","X-Apple-I-MD":"TLS-OTP","X-Apple-I-MD-RINFO":"17106176"}"#,
                        )
                    } else {
                        ("404 Not Found", "{}")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);
        let ca_path = dir.join("anisette-ca.pem");
        let other_ca_path = dir.join("other-ca.pem");
        std::fs::write(&ca_path, &ca_pem).unwrap();
        std::fs::write(&other_ca_path, &other_ca_pem).unwrap();

        // 1. Without ICTL_ANISETTE_CA, self-signed HTTPS Anisette MUST be rejected.
        let without_ca = AccountDir {
            dir: dir.clone(),
            anisette_url: Some(format!("https://{addr}")),
            anisette_ca: None,
            require_known_origin: false,
        };
        let err = without_ca.fetch_anisette_with(&[], Duration::from_secs(5), |_| async {}).await.unwrap_err();
        assert!(matches!(err, SignError::Transient(_)), "untrusted HTTPS must fail TLS verification: {err:?}");

        // 2. With a mismatched custom CA, self-signed HTTPS Anisette MUST still be rejected.
        let wrong_ca = AccountDir { anisette_ca: Some(other_ca_path), ..without_ca.clone() };
        let err = wrong_ca.fetch_anisette_with(&[], Duration::from_secs(5), |_| async {}).await.unwrap_err();
        assert!(matches!(err, SignError::Transient(_)), "mismatched custom CA must fail TLS verification: {err:?}");

        // 3. With the matching ICTL_ANISETTE_CA PEM, both /v3/client_info and /v3/get_headers succeed over HTTPS.
        let with_ca = AccountDir { anisette_ca: Some(ca_path), ..without_ca };
        let data = with_ca.fetch_anisette_with(&[], Duration::from_secs(5), |_| async {}).await.unwrap();
        assert_eq!(data.get_header("X-Apple-I-MD").unwrap(), "TLS-OTP");
        assert_eq!(data.get_header("X-Apple-I-MD-M").unwrap(), "TLS-MID");

        // 4. Apple's dedicated HTTP client NEVER trusts custom/self-signed CAs.
        let apple_client = omnisette::remote_anisette_v3::make_apple_http_client_no_proxy().unwrap();
        let apple_err = apple_client.get(format!("https://{addr}/v3/client_info")).send().await.unwrap_err();
        assert!(
            apple_err.is_connect() || apple_err.is_request(),
            "Apple client must reject self-signed cert: {apple_err}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn anisette_v3_wss_enforces_tls_accepts_custom_ca_and_times_out_on_stalled_handshake() {
        use tokio::io::AsyncReadExt;

        install_ring_provider();

        const CLIENT_INFO_JSON: &str = r#"{"client_info":"<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>","user_agent":"akd/1.0"}"#;
        let (ca_pem, server_cfg) = make_self_signed_ca_and_leaf("anisette-wss-test");
        let (_other_ca_pem, untrusted_cfg) = make_self_signed_ca_and_leaf("anisette-wss-untrusted");
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_cfg));
        let untrusted_acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(untrusted_cfg));
        let tmp = tempfile::tempdir().unwrap();
        let ca_path = tmp.path().join("wss-ca.pem");
        std::fs::write(&ca_path, &ca_pem).unwrap();

        // 1. Full `AnisetteClient::new_with_ca` -> `provision_with` -> `get_headers` over self-signed HTTPS + WSS
        //    (with uppercase `HTTPS://` + trailing `/`), pinning `anisette_ca_ders`, `wss://.../v3/provisioning_session`
        //    URL derivation, and the WebSocket provisioning loop end to end.
        let apple_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let apple_addr = apple_listener.local_addr().unwrap();
        let apple_server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut tcp, _)) = apple_listener.accept().await else { break };
                let (head, _body) = read_http_head_and_body(&mut tcp).await;
                let head_lower = head.to_ascii_lowercase();
                assert!(
                    head_lower.contains("x-apple-client-app-name: xcode\r\n")
                        && head_lower.contains("x-apple-i-client-bundle-id: com.apple.dt.xcode\r\n")
                        && head_lower.contains("x-apple-app-info: com.apple.gs.xcode.auth\r\n")
                        && head_lower.contains("x-xcode-version: 27.0 (27a5218g)\r\n")
                        && head_lower.contains("x-apple-i-srl-no: c02000000000\r\n")
                        && head_lower.contains("accept: text/x-xml-plist\r\n"),
                    "provisioning request must carry coherent Xcode & serial headers (#453): {head}"
                );
                if head.starts_with("GET /lookup ") {
                    let body = format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>urls</key><dict><key>midStartProvisioning</key><string>http://{apple_addr}/start</string><key>midFinishProvisioning</key><string>http://{apple_addr}/finish</string></dict></dict></plist>"#
                    );
                    write_http_close(&mut tcp, "200 OK", "text/x-xml-plist", &body).await;
                } else if head.starts_with("POST /start ") {
                    let body = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Response</key><dict><key>spim</key><string>U1BJTS1EQVRB</string></dict></dict></plist>"#;
                    write_http_close(&mut tcp, "200 OK", "text/x-xml-plist", body).await;
                } else if head.starts_with("POST /finish ") {
                    let body = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Response</key><dict><key>ptm</key><string>UFRNLURBVEE=</string><key>tk</key><string>VEstREFUQQ==</string></dict></dict></plist>"#;
                    write_http_close(&mut tcp, "200 OK", "text/x-xml-plist", body).await;
                }
            }
        });

        let ani_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ani_addr = ani_listener.local_addr().unwrap();
        let acc1 = acceptor.clone();
        let ani_server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((tcp, _)) = ani_listener.accept().await else { break };
                let acc = acc1.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else { return };
                    let (head, body) = read_http_head_and_body(&mut tls).await;
                    if head.starts_with("GET /v3/client_info ") {
                        write_http_close(&mut tls, "200 OK", "application/json", CLIENT_INFO_JSON).await;
                    } else if head.starts_with("GET /v3/provisioning_session ") {
                        accept_ws_upgrade_from_head(&mut tls, &head).await;
                        write_ws_text_frame(&mut tls, r#"{"result":"GiveIdentifier"}"#).await;
                        let id_msg = read_ws_text_frame(&mut tls).await;
                        assert!(id_msg.contains("\"identifier\":"), "unexpected identifier msg: {id_msg}");
                        write_ws_text_frame(&mut tls, r#"{"result":"GiveStartProvisioningData"}"#).await;
                        let spim_msg = read_ws_text_frame(&mut tls).await;
                        assert!(spim_msg.contains("\"U1BJTS1EQVRB\""), "unexpected spim msg: {spim_msg}");
                        write_ws_text_frame(&mut tls, r#"{"result":"GiveEndProvisioningData","cpim":"Q1BJTS1EQVRB"}"#)
                            .await;
                        let end_msg = read_ws_text_frame(&mut tls).await;
                        assert!(
                            end_msg.contains("\"UFRNLURBVEE=\"") && end_msg.contains("\"VEstREFUQQ==\""),
                            "unexpected end msg: {end_msg}"
                        );
                        write_ws_text_frame(
                            &mut tls,
                            r#"{"result":"ProvisioningSuccess","adi_pb":"QUVJLVBCLS1PSw=="}"#,
                        )
                        .await;
                        let mut drain = [0u8; 64];
                        let _ = tls.read(&mut drain).await;
                    } else if head.starts_with("POST /v3/get_headers ") {
                        let req_body = String::from_utf8_lossy(&body);
                        assert!(
                            req_body.contains("QUVJLVBCLS1PSw=="),
                            "get_headers must send provisioned adi_pb: {req_body}"
                        );
                        write_http_close(
                            &mut tls,
                            "200 OK",
                            "application/json",
                            r#"{"result":"Headers","X-Apple-I-MD-M":"PROV-MID","X-Apple-I-MD":"PROV-OTP","X-Apple-I-MD-RINFO":"17106176"}"#,
                        )
                        .await;
                    } else {
                        panic!("unexpected Anisette request: {head:?}");
                    }
                });
            }
        });

        let client = omnisette::remote_anisette_v3::AnisetteClient::new_with_ca(
            format!("HTTPS://{ani_addr}/"),
            Some(&ca_path),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let mut state = omnisette::remote_anisette_v3::AnisetteState::new();
        assert!(!state.is_provisioned());
        let apple_http = omnisette::remote_anisette_v3::make_apple_http_client_no_proxy().unwrap();
        client.provision_with(&mut state, &format!("http://{apple_addr}/lookup"), &apple_http).await.unwrap();
        assert!(state.is_provisioned(), "provision_with must populate state.adi_pb");
        let hdrs = client.get_headers(&state).await.unwrap().get_headers("0".into());
        assert_eq!(hdrs.get("X-Apple-I-MD").map(String::as_str), Some("PROV-OTP"));
        assert_eq!(hdrs.get("X-Apple-I-MD-M").map(String::as_str), Some("PROV-MID"));
        apple_server.await.unwrap();
        ani_server.abort();

        // 2. Untrusted WSS certificate MUST be rejected by `AnisetteClient::connect_provisioning_ws()`:
        //    conn 1 serves `/v3/client_info` under trusted `ca_path`; conn 2 presents an untrusted leaf cert.
        let mismatch_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mismatch_addr = mismatch_listener.local_addr().unwrap();
        let acc2 = acceptor.clone();
        let mismatch_server = tokio::spawn(async move {
            let (tcp1, _) = mismatch_listener.accept().await.unwrap();
            let mut tls1 = acc2.accept(tcp1).await.unwrap();
            let (head, _) = read_http_head_and_body(&mut tls1).await;
            assert!(head.starts_with("GET /v3/client_info "));
            write_http_close(&mut tls1, "200 OK", "application/json", CLIENT_INFO_JSON).await;

            let (tcp2, _) = mismatch_listener.accept().await.unwrap();
            let _ = untrusted_acceptor.accept(tcp2).await;
        });
        let mismatch_client = omnisette::remote_anisette_v3::AnisetteClient::new_with_ca(
            format!("https://{mismatch_addr}"),
            Some(&ca_path),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let err = mismatch_client.connect_provisioning_ws().await.unwrap_err();
        assert!(matches!(err, omnisette::AnisetteError::WsError(_)), "untrusted WSS must fail TLS handshake: {err:?}");
        mismatch_server.abort();

        // 3. Plain `HTTP://` -> `ws://` loopback servers remain compatible via `AnisetteClient::connect_provisioning_ws()`.
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_server = tokio::spawn(async move {
            let (mut tcp1, _) = ws_listener.accept().await.unwrap();
            let (head1, _) = read_http_head_and_body(&mut tcp1).await;
            assert!(head1.starts_with("GET /v3/client_info "));
            write_http_close(&mut tcp1, "200 OK", "application/json", CLIENT_INFO_JSON).await;

            let (mut tcp2, _) = ws_listener.accept().await.unwrap();
            let (head2, _) = read_http_head_and_body(&mut tcp2).await;
            accept_ws_upgrade_from_head(&mut tcp2, &head2).await;
            let mut drain = [0u8; 64];
            let _ = tcp2.read(&mut drain).await;
        });
        let plain_client = omnisette::remote_anisette_v3::AnisetteClient::new_with_ca(
            format!("HTTP://{ws_addr}/"),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let mut plain_ws = plain_client.connect_provisioning_ws().await.unwrap();
        let _ = plain_ws.close(None).await;
        ws_server.abort();

        // 4. Black-hole WSS connection hits `self.connect_timeout` stored on `AnisetteClient`.
        let blackhole = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bh_addr = blackhole.local_addr().unwrap();
        let bh_task = tokio::spawn(async move {
            let (tcp1, _) = blackhole.accept().await.unwrap();
            let mut tls1 = acceptor.accept(tcp1).await.unwrap();
            let (head, _) = read_http_head_and_body(&mut tls1).await;
            assert!(head.starts_with("GET /v3/client_info "));
            write_http_close(&mut tls1, "200 OK", "application/json", CLIENT_INFO_JSON).await;

            let _stalled = blackhole.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let bh_client = omnisette::remote_anisette_v3::AnisetteClient::new_with_ca(
            format!("https://{bh_addr}"),
            Some(&ca_path),
            Duration::from_millis(400),
        )
        .await
        .unwrap();
        let t0 = std::time::Instant::now();
        let bh_err = bh_client.connect_provisioning_ws().await.unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(2), "WSS connect timeout took too long: {:?}", t0.elapsed());
        assert!(bh_err.to_string().contains("timed out"), "expected timeout error, got: {bh_err}");
        bh_task.abort();
    }

    #[tokio::test]
    async fn anisette_v3_invalid_ca_file_classifies_as_configuration_without_retrying() {
        install_ring_provider();

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);
        let missing_ca = dir.join("does-not-exist.pem");
        let empty_ca = dir.join("empty.pem");
        let garbage_ca = dir.join("garbage.pem");
        let bad_der_ca = dir.join("bad-der.pem");
        std::fs::write(&empty_ca, b"").unwrap();
        std::fs::write(&garbage_ca, b"not a pem certificate").unwrap();
        std::fs::write(
            &bad_der_ca,
            b"-----BEGIN CERTIFICATE-----\nYWJjZGVmZ2hpamtsbW5vcA==\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        for bad_ca in [missing_ca, empty_ca, garbage_ca, bad_der_ca.clone()] {
            let acct = AccountDir {
                dir: dir.clone(),
                anisette_url: Some("https://127.0.0.1:1".into()),
                anisette_ca: Some(bad_ca),
                require_known_origin: false,
            };
            let slept = std::cell::RefCell::new(Vec::new());
            let err = acct
                .fetch_anisette_with(&SESSION_RETRY_DELAYS, Duration::from_secs(5), |d| {
                    slept.borrow_mut().push(d);
                    async {}
                })
                .await
                .unwrap_err();
            assert!(matches!(err, SignError::AnisetteCaInvalid(_)), "expected AnisetteCaInvalid, got {err:?}");
            assert!(err.is_configuration(), "must classify as configuration error");
            assert!(!err.is_transient(), "invalid CA file must not retry as transient");
            assert!(slept.borrow().is_empty(), "invalid CA must fail immediately without sleeping");
        }

        // `reprovision_anisette` must fail fast on a misconfigured CA before discarding an existing `state.plist`.
        let sentinel_state = dir.join("state.plist");
        std::fs::write(&sentinel_state, b"keep-me").unwrap();
        let reprov_acct = AccountDir {
            dir: dir.clone(),
            anisette_url: Some("https://127.0.0.1:1".into()),
            anisette_ca: Some(bad_der_ca),
            require_known_origin: false,
        };
        let err = reprov_acct.reprovision_anisette().await.unwrap_err();
        assert!(matches!(err, SignError::AnisetteCaInvalid(_)), "expected AnisetteCaInvalid, got {err:?}");
        assert_eq!(std::fs::read(&sentinel_state).unwrap(), b"keep-me");

        let classified =
            classify_session_error(plume_core::Error::Anisette(omnisette::AnisetteError::InvalidCa("bad pem".into())));
        assert!(
            matches!(classified, SignError::AnisetteCaInvalid(ref m) if m == "bad pem")
                && classified.is_configuration(),
            "classify_session_error must map InvalidCa to configuration error, not SessionInvalid: {classified:?}"
        );
    }

    #[tokio::test]
    async fn apple_http_client_reuses_shared_instance_across_calls() {
        install_ring_provider();

        let first = omnisette::remote_anisette_v3::shared_apple_http_client().unwrap();
        let second = omnisette::remote_anisette_v3::shared_apple_http_client().unwrap();
        assert!(std::ptr::eq(first, second), "shared_apple_http_client must return the same static Client");

        let mut tasks = Vec::new();
        for _ in 0..4 {
            tasks.push(tokio::spawn(async {
                std::ptr::from_ref(omnisette::remote_anisette_v3::shared_apple_http_client().unwrap()) as usize
            }));
        }
        let expected = std::ptr::from_ref(first) as usize;
        for task in tasks {
            assert_eq!(task.await.unwrap(), expected);
        }

        // `make_apple_http_client` stays compatible as an owned `Client` cloned from the shared pool.
        let _owned = omnisette::remote_anisette_v3::make_apple_http_client().unwrap();
    }

    /// #453: default Mac serial is C02000000000, `cpd` declares `capp=Xcode` and omits `X-Apple-I-MD-RINFO`
    /// (while non-cpd headers for 2FA/developer calls keep `X-Apple-I-MD-RINFO` and modern `X-Xcode-Version`),
    /// and `AnisetteData::new` propagates the normalized `User-Agent` from `omnisette`.
    #[tokio::test]
    async fn gsa_cpd_omits_rinfo_names_app_and_propagates_user_agent_and_serial() {
        install_ring_provider();

        assert_eq!(AnisetteConfiguration::default().macos_serial(), omnisette::adi_proxy::DEFAULT_MAC_SERIAL);
        assert_eq!(omnisette::adi_proxy::DEFAULT_MAC_SERIAL, "C02000000000");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut tcp, _)) = listener.accept().await else { break };
                let (head, _) = read_http_head_and_body(&mut tcp).await;
                if head.starts_with("GET /v3/client_info ") {
                    let body = r#"{"client_info":"<Mac15,7> <macOS;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>","user_agent":"akd/1.0 CFNetwork/808.1.4"}"#;
                    write_http_close(&mut tcp, "200 OK", "application/json", body).await;
                } else if head.starts_with("POST /v3/get_headers ") {
                    let body = r#"{"result":"Headers","X-Apple-I-MD-M":"MID-453","X-Apple-I-MD":"OTP-453","X-Apple-I-MD-RINFO":"17106176"}"#;
                    write_http_close(&mut tcp, "200 OK", "application/json", body).await;
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);
        let cfg =
            AnisetteConfiguration::default().set_configuration_path(dir).set_anisette_url_v3(format!("http://{addr}"));
        let data = plume_core::auth::anisette_data::AnisetteData::new(cfg).await.unwrap();

        assert_eq!(data.user_agent.as_deref(), Some(omnisette::adi_proxy::CURRENT_MAC_USER_AGENT));
        assert_eq!(data.gsa_user_agent(), omnisette::adi_proxy::CURRENT_MAC_USER_AGENT);
        assert_eq!(data.get_header("x-mme-client-info").unwrap(), omnisette::adi_proxy::CURRENT_MAC_CLIENT_INFO);
        assert_eq!(data.get_header("x-apple-i-srl-no").unwrap(), "C02000000000");
        assert_eq!(data.get_header("x-apple-i-md-rinfo").unwrap(), "17106176");

        // `cpd` plist sent in `GsService2` init/complete/apptokens must declare `capp=Xcode` and omit `X-Apple-I-MD-RINFO`.
        let cpd = data.to_plist(true, false, false).unwrap();
        assert_eq!(cpd.get("capp").and_then(|v| v.as_string()), Some("Xcode"));
        assert_eq!(cpd.get("loc").and_then(|v| v.as_string()), Some("en_US"));
        assert_eq!(cpd.get("X-Apple-I-SRL-NO").and_then(|v| v.as_string()), Some("C02000000000"));
        assert!(
            !cpd.keys().any(|k| k.eq_ignore_ascii_case("x-apple-i-md-rinfo")),
            "cpd must omit X-Apple-I-MD-RINFO: {cpd:?}"
        );
        assert!(
            !cpd.keys().any(|k| k.eq_ignore_ascii_case("x-mme-client-info")),
            "cpd must omit X-Mme-Client-Info: {cpd:?}"
        );

        // Non-cpd headers (2FA & DeveloperSession) still carry `X-Apple-I-MD-RINFO` and modern `X-Xcode-Version`.
        let dev_headers = data.generate_headers(false, true, true).unwrap();
        assert_eq!(dev_headers.get("X-Apple-I-MD-RINFO").map(String::as_str), Some("17106176"));
        assert_eq!(
            dev_headers.get("X-Xcode-Version").map(String::as_str),
            Some(omnisette::adi_proxy::GSA_XCODE_VERSION)
        );
        assert!(!dev_headers.contains_key("capp"));
        server.await.unwrap();
    }

    /// #453: real wire HTTP check verifying `PlumeAccount::login_email_pass` (`o=init`) and
    /// `PlumeAccount::get_app_token` (`o=apptokens`) send the normalized modern `User-Agent` (not legacy
    /// `Darwin/18.7.0`), `X-Apple-Client-App-Name`, `X-Apple-I-Client-Bundle-Id`, `X-Apple-App-Info`,
    /// `X-Xcode-Version`, `X-Apple-I-SRL-NO`, and XML plist `cpd` with `capp=Xcode` and without `X-Apple-I-MD-RINFO`.
    #[tokio::test]
    async fn gsa_login_and_app_token_send_modern_headers_and_app_name_on_the_wire() {
        use std::collections::HashMap;
        install_ring_provider();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let captured_srv = std::sync::Arc::clone(&captured);
        let server = tokio::spawn(async move {
            for i in 0..3 {
                let Ok((mut tcp, _)) = listener.accept().await else { break };
                let (head, body) = read_http_head_and_body(&mut tcp).await;
                captured_srv.lock().await.push((head, body));
                if i == 0 {
                    // First `o=init` hits a transient 503 edge hiccup; `login_email_pass` must retry automatically.
                    write_http_close(&mut tcp, "503 Service Unavailable", "text/plain", "edge busy").await;
                } else {
                    let reply = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Response</key><dict><key>Status</key><dict><key>ec</key><integer>-29004</integer><key>em</key><string>This action could not be completed due to possible environment mismatch.</string><key>hsc</key><integer>433</integer></dict></dict></dict></plist>"#;
                    write_http_close(&mut tcp, "200 OK", "text/x-xml-plist", reply).await;
                }
            }
        });

        let headers = HashMap::from([
            ("X-Mme-Client-Info".to_owned(), omnisette::adi_proxy::CURRENT_MAC_CLIENT_INFO.to_owned()),
            ("X-Apple-I-SRL-NO".to_owned(), omnisette::adi_proxy::DEFAULT_MAC_SERIAL.to_owned()),
            ("X-Apple-I-MD-RINFO".to_owned(), "17106176".to_owned()),
            ("X-Apple-I-MD".to_owned(), "OTP-WIRE".to_owned()),
            ("X-Apple-I-MD-M".to_owned(), "MID-WIRE".to_owned()),
            ("X-Mme-Device-Id".to_owned(), "11111111-2222-3333-4444-555555555555".to_owned()),
        ]);
        let anisette = plume_core::auth::anisette_data::AnisetteData::from_parts(
            headers,
            Some(omnisette::adi_proxy::CURRENT_MAC_USER_AGENT.to_owned()),
            AnisetteConfiguration::default(),
        );
        let no_proxy_client = omnisette::remote_anisette_v3::make_apple_http_client_no_proxy().unwrap();
        let mut acct = PlumeAccount::new_with_anisette(anisette)
            .unwrap()
            .with_client(no_proxy_client)
            .with_gsa_endpoint(format!("http://{addr}/grandslam/GsService2"));

        let login_err = acct.login_email_pass("probe@example.invalid", "pw").await.unwrap_err();
        assert!(
            matches!(login_err, plume_core::Error::AuthSrpWithMessage(-29004, _)),
            "expected SRP -29004 from mock GSA, got {login_err:?}"
        );

        let mut spd = plist::Dictionary::new();
        spd.insert("adsid".into(), plist::Value::String("dsid-1".into()));
        spd.insert("GsIdmsToken".into(), plist::Value::String("tok-1".into()));
        spd.insert("sk".into(), plist::Value::Data(vec![7u8; 32]));
        spd.insert("c".into(), plist::Value::Data(vec![9u8; 16]));
        acct.spd = Some(spd);
        let tok_err = acct.get_app_token("com.apple.gs.xcode.auth").await.unwrap_err();
        assert!(
            matches!(tok_err, plume_core::Error::AuthSrpWithMessage(-29004, _)),
            "expected SRP -29004 on apptokens, got {tok_err:?}"
        );

        server.await.unwrap();
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 3, "expected 503-retried init (2 attempts) + apptokens wire requests");
        for (idx, (head, body)) in reqs.iter().enumerate() {
            let lower = head.to_ascii_lowercase();
            assert!(!lower.contains("darwin/18.7.0"), "request #{idx} must never send legacy Darwin/18.7.0 UA: {head}");
            assert!(
                lower.contains(&format!(
                    "user-agent: {}\r\n",
                    omnisette::adi_proxy::CURRENT_MAC_USER_AGENT.to_ascii_lowercase()
                )),
                "request #{idx} missing modern User-Agent: {head}"
            );
            assert!(lower.contains("accept: text/x-xml-plist\r\n"), "request #{idx} missing plist Accept: {head}");
            assert!(lower.contains("x-apple-client-app-name: xcode\r\n"), "request #{idx} missing app name: {head}");
            assert!(
                lower.contains("x-apple-i-client-bundle-id: com.apple.dt.xcode\r\n"),
                "request #{idx} missing bundle id: {head}"
            );
            assert!(
                lower.contains("x-apple-app-info: com.apple.gs.xcode.auth\r\n"),
                "request #{idx} missing app info: {head}"
            );
            assert!(
                lower.contains("x-xcode-version: 27.0 (27a5218g)\r\n"),
                "request #{idx} missing modern Xcode version: {head}"
            );
            assert!(
                lower.contains("x-apple-i-srl-no: c02000000000\r\n"),
                "request #{idx} missing Mac serial header: {head}"
            );
            let plist_val: plist::Dictionary = plist::from_bytes(body).unwrap();
            let req_dict = plist_val.get("Request").and_then(|v| v.as_dictionary()).unwrap();
            let cpd = req_dict.get("cpd").and_then(|v| v.as_dictionary()).unwrap();
            assert_eq!(cpd.get("capp").and_then(|v| v.as_string()), Some("Xcode"), "request #{idx} missing cpd.capp");
            assert!(
                !cpd.keys().any(|k| k.eq_ignore_ascii_case("x-apple-i-md-rinfo")),
                "request #{idx} must omit X-Apple-I-MD-RINFO from cpd"
            );
        }
    }

    /// #453: SRP `-29004` triggers bounded in-memory candidate reprovisioning and retry:
    /// 1) transient candidate-provisioning failures are skipped and a subsequent accepted candidate commits atomically
    ///    to `state.plist` with a matching `StateIdentity`;
    /// 2) exhausting all retries leaves the previously stored `state.plist` untouched on disk;
    /// 3) non-`-29004` errors (`-20970`, `-22406`) and configuration errors (`AnisetteCaInvalid`) never retry.
    #[tokio::test]
    async fn env_mismatch_29004_reprovisions_in_memory_commits_only_on_accept_and_preserves_disk_on_failure() {
        use std::cell::RefCell;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        write_provisioned_anisette_state(&dir);
        let original_bytes = std::fs::read(dir.join("state.plist")).unwrap();
        let acct_dir = AccountDir {
            dir: dir.clone(),
            anisette_url: Some("https://ani.example.com".into()),
            anisette_ca: None,
            require_known_origin: false,
        };

        let make_state = |tag: u8| {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>keychain_identifier</key><data>{}</data>
  <key>adi_pb</key><data>{}</data>
  <key>provisioned_by</key><string>https://ani.example.com</string>
</dict></plist>"#,
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [tag; 16]),
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![tag; 8]),
            );
            plist::from_bytes::<omnisette::remote_anisette_v3::AnisetteState>(xml.as_bytes()).unwrap()
        };

        // Case 1: non--29004 error (-20970) on initial try -> zero candidate provisions, zero sleeps, disk untouched.
        let prov_calls = RefCell::new(0usize);
        let err = start_login_with_env_mismatch_retry(
            0usize,
            5,
            Duration::from_millis(10),
            |_| {
                *prov_calls.borrow_mut() += 1;
                async { Ok((make_state(1), 1usize)) }
            },
            |_| async { Err(plume_core::Error::AuthSrpWithMessage(-20970, "bad acct".into())) },
            |_| async {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("-20970"), "got {err:?}");
        assert_eq!(*prov_calls.borrow(), 0, "non--29004 must never reprovision");
        assert_eq!(std::fs::read(dir.join("state.plist")).unwrap(), original_bytes);

        // Case 2: -29004 on initial + all 3 candidates -> exhausts 3 retries, sleeps only before #2 and #3, disk untouched.
        let sleeps = RefCell::new(Vec::<Duration>::new());
        let attempts = RefCell::new(Vec::<usize>::new());
        let err = start_login_with_env_mismatch_retry(
            0usize,
            3,
            Duration::from_millis(50),
            |n| async move { Ok((make_state(n as u8), n)) },
            |id| {
                attempts.borrow_mut().push(id);
                async { Err(plume_core::Error::AuthSrpWithMessage(-29004, "environment mismatch".into())) }
            },
            |d| {
                sleeps.borrow_mut().push(d);
                async {}
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("-29004"), "got {err:?}");
        assert_eq!(*attempts.borrow(), vec![0, 1, 2, 3]);
        assert_eq!(sleeps.borrow().len(), 2, "retry #1 must not sleep; only retries #2..=N sleep");
        assert_eq!(std::fs::read(dir.join("state.plist")).unwrap(), original_bytes);

        // Case 3: configuration error during candidate provisioning aborts immediately without retrying further.
        let cfg_calls = RefCell::new(0usize);
        let err = start_login_with_env_mismatch_retry(
            0usize,
            5,
            Duration::from_millis(10),
            |_| {
                *cfg_calls.borrow_mut() += 1;
                async { Err(SignError::AnisetteCaInvalid("bad ca".into())) }
            },
            |_| async { Err(plume_core::Error::AuthSrpWithMessage(-29004, "mismatch".into())) },
            |_| async {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SignError::AnisetteCaInvalid(_)));
        assert_eq!(*cfg_calls.borrow(), 1);
        assert_eq!(std::fs::read(dir.join("state.plist")).unwrap(), original_bytes);

        // Case 4: initial -29004 -> candidate #1 transient network error -> candidate #2 -29004 -> candidate #3 accepted;
        // disk stays untouched until `commit_candidate_state` writes candidate #3 atomically and matches `anisette_identity`.
        let (accepted_id, login_state, cand_state) = start_login_with_env_mismatch_retry(
            0usize,
            5,
            Duration::from_millis(10),
            |n| async move {
                if n == 1 { Err(SignError::Transient("ws drop".into())) } else { Ok((make_state(n as u8), n)) }
            },
            |id| async move {
                if id == 3 {
                    Ok((id, plume_core::auth::LoginState::NeedsDevice2FA))
                } else {
                    Err(plume_core::Error::AuthSrpWithMessage(-29004, "mismatch".into()))
                }
            },
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!(accepted_id, 3);
        assert!(matches!(login_state, plume_core::auth::LoginState::NeedsDevice2FA));
        let cand_state = cand_state.expect("retry recovery must return accepted candidate state");
        // Disk still holds the original state until explicit commit.
        assert_eq!(std::fs::read(dir.join("state.plist")).unwrap(), original_bytes);
        let started = acct_dir.anisette_identity().unwrap();
        let credentials = acct_dir.credentials_of("x@y.z").unwrap();
        let committed_identity =
            acct_dir.commit_candidate_state(&cand_state, "x@y.z", &credentials, &started).await.unwrap();
        assert_eq!(committed_identity.origin, account::OriginCheck::Known);
        assert_eq!(acct_dir.anisette_identity().unwrap(), committed_identity);
        assert_ne!(std::fs::read(dir.join("state.plist")).unwrap(), original_bytes);
    }
}
