//! Login for the control page and `/mcp` (docs/task-control.md 7.5, 7.6).
//!
//! Every HTTP request needs it, from this machine too: a reverse proxy or tunnel on this machine (frp, nginx,
//! cloudflared, `tailscale serve`) makes every visitor's connection come from `127.0.0.1`, so the page can't tell
//! the user at their own browser from someone on the internet. The Unix socket (the CLI, `iphone-control mcp` over
//! stdio, `task run`) isn't HTTP and doesn't need it.
//!
//! Tokens have a name and a role ([`Role`]): `operate` may do everything, `view` may only look (the picture, the
//! device's state, tasks and their events). They are kept in `<data dir>/viewer-tokens.json` (0600); the first one,
//! `owner`, is made on the first start (from the single `viewer-token` of earlier versions, if there is one).
//! `iphone-control viewer token …` shows, adds, replaces and removes them; the viewer reads the file again when it
//! changes, so that takes effect at once. Who did what goes into a task's log by the token's name.
//!
//! A browser logs in once (the login page, or the link with `?token=`) and gets a timestamped `v3` session cookie:
//! `HttpOnly`, `SameSite=Lax`, `Secure` over HTTPS, enforced server-side for 30 days. Its value is
//! `<issued_unix_secs>.<HMAC-SHA256>` under the token and viewer scope, so it shows nothing of the token and ends
//! when the token is replaced, removed, or expires. Programs send `Authorization: Bearer <token>`.
//!
//! Wrong tokens are counted for the whole page, not per address (behind a proxy every address is `127.0.0.1`): after
//! `MAX_FAILURES` in a minute, a wrong one is answered with 429 until the minute is over. A right token always gets
//! in: a token is 256 random bits, so nobody guesses one, and refusing right tokens too would let anyone who can reach
//! the page lock out every program (`mcp --url`, remote tasks) by sending wrong ones.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// Under the data directory: the tokens
pub const TOKENS_FILE: &str = "viewer-tokens.json";
/// Under the data directory: the single token of earlier versions, which becomes [`OWNER`]
const OLD_TOKEN_FILE: &str = "viewer-token";
/// The first token's name
pub const OWNER: &str = "owner";
/// Wrong tokens in [`WINDOW`] before wrong ones are answered with 429 until it is over
const MAX_FAILURES: usize = 20;
const WINDOW: Duration = Duration::from_secs(60);
/// How long a browser stays logged in
const SESSION_DAYS: u64 = 30;
const SESSION_SECS: u64 = SESSION_DAYS * 24 * 60 * 60;
/// Maximum tolerated forward clock skew when validating timestamped `v3` session cookies
const MAX_CLOCK_SKEW_SECS: u64 = 300;

/// What a token may do
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Everything: act on the phone, start and control tasks, `/mcp`
    Operate,
    /// Only look: the picture, the device's state, tasks and their events
    View,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Operate => "operate",
            Self::View => "view",
        }
    }
}

/// A token in [`TOKENS_FILE`]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub role: Role,
    pub token: String,
    /// Unix seconds
    #[serde(default)]
    pub created: u64,
}

pub fn tokens_file(data_dir: &Path) -> PathBuf {
    data_dir.join(TOKENS_FILE)
}

/// The tokens' directory; on Windows closed to other users, which the file's 0600 alone doesn't do there
fn make_dir(data_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    if cfg!(windows) { ictl_fs::restrict_dir(data_dir) } else { Ok(()) }
}

/// Runs `f` holding the lock beside the tokens file: commands changing tokens at once (and the first start making
/// them) read and write one after the other instead of one losing the other's change
fn locked<T>(data_dir: &Path, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    make_dir(data_dir)?;
    let _lock = ictl_fs::FileLock::lock_exclusive(&tokens_file(data_dir).with_extension("lock"))?;
    f()
}

/// The tokens; the first start makes [`OWNER`] (from the earlier single token if there is one)
pub fn load(data_dir: &Path) -> anyhow::Result<Vec<Entry>> {
    make_dir(data_dir)?;
    if let Some(v) = read(data_dir)? {
        return Ok(v);
    }
    locked(data_dir, || load_unlocked(data_dir))
}

/// Like [`load`], returning the tokens and the stamp from a single open file so startup cannot pair an older
/// token list with a newer file's stamp.
fn load_stamped(data_dir: &Path) -> anyhow::Result<(Vec<Entry>, Option<Stamp>)> {
    make_dir(data_dir)?;
    if let Some(got) = read_stamped(data_dir)? {
        return Ok(got);
    }
    locked(data_dir, || {
        if let Some(got) = read_stamped(data_dir)? {
            return Ok(got);
        }
        load_unlocked(data_dir)?;
        Ok(read_stamped(data_dir)?.unwrap_or_default())
    })
}

/// [`load`] with the lock held
fn load_unlocked(data_dir: &Path) -> anyhow::Result<Vec<Entry>> {
    if let Some(v) = read(data_dir)? {
        return Ok(v);
    }
    let old = data_dir.join(OLD_TOKEN_FILE);
    let token = match std::fs::read_to_string(&old) {
        Ok(t) if valid_token(t.trim()) => t.trim().to_owned(),
        _ => new_token()?,
    };
    let v = vec![Entry { name: OWNER.into(), role: Role::Operate, token, created: now() }];
    save(data_dir, &v)?;
    let _ = std::fs::remove_file(old);
    Ok(v)
}

/// The tokens as they are on disk; `None` when there is no file yet
/// The tokens and the stamp of the very file they were read from (one open file: a save in between can't give one
/// file's tokens with another's stamp, which would keep the newer tokens from being read)
fn read_stamped(data_dir: &Path) -> anyhow::Result<Option<(Vec<Entry>, Option<Stamp>)>> {
    use std::io::Read;
    let file = tokens_file(data_dir);
    let mut f = match std::fs::File::open(&file) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::Error::new(e).context(file.display().to_string())),
    };
    let stamp = stamp_of(&f);
    let mut b = Vec::new();
    f.read_to_end(&mut b)?;
    let v: Vec<Entry> = serde_json::from_slice(&b).with_context(|| file.display().to_string())?;
    Ok(Some((v.into_iter().filter(|e| valid_token(&e.token)).collect(), stamp)))
}

fn read(data_dir: &Path) -> anyhow::Result<Option<Vec<Entry>>> {
    let file = tokens_file(data_dir);
    match std::fs::read(&file) {
        Ok(b) => {
            let v: Vec<Entry> = serde_json::from_slice(&b).with_context(|| file.display().to_string())?;
            Ok(Some(v.into_iter().filter(|e| valid_token(&e.token)).collect()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(file.display().to_string())),
    }
}

fn save(data_dir: &Path, v: &[Entry]) -> anyhow::Result<()> {
    let mut json = serde_json::to_vec_pretty(v)?;
    json.push(b'\n');
    // Only this user may read it; written whole or not at all.
    ictl_fs::write_atomic_path(&tokens_file(data_dir), &json, 0o600)?;
    Ok(())
}

/// A name the CLI and the task log can show: letters, digits, `-`, `_`, `.`, at most 40
pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.chars().count()) && name.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))
}

/// A new token named `name`
pub fn add(data_dir: &Path, name: &str, role: Role) -> anyhow::Result<Entry> {
    if !valid_name(name) {
        bail!(ictl_l10n::trf!(
            "名字只能用字母、数字和 - _ .，最多 40 个字：{name}",
            "A name takes letters, digits and - _ . only, 40 at most: {name}"
        ));
    }
    locked(data_dir, || add_unlocked(data_dir, name, role))
}

fn add_unlocked(data_dir: &Path, name: &str, role: Role) -> anyhow::Result<Entry> {
    let mut v = load_unlocked(data_dir)?;
    if v.iter().any(|e| e.name == name) {
        bail!(ictl_l10n::trf!(
            "已经有叫 {name} 的令牌了；要换新的用 viewer token show {name} --new",
            "There is already a token named {name}; to replace it: viewer token show {name} --new"
        ));
    }
    let e = Entry { name: name.into(), role, token: new_token()?, created: now() };
    v.push(e.clone());
    save(data_dir, &v)?;
    Ok(e)
}

/// The token named `name`
pub fn get(data_dir: &Path, name: &str) -> anyhow::Result<Entry> {
    load(data_dir)?.into_iter().find(|e| e.name == name).ok_or_else(|| no_such(name))
}

/// A new token in place of `name`'s; its browsers have to log in again
pub fn renew(data_dir: &Path, name: &str) -> anyhow::Result<Entry> {
    locked(data_dir, || renew_unlocked(data_dir, name))
}

fn renew_unlocked(data_dir: &Path, name: &str) -> anyhow::Result<Entry> {
    let mut v = load_unlocked(data_dir)?;
    let e = v.iter_mut().find(|e| e.name == name).ok_or_else(|| no_such(name))?;
    e.token = new_token()?;
    e.created = now();
    let e = e.clone();
    save(data_dir, &v)?;
    Ok(e)
}

/// Removes `name`; the last token that may operate stays (nobody could act otherwise)
pub fn remove(data_dir: &Path, name: &str) -> anyhow::Result<()> {
    locked(data_dir, || remove_unlocked(data_dir, name))
}

fn remove_unlocked(data_dir: &Path, name: &str) -> anyhow::Result<()> {
    let mut v = load_unlocked(data_dir)?;
    let Some(i) = v.iter().position(|e| e.name == name) else { return Err(no_such(name)) };
    if v[i].role == Role::Operate && v.iter().filter(|e| e.role == Role::Operate).count() == 1 {
        bail!(ictl_l10n::trf!(
            "{name} 是最后一个能操作的令牌，不能删；要换掉它用 viewer token show {name} --new",
            "{name} is the last token that may operate, so it stays; to replace it: viewer token show {name} --new"
        ));
    }
    v.remove(i);
    save(data_dir, &v)
}

fn no_such(name: &str) -> anyhow::Error {
    anyhow::anyhow!(ictl_l10n::trf!(
        "没有叫 {name} 的令牌（viewer token list 列出所有令牌）",
        "No token named {name} (viewer token list shows them)"
    ))
}

fn valid_token(t: &str) -> bool {
    t.len() >= 32 && t.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn new_token() -> io::Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut b).map_err(|_| io::Error::other("no random numbers"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Deterministic, one-way principal identifier derived from a login token secret using domain-separated SHA-256.
/// Passed to `ictl_mcp::Principal` so MCP never sees raw token secrets, duplicate token names cannot collide,
/// and rotating a token (`--new`) yields a fresh principal identity.
pub fn principal_id(token: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"ictl-mcp-principal\0");
    ctx.update(token.as_bytes());
    let digest = ctx.finish();
    digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Domain-separated SHA-256 key derived from a task token so HTTP MCP session cleanup never stores raw task secrets.
pub fn task_token_key(token: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"ictl-task-session\0");
    ctx.update(token.as_bytes());
    let digest = ctx.finish();
    let hex: String = digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("tok:{hex}")
}

/// How a request authenticated, used by [`Auth::knows`] to re-verify open streams without conflating
/// browser session cookies (which carry a 30-day server-side TTL) with program Bearer tokens.
#[derive(Debug, Clone)]
enum AuthProof {
    /// Timestamped `v3` browser session cookie (`<issued_unix_secs>.<hmac_hex>`).
    CookieV3(String),
    /// `Authorization: Bearer <token>`, re-checked via [`Who::principal`].
    Bearer,
}

/// Who a request is logged in as
#[derive(Debug, Clone)]
pub struct Who {
    pub name: String,
    pub role: Role,
    /// With `Authorization: Bearer` (a program), not a session cookie (a browser): no `Origin` needed, since a web
    /// page can't make a browser send it
    pub bearer: bool,
    /// Stable, opaque per-token fingerprint ([`principal_id`]) for cross-session HTTP `/mcp` device tracking
    pub principal: String,
    /// Proof presented at login, checked by [`Auth::knows`] while a stream stays open
    proof: AuthProof,
}

impl PartialEq for Who {
    fn eq(&self, other: &Self) -> bool {
        (&self.name, self.role, self.bearer) == (&other.name, other.role, other.bearer)
    }
}

impl Eq for Who {}

/// What a request shows of the login
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A valid session cookie or `Authorization: Bearer` token
    Ok(Who),
    /// Nothing (or only a stale cookie): log in
    Missing,
    /// A wrong token
    Wrong,
    /// Too many wrong tokens just now: not checked
    Limited,
}

/// Which viewer a session is for (docs/dev/multi-instance-plan.md 4.7): every instance's viewer takes the same
/// tokens, but a browser's session is bound to the instance (by its id: a name can be used again) and the port
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub instance: String,
    pub id: String,
    pub port: u16,
}

impl Scope {
    /// The default instance's viewer on `port`
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn default_instance(port: u16) -> Self {
        Self { instance: ictl_protocol::instance::DEFAULT.into(), id: ictl_protocol::instance::DEFAULT_ID.into(), port }
    }
}

/// A token as the viewer checks it
struct Known {
    name: String,
    role: Role,
    token: String,
    principal: String,
    /// HMAC-SHA256 key derived from `token`, reused to mint and verify timestamped `v3` session cookies.
    hmac_key: ring::hmac::Key,
    /// Domain prefix for timestamped `v3` session cookies: `iphone-control viewer session v3 instance=… id=… port=…`.
    v3_prefix: String,
}

impl Known {
    fn of(e: Entry, scope: &Scope) -> Self {
        let hmac_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, e.token.as_bytes());
        let v3_prefix =
            format!("iphone-control viewer session v3 instance={} id={} port={}", scope.instance, scope.id, scope.port);
        let principal = principal_id(&e.token);
        Self { name: e.name, role: e.role, token: e.token, principal, hmac_key, v3_prefix }
    }

    /// Mints a timestamped `v3` session cookie value `<issued_unix_secs>.<hmac_hex>` bound to this token and viewer.
    fn issue_v3(&self, issued_at: u64) -> String {
        let msg = format!("{} iat={issued_at}", self.v3_prefix);
        let mac: String =
            ring::hmac::sign(&self.hmac_key, msg.as_bytes()).as_ref().iter().map(|x| format!("{x:02x}")).collect();
        format!("{issued_at}.{mac}")
    }

    /// Whether `cookie` is a valid, unexpired `v3` session cookie for this token and viewer at Unix timestamp `now`.
    fn has_v3_at(&self, cookie: &str, now: u64) -> bool {
        let Some((ts_str, mac)) = cookie.split_once('.') else {
            return false;
        };
        if ts_str.is_empty() || !ts_str.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(issued) = ts_str.parse::<u64>() else {
            return false;
        };
        if issued > now.saturating_add(MAX_CLOCK_SKEW_SECS) || now.saturating_sub(issued) > SESSION_SECS {
            return false;
        }
        let msg = format!("{} iat={issued}", self.v3_prefix);
        let expected: String =
            ring::hmac::sign(&self.hmac_key, msg.as_bytes()).as_ref().iter().map(|x| format!("{x:02x}")).collect();
        ictl_protocol::constant_time_eq(mac, &expected)
    }

    fn who(&self, proof: AuthProof) -> Who {
        let bearer = matches!(proof, AuthProof::Bearer);
        Who { name: self.name.clone(), role: self.role, bearer, principal: self.principal.clone(), proof }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The tokens, read again when the file changes (`viewer token …` while the viewer runs)
struct Tokens {
    known: Vec<Known>,
    modified: Option<Stamp>,
    generation: u64,
}

/// What tells that the tokens file changed: its time alone misses a change within the same second on file systems
/// that keep whole seconds (a token removed right after another change would stay valid). Each save is a new file
/// renamed into place, so its inode changes every time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    ino: u64,
}

fn stamp(data_dir: &Path) -> Option<Stamp> {
    stamp_of(&std::fs::File::open(tokens_file(data_dir)).ok()?)
}

fn stamp_of(f: &std::fs::File) -> Option<Stamp> {
    let m = f.metadata().ok()?;
    Some(Stamp { modified: m.modified().ok()?, len: m.len(), ino: ictl_fs::unixfs::open_file_id(f).ok()?.1 })
}

pub struct Auth {
    /// `None`: fixed tokens (tests)
    data_dir: Option<PathBuf>,
    scope: Scope,
    tokens: Mutex<Tokens>,
    /// One per port: cookies aren't separated by port, and another viewer on this machine has other tokens
    cookie: String,
    failures: Mutex<VecDeque<Instant>>,
    /// Dedicated failure window for wrong `Iphone-Control-Task-Token` headers so task-token floods are blocked before
    /// hitting the daemon's `task_check` RPC without letting `/login` spam cut off a running remote task.
    task_failures: Mutex<VecDeque<Instant>>,
}

impl Auth {
    /// `<instance> <id>`: whose viewer this is, for the login page's header
    pub fn instance_header(&self) -> String {
        format!("{} {}", self.scope.instance, self.scope.id)
    }

    /// The tokens in `data_dir` ([`load`]), for the default instance's viewer on `port`
    #[cfg(test)]
    pub fn load(data_dir: &Path, port: u16) -> anyhow::Result<Self> {
        Self::load_for(data_dir, Scope::default_instance(port))
    }

    /// The tokens in `data_dir` ([`load`]), for the viewer `scope` says
    pub fn load_for(data_dir: &Path, scope: Scope) -> anyhow::Result<Self> {
        Self::load_for_inner(
            data_dir,
            scope,
            #[cfg(test)]
            || {},
        )
    }

    fn load_for_inner(data_dir: &Path, scope: Scope, #[cfg(test)] after_read: impl FnOnce()) -> anyhow::Result<Self> {
        // Entries and stamp from one open file: a concurrent save in between can't pair one file's tokens with
        // another's stamp, which would keep the newer tokens unread until a restart.
        let (entries, modified) = load_stamped(data_dir)?;
        let known = entries.into_iter().map(|e| Known::of(e, &scope)).collect();
        #[cfg(test)]
        after_read();
        Ok(Self::with(Some(data_dir.to_owned()), Tokens { known, modified, generation: 1 }, scope))
    }

    /// These tokens and no file
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fixed(entries: Vec<Entry>, port: u16) -> Self {
        let scope = Scope::default_instance(port);
        let known = entries.into_iter().map(|e| Known::of(e, &scope)).collect();
        Self::with(None, Tokens { known, modified: None, generation: 1 }, scope)
    }

    fn with(data_dir: Option<PathBuf>, tokens: Tokens, scope: Scope) -> Self {
        let cookie = format!("ictl_viewer_{}", scope.port);
        Self {
            data_dir,
            scope,
            tokens: Mutex::new(tokens),
            cookie,
            failures: Mutex::default(),
            task_failures: Mutex::default(),
        }
    }

    /// The tokens, read again if the file changed. A file that can't be read leaves them as they were
    fn tokens(&self) -> std::sync::MutexGuard<'_, Tokens> {
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = &self.data_dir
            && stamp(dir) != t.modified
            && let Ok(Some((v, modified))) = read_stamped(dir)
        {
            let generation = t.generation.saturating_add(1);
            *t = Tokens { known: v.into_iter().map(|e| Known::of(e, &self.scope)).collect(), modified, generation };
        }
        t
    }

    /// Monotonic token-reload generation, incremented whenever `viewer-tokens.json` is re-read from disk.
    pub fn generation(&self) -> u64 {
        self.tokens().generation
    }

    /// Atomic snapshot of `(generation, active_principals)` read under a single tokens lock so reload-triggered
    /// pruning cannot apply an older generation's token set after a newer reload.
    pub fn active_principals_with_generation(&self) -> (u64, std::collections::HashSet<String>) {
        let t = self.tokens();
        let set = t.known.iter().map(|k| k.principal.clone()).collect();
        (t.generation, set)
    }

    /// Whether the token `who` logged in with is still there (not removed, replaced, or expired since): a stream it
    /// opened ends when it isn't
    pub fn knows(&self, who: &Who) -> bool {
        self.knows_at(who, unix_now())
    }

    fn knows_at(&self, who: &Who, now: u64) -> bool {
        let tokens = self.tokens();
        match &who.proof {
            AuthProof::CookieV3(cookie) => tokens.known.iter().any(|k| k.role == who.role && k.has_v3_at(cookie, now)),
            AuthProof::Bearer => tokens
                .known
                .iter()
                .any(|k| k.role == who.role && ictl_protocol::constant_time_eq(&k.principal, &who.principal)),
        }
    }

    /// The request's session cookie or `Authorization: Bearer` token
    pub fn check(&self, head: &[u8]) -> Verdict {
        self.check_at(head, unix_now())
    }

    fn check_at(&self, head: &[u8], now: u64) -> Verdict {
        let text = String::from_utf8_lossy(head);
        let mut bearer = None;
        for line in text.split("\r\n").skip(1) {
            let Some((k, v)) = line.split_once(':') else { continue };
            let k = k.trim();
            if k.eq_ignore_ascii_case("cookie") {
                let ours = v.split(';').filter_map(|c| c.trim().split_once('=')).find(|(n, _)| *n == self.cookie);
                if let Some((_, v)) = ours {
                    let cookie = v.trim();
                    if let Some(k) = self.tokens().known.iter().find(|k| k.has_v3_at(cookie, now)) {
                        return Verdict::Ok(k.who(AuthProof::CookieV3(cookie.to_owned())));
                    }
                }
            } else if k.eq_ignore_ascii_case("authorization") {
                let v = v.trim();
                if v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") {
                    bearer = Some(v[7..].trim().to_owned());
                }
            }
        }
        match bearer {
            Some(t) => self.try_token(&t),
            None => Verdict::Missing,
        }
    }

    /// A token someone typed or sent: right, or wrong (counted; [`Verdict::Limited`] after too many)
    pub fn try_token(&self, presented: &str) -> Verdict {
        // every token is compared, so the time doesn't tell how many there are before the right one
        let tokens = self.tokens();
        let found = tokens.known.iter().fold(None, |found, k| {
            if ictl_protocol::constant_time_eq(presented.trim(), &k.token) { Some(k) } else { found }
        });
        match found {
            Some(k) => Verdict::Ok(k.who(AuthProof::Bearer)),
            None => self.failed(),
        }
    }

    /// A wrong login token was sent: [`Verdict::Wrong`], or [`Verdict::Limited`] once there were too many. Checked
    /// and counted under one lock: two wrong tokens at the same moment can't both slip under the limit
    pub fn failed(&self) -> Verdict {
        record_failure(&self.failures)
    }

    /// Whether wrong task tokens have already reached `MAX_FAILURES` within `WINDOW`; checked BEFORE calling
    /// `protocol::task_check` so floods cannot bypass rate limiting or exhaust the daemon's control socket.
    pub fn task_token_limited(&self) -> bool {
        let mut f = self.task_failures.lock().unwrap_or_else(|p| p.into_inner());
        recent_failures(&mut f, Instant::now()) >= MAX_FAILURES
    }

    /// Records a wrong `Iphone-Control-Task-Token` attempt against the dedicated task-token failure window.
    pub fn task_token_failed(&self) -> Verdict {
        record_failure(&self.task_failures)
    }

    /// `Set-Cookie` for a browser that logged in with the token named `name`; `secure` over HTTPS (the browser then
    /// only sends it there). Issues a timestamped `v3` cookie enforced server-side for `SESSION_DAYS` days.
    pub fn set_cookie(&self, name: &str, secure: bool) -> String {
        self.set_cookie_at(name, secure, unix_now())
    }

    fn set_cookie_at(&self, name: &str, secure: bool, now: u64) -> String {
        let session = self.tokens().known.iter().find(|k| k.name == name).map(|k| k.issue_v3(now)).unwrap_or_default();
        format!(
            "{}={}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{}",
            self.cookie,
            session,
            SESSION_SECS,
            if secure { "; Secure" } else { "" }
        )
    }
}

fn record_failure(failures: &Mutex<VecDeque<Instant>>) -> Verdict {
    let mut f = failures.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if recent_failures(&mut f, now) >= MAX_FAILURES {
        return Verdict::Limited;
    }
    // counted up to the limit only: a flood doesn't keep it going after the minute
    f.push_back(now);
    Verdict::Wrong
}

/// Drops the failures older than [`WINDOW`] and counts the rest
fn recent_failures(f: &mut std::collections::VecDeque<Instant>, now: Instant) -> usize {
    while f.front().is_some_and(|t| now.duration_since(*t) > WINDOW) {
        f.pop_front();
    }
    f.len()
}

/// The login page ([`login_page`]); its words are filled in from [`LOGIN_TEXT`]
const LOGIN_PAGE: &str = include_str!("login.html");

/// The login page's words: key, Chinese, English. The page is sent in the viewer's language and switches to the
/// other when the browser chose it on the control page (`ictl.lang`), so it carries both
const LOGIN_TEXT: &[(&str, &str, &str)] = &[
    ("page_title", "登录 · iphone-control", "Log in · iphone-control"),
    ("sub", "控制台", "Control page"),
    ("title", "登录控制台", "Log in to the control page"),
    ("lead", "输入令牌后，就能看画面、操作手机。", "Enter the token to watch and control the phone."),
    ("label", "令牌", "Token"),
    ("placeholder", "粘贴令牌", "Paste the token"),
    ("show", "显示令牌", "Show the token"),
    ("hide", "隐藏令牌", "Hide the token"),
    ("submit", "登录", "Log in"),
    ("busy", "正在登录…", "Logging in…"),
    ("help_title", "还没有令牌？", "No token yet?"),
    ("help_run", "在接着手机的那台机器上运行：", "On the machine the phone is connected to, run:"),
    (
        "help_after",
        "它会显示令牌，还有一个点开就能直接登录的链接。",
        "It shows the token, and a link that logs you in directly.",
    ),
    ("copy", "复制", "Copy"),
    ("copied", "已复制", "Copied"),
    ("remember", "登录后这个浏览器会记住 30 天", "This browser stays logged in for 30 days"),
    ("other_lang", "English", "中文"),
    ("err_wrong", "令牌不对：检查一下有没有复制完整。", "That isn't the token: check that it was copied in full."),
    ("err_limited", "错误次数太多，一分钟后再试。", "Too many wrong tokens: try again in a minute."),
];

/// Why the login page is shown again
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginError {
    /// The token sent isn't one of them
    Wrong,
    /// Too many wrong tokens just now ([`Verdict::Limited`])
    Limited,
}

/// The login page, in the viewer's language (`LOGIN_TEXT`)
pub fn login_page(error: Option<LoginError>) -> String {
    let en = matches!(ictl_l10n::lang(), ictl_l10n::Lang::En);
    let text = |zh: &str, e: &str| html_escape(if en { e } else { zh });
    let error = error.map_or_else(String::new, |e| {
        let key = match e {
            LoginError::Wrong => "err_wrong",
            LoginError::Limited => "err_limited",
        };
        let (_, zh, e) = LOGIN_TEXT.iter().find(|(k, ..)| *k == key).expect("in LOGIN_TEXT");
        format!(
            "<p class=\"err\" role=\"alert\"><svg viewBox=\"0 0 16 16\" fill=\"none\" stroke=\"currentColor\" \
             stroke-width=\"1.5\" stroke-linecap=\"round\" aria-hidden=\"true\"><circle cx=\"8\" cy=\"8\" r=\"6.5\"/>\
             <path d=\"M8 4.75v3.75M8 11h.01\"/></svg><span data-t=\"{key}\">{}</span></p>",
            text(zh, e)
        )
    });
    let both: serde_json::Map<String, serde_json::Value> =
        LOGIN_TEXT.iter().map(|(k, zh, e)| ((*k).to_owned(), serde_json::json!([zh, e]))).collect();
    // inside <script>: no "</" that could end it
    let strings = serde_json::Value::Object(both).to_string().replace("</", "<\\/");
    let mut page = LOGIN_PAGE
        .replace("{{error}}", &error)
        .replace("{{strings}}", &strings)
        .replace("{{lang}}", if en { "en" } else { "zh" })
        .replace("{{html_lang}}", if en { "en" } else { "zh-CN" });
    for (key, zh, e) in LOGIN_TEXT {
        page = page.replace(&format!("{{{{{key}}}}}"), &text(zh, e));
    }
    page
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// `token=…` from a login form (`application/x-www-form-urlencoded`)
pub fn form_token(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    text.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "token").then(|| super::percent_decode(&v.replace('+', " ")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data directory others can read (on another drive, say) is closed to them with the tokens and the TLS key in it,
    /// made now or by an earlier version
    #[cfg(windows)]
    #[test]
    fn tokens_and_tls_key_are_closed_to_other_users() {
        let tmp = tempfile::tempdir().unwrap();
        let open = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            // S-1-1-0: Everyone
            let done = std::process::Command::new("icacls").arg(dir).args(["/grant", "*S-1-1-0:(OI)(CI)R"]).output();
            assert!(done.unwrap().status.success());
        };
        let closed = |dir: &Path| !ictl_fs::win_acl::make_private(dir).unwrap();
        for _ in 0..2 {
            open(tmp.path());
            load(tmp.path()).unwrap();
            assert!(closed(tmp.path()));
        }
        let data = tmp.path().join("data");
        open(&data);
        crate::tls::Tls::made(&data, &["localhost".into()]).unwrap();
        assert!(closed(&data.join("viewer-tls")));
    }

    fn head(lines: &[&str]) -> Vec<u8> {
        let mut h = String::from("GET /api/info HTTP/1.1\r\nHost: 127.0.0.1:8202\r\n");
        for l in lines {
            h.push_str(l);
            h.push_str("\r\n");
        }
        h.push_str("\r\n");
        h.into_bytes()
    }

    fn entry(name: &str, role: Role, c: char) -> Entry {
        Entry { name: name.into(), role, token: c.to_string().repeat(64), created: 0 }
    }

    fn who(name: &str, role: Role, bearer: bool) -> Verdict {
        let proof = if bearer { AuthProof::Bearer } else { AuthProof::CookieV3(String::new()) };
        Verdict::Ok(Who { name: name.into(), role, bearer, principal: String::new(), proof })
    }

    #[test]
    fn the_owner_is_made_once_from_the_earlier_single_token() {
        use ictl_fs::unixfs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(OLD_TOKEN_FILE), format!("{}\n", "a".repeat(64))).unwrap();
        let v = load(tmp.path()).unwrap();
        assert_eq!((v.len(), v[0].name.as_str(), v[0].role), (1, OWNER, Role::Operate));
        assert_eq!(v[0].token, "a".repeat(64), "upgrading keeps the token: nobody logs in again");
        assert!(!tmp.path().join(OLD_TOKEN_FILE).exists());
        let mode = std::fs::metadata(tokens_file(tmp.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load(tmp.path()).unwrap()[0].token, v[0].token, "kept");

        let fresh = tempfile::tempdir().unwrap();
        let t = &load(fresh.path()).unwrap()[0].token;
        assert!(t.len() == 64 && valid_token(t));
    }

    /// Commands adding tokens at once each keep theirs: the read-change-write is done one after the other
    #[test]
    fn tokens_added_at_once_are_all_kept() {
        let tmp = tempfile::tempdir().unwrap();
        load(tmp.path()).unwrap();
        let dir = tmp.path().to_owned();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || add(&dir, &format!("t{i}"), Role::View).unwrap())
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let names: Vec<String> = load(&dir).unwrap().into_iter().map(|e| e.name).collect();
        for i in 0..8 {
            assert!(names.contains(&format!("t{i}")), "{names:?}");
        }
    }

    /// A token removed is let go of at once, also when the file's time reads the same (a file system keeping whole
    /// seconds, a change within the same one)
    #[test]
    fn a_removed_token_is_noticed_within_the_same_second() {
        let tmp = tempfile::tempdir().unwrap();
        load(tmp.path()).unwrap();
        let tv = add(tmp.path(), "tv", Role::View).unwrap();
        let auth = Auth::load(tmp.path(), 8200).unwrap();
        let Verdict::Ok(who) = auth.try_token(&tv.token) else { panic!("logs in") };
        assert!(auth.knows(&who));
        let file = tokens_file(tmp.path());
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        remove(tmp.path(), "tv").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(before))
            .unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), before, "the same time");
        assert!(!auth.knows(&who), "noticed all the same");
    }

    /// A token added or removed by another process between reading `viewer-tokens.json` and finishing `Auth::load_for`
    /// must not be hidden by pairing the older token list with the newer file's stamp.
    #[test]
    fn a_token_added_while_startup_reads_the_file_is_not_lost() {
        let tmp = tempfile::tempdir().unwrap();
        load(tmp.path()).unwrap();

        // 1. Concurrent `add` landing right after `load_stamped` read the old file: the cached stamp belongs to the
        //    old inode, so the first lookup reloads and accepts the new token (reverting to `stamp(data_dir)` after
        //    reading pairs the old list with the new inode and rejects `added` permanently).
        let mut added = None;
        let auth = Auth::load_for_inner(tmp.path(), Scope::default_instance(8200), || {
            added = Some(add(tmp.path(), "tv", Role::View).unwrap());
        })
        .unwrap();
        let added = added.unwrap();
        assert!(
            matches!(auth.try_token(&added.token), Verdict::Ok(_)),
            "token added during startup load must be reloaded and accepted"
        );

        // 2. Concurrent `remove` landing in the same window must likewise be noticed immediately rather than keeping
        //    the removed token usable.
        let auth2 = Auth::load_for_inner(tmp.path(), Scope::default_instance(8200), || {
            remove(tmp.path(), "tv").unwrap();
        })
        .unwrap();
        assert_eq!(
            auth2.try_token(&added.token),
            Verdict::Wrong,
            "token removed during startup load must be rejected after reload"
        );
    }
    #[test]
    fn tokens_are_added_renewed_and_removed_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = load(tmp.path()).unwrap().remove(0);
        let tv = add(tmp.path(), "客厅电视", Role::View).unwrap();
        assert_eq!(tv.role, Role::View);
        assert!(add(tmp.path(), "客厅电视", Role::Operate).is_err(), "taken");
        assert!(add(tmp.path(), "has space", Role::View).is_err());
        assert!(add(tmp.path(), "", Role::View).is_err());
        assert_eq!(get(tmp.path(), "客厅电视").unwrap().token, tv.token);
        let renewed = renew(tmp.path(), "客厅电视").unwrap();
        assert_ne!(renewed.token, tv.token);
        assert_eq!(get(tmp.path(), OWNER).unwrap().token, owner.token, "the others stay");
        assert!(remove(tmp.path(), OWNER).is_err(), "the last that may operate");
        remove(tmp.path(), "客厅电视").unwrap();
        assert!(get(tmp.path(), "客厅电视").is_err());
        add(tmp.path(), "ci", Role::Operate).unwrap();
        remove(tmp.path(), OWNER).unwrap();
        assert!(remove(tmp.path(), "nobody").is_err());
    }

    #[test]
    fn a_session_cookie_or_a_bearer_token_says_who() {
        let auth = Auth::fixed(vec![entry(OWNER, Role::Operate, 'a'), entry("tv", Role::View, 'b')], 8202);
        let cookie = auth.set_cookie("tv", false);
        let pair = cookie.split(';').next().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && !cookie.contains("Secure"));
        assert!(auth.set_cookie(OWNER, true).ends_with("; Secure"));
        assert!(!pair.contains(&"b".repeat(64)), "the cookie doesn't carry the token");
        assert_ne!(pair, auth.set_cookie(OWNER, false).split(';').next().unwrap(), "one session per token");

        assert_eq!(auth.check(&head(&[])), Verdict::Missing);
        assert_eq!(auth.check(&head(&[&format!("Cookie: theme=dark; {pair}")])), who("tv", Role::View, false));
        assert_eq!(auth.check(&head(&["Cookie: ictl_viewer_8202=deadbeef"])), Verdict::Missing, "stale: log in");
        assert_eq!(auth.check(&head(&[&format!("Cookie: {}", pair.replace("8202", "8203"))])), Verdict::Missing);
        let bearer = |t: char| format!("Authorization: Bearer {}", t.to_string().repeat(64));
        assert_eq!(auth.check(&head(&[&bearer('a')])), who(OWNER, Role::Operate, true));
        assert_eq!(auth.check(&head(&[&bearer('b').to_lowercase()])), who("tv", Role::View, true));
        assert_eq!(auth.check(&head(&["Authorization: Bearer nope"])), Verdict::Wrong);
        assert_eq!(auth.check(&head(&["Authorization: Basic Zm9vOmJhcg=="])), Verdict::Missing);
        // another set of tokens: the old sessions end
        let other = Auth::fixed(vec![entry(OWNER, Role::Operate, 'c')], 8202);
        assert_eq!(other.check(&head(&[&format!("Cookie: {pair}")])), Verdict::Missing);
    }

    /// A session belongs to the viewer it was made by: its instance (by id) and port. Another instance's viewer, or a
    /// new instance given the port of one removed, doesn't take it; legacy static `v1` cookies are rejected everywhere.
    #[test]
    fn a_session_is_the_instance_s_it_was_made_for() {
        let tokens = || vec![entry(OWNER, Role::Operate, 'a')];
        let scoped = |instance: &str, id: &str, port| {
            let scope = Scope { instance: instance.into(), id: id.into(), port };
            let known = tokens().into_iter().map(|e| Known::of(e, &scope)).collect();
            Auth::with(None, Tokens { known, modified: None, generation: 1 }, scope)
        };
        let cookie = |a: &Auth| a.set_cookie(OWNER, false).split(';').next().unwrap().to_owned();
        let default = Auth::fixed(tokens(), 8200);
        let ipad = scoped("ipad", "3f2a", 8203);
        let ok = |a: &Auth, c: &str| matches!(a.check(&head(&[&format!("Cookie: {c}")])), Verdict::Ok(_));
        assert!(ok(&ipad, &cookie(&ipad)) && ok(&default, &cookie(&default)));
        let moved = cookie(&default).replace("8200", "8203");
        assert!(!ok(&ipad, &moved), "the default instance's session isn't the instance's");
        let reused = scoped("ipad", "77aa", 8203);
        assert!(!ok(&reused, &cookie(&ipad)), "removed and added again: a new id, the old sessions end");
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, "a".repeat(64).as_bytes());
        let v1: String = ring::hmac::sign(&key, b"iphone-control viewer session v1")
            .as_ref()
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        assert!(!ok(&default, &format!("ictl_viewer_8200={v1}")), "legacy static v1 cookie must be rejected");
        assert!(!ok(&ipad, &format!("ictl_viewer_8203={v1}")));
    }

    /// `viewer token …` while the viewer runs takes effect without a restart
    #[test]
    fn the_viewer_follows_changes_to_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let auth = Auth::load(tmp.path(), 8202).unwrap();
        let owner = get(tmp.path(), OWNER).unwrap();
        let session = auth.set_cookie(OWNER, false).split(';').next().unwrap().to_owned();
        let Verdict::Ok(was) = auth.try_token(&owner.token) else { panic!("the owner's token") };
        assert!(auth.knows(&was));
        let tv = add(tmp.path(), "tv", Role::View).unwrap();
        let Verdict::Ok(watching) = auth.try_token(&tv.token) else { panic!("tv's token") };
        assert_eq!(
            watching,
            Who {
                name: "tv".into(),
                role: Role::View,
                bearer: true,
                principal: String::new(),
                proof: AuthProof::Bearer
            }
        );
        // Pin mtime identical across a same-length `renew` so reload detection must rely solely on the inode change.
        let file = tokens_file(tmp.path());
        let before = std::fs::metadata(&file).unwrap();
        let before_mtime = before.modified().unwrap();
        let before_id = ictl_fs::unixfs::file_id(&file).unwrap();
        let renewed = renew(tmp.path(), OWNER).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(before_mtime))
            .unwrap();
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(after.modified().unwrap(), before_mtime, "mtime pinned identical");
        assert_eq!(after.len(), before.len(), "renew replaces a 64-hex token with equal length");
        assert_ne!(ictl_fs::unixfs::file_id(&file).unwrap(), before_id, "atomic rename must allocate a fresh inode");
        assert_eq!(auth.try_token(&owner.token), Verdict::Wrong, "the old token");
        assert_eq!(auth.check(&head(&[&format!("Cookie: {session}")])), Verdict::Missing, "and its sessions");
        assert!(!auth.knows(&was), "what it opened ends: the token was replaced");
        let Verdict::Ok(now) = auth.try_token(&renewed.token) else { panic!("the new token") };
        assert!(auth.knows(&now) && auth.knows(&watching));
        remove(tmp.path(), "tv").unwrap();
        assert!(!auth.knows(&watching), "and when it was removed");
    }

    #[test]
    fn wrong_tokens_are_limited_but_right_ones_get_in() {
        let auth = Auth::fixed(vec![entry(OWNER, Role::Operate, 'a')], 8202);
        let session = auth.set_cookie(OWNER, false).split(';').next().unwrap().to_owned();
        for _ in 0..MAX_FAILURES {
            assert_eq!(auth.try_token("guess"), Verdict::Wrong);
        }
        assert_eq!(auth.try_token("guess"), Verdict::Limited);
        // sending wrong tokens doesn't lock out those who have the right one
        assert!(matches!(auth.try_token(&"a".repeat(64)), Verdict::Ok(_)), "a right token gets in");
        assert!(
            matches!(auth.check(&head(&[&format!("Cookie: {session}")])), Verdict::Ok(_)),
            "logged-in browsers go on"
        );
        for _ in 0..100 {
            auth.try_token("guess");
        }
        assert_eq!(auth.failures.lock().unwrap().len(), MAX_FAILURES, "a flood isn't counted past the limit");
        // the minute is over
        auth.failures.lock().unwrap().iter_mut().for_each(|t| *t -= WINDOW + Duration::from_secs(1));
        assert_eq!(auth.try_token("guess"), Verdict::Wrong);
    }

    #[test]
    fn the_login_form_and_page() {
        assert_eq!(form_token(b"token=abc%2Bd+e&x=1").as_deref(), Some("abc+d e"));
        assert_eq!(form_token(b"x=1"), None);
        let page = login_page(Some(LoginError::Wrong));
        assert!(page.contains("action=\"/login\"") && page.contains("role=\"alert\""));
        assert!(!page.contains("{{"), "every placeholder is filled in");
        assert!(!login_page(None).contains("role=\"alert\""));
        // both languages ride along for the page to switch to the browser's choice
        for (key, zh, en) in LOGIN_TEXT {
            assert!(page.contains(&format!("\"{key}\":")), "{key}");
            assert!(!zh.contains('<') && !en.contains('<'), "{key}: plain text, set with textContent");
        }
        let keys: Vec<&str> = LOGIN_TEXT.iter().map(|(k, ..)| *k).collect();
        for used in LOGIN_PAGE.split("data-t=\"").skip(1).filter_map(|s| s.split('"').next()) {
            assert!(keys.contains(&used), "the page uses {used}, which LOGIN_TEXT doesn't have");
        }
    }

    #[test]
    fn principal_id_is_unique_per_token_secret_and_generation_tracks_reloads() {
        // Golden vector: SHA-256(b"ictl-mcp-principal\0" || b"test-token-vector")[..16].
        // Pins the domain-separation prefix and truncation so future refactors cannot silently drop it.
        assert_eq!(
            principal_id("test-token-vector"),
            "0da494c0c9ed75d825f1c3cf77d01f12",
            "principal_id must keep its domain-separated SHA-256 golden vector"
        );

        let tmp = tempfile::tempdir().unwrap();
        let auth = Auth::load(tmp.path(), 8202).unwrap();
        let g1 = auth.generation();
        let owner1 = get(tmp.path(), OWNER).unwrap();
        let fp1 = principal_id(&owner1.token);
        assert_eq!(fp1.len(), 32);
        assert!(!fp1.contains(&owner1.token[..8]), "principal fingerprint must not leak token bytes");
        assert_eq!(fp1, principal_id(&owner1.token), "deterministic across restarts");
        let Verdict::Ok(w1) = auth.try_token(&owner1.token) else { panic!() };
        assert_eq!(w1.principal, fp1);
        assert!(auth.active_principals_with_generation().1.contains(&fp1));

        // Rotating the same-named `owner` token produces a fresh principal fingerprint and bumps reload generation.
        let owner2 = renew(tmp.path(), OWNER).unwrap();
        let fp2 = principal_id(&owner2.token);
        assert_ne!(fp1, fp2, "renewed token with the same name must get a distinct principal id");
        let g2 = auth.generation();
        assert!(g2 > g1, "token file reload must advance generation");
        let (_, active) = auth.active_principals_with_generation();
        assert!(!active.contains(&fp1) && active.contains(&fp2));
    }

    #[test]
    fn v3_session_cookie_enforces_server_side_expiry_and_tamper_resistance() {
        let auth = Auth::fixed(vec![entry(OWNER, Role::Operate, 'a')], 8202);
        let t0 = 1_750_000_000u64;
        let raw_cookie = auth.set_cookie_at(OWNER, false, t0);
        let pair = raw_cookie.split(';').next().unwrap().to_owned();
        let (_, val) = pair.split_once('=').unwrap();
        assert!(val.starts_with(&format!("{t0}.")), "v3 cookie must embed issued timestamp: {val}");

        // Valid at issuance and up to the exact 30-day boundary.
        let Verdict::Ok(w) = auth.check_at(&head(&[&format!("Cookie: {pair}")]), t0) else { panic!("valid at t0") };
        assert!(auth.knows_at(&w, t0 + SESSION_SECS), "still valid at exact 30-day expiry boundary");
        assert!(matches!(auth.check_at(&head(&[&format!("Cookie: {pair}")]), t0 + SESSION_SECS), Verdict::Ok(_)));

        // Expired 1 second past 30 days: both `check_at` and `knows_at` must reject it.
        assert_eq!(auth.check_at(&head(&[&format!("Cookie: {pair}")]), t0 + SESSION_SECS + 1), Verdict::Missing);
        assert!(!auth.knows_at(&w, t0 + SESSION_SECS + 1), "expired cookie must terminate open streams");

        // Clock skew tolerance: small backward skew (<= 300 s) accepted, far-future timestamp rejected.
        assert!(matches!(
            auth.check_at(&head(&[&format!("Cookie: {pair}")]), t0 - MAX_CLOCK_SKEW_SECS),
            Verdict::Ok(_)
        ));
        assert_eq!(auth.check_at(&head(&[&format!("Cookie: {pair}")]), t0 - MAX_CLOCK_SKEW_SECS - 1), Verdict::Missing);

        // Tampering with the timestamp invalidates the HMAC.
        let (_, mac) = val.split_once('.').unwrap();
        let tampered = format!("ictl_viewer_8202={}.{mac}", t0 + 1);
        assert_eq!(auth.check_at(&head(&[&format!("Cookie: {tampered}")]), t0 + 1), Verdict::Missing);
    }

    #[test]
    fn task_token_failures_rate_limit_independently_of_login_failures() {
        let auth = Auth::fixed(vec![entry(OWNER, Role::Operate, 'a')], 8202);
        assert!(!auth.task_token_limited());
        for _ in 0..MAX_FAILURES {
            assert_eq!(auth.task_token_failed(), Verdict::Wrong);
        }
        assert!(auth.task_token_limited());
        assert_eq!(auth.task_token_failed(), Verdict::Limited);
        // Login failure counter stays independent.
        assert_eq!(auth.try_token("wrong-login"), Verdict::Wrong);
        // Domain-separated task_token_key is deterministic, pinned by golden vector, and never leaks raw token text.
        assert_eq!(task_token_key("test-task-token"), "tok:2dce41619d8d7e28e480607745985bec");
        let k1 = task_token_key("secret-task-token-123");
        assert!(k1.starts_with("tok:") && k1.len() == 36);
        assert!(!k1.contains("secret"));
        assert_eq!(k1, task_token_key("secret-task-token-123"));
        assert_ne!(k1, task_token_key("secret-task-token-456"));
    }

    #[derive(Deserialize)]
    struct AuthFixtureFile {
        tokens: Vec<Entry>,
        cookies: Vec<CookieFixture>,
        legacy_single_token_file: LegacySingleTokenFixture,
    }

    #[derive(Deserialize)]
    struct ScopeFixture {
        instance: String,
        id: String,
        port: u16,
    }

    #[derive(Deserialize)]
    struct CookieFixture {
        name: String,
        version: String,
        token_name: String,
        role: Role,
        secure: bool,
        issued_at: Option<u64>,
        scope: ScopeFixture,
        set_cookie: String,
        cookie_pair: String,
        cookie_value: String,
    }

    #[derive(Deserialize)]
    struct LegacySingleTokenFixture {
        relative_path: String,
        raw_contents_exact: String,
        raw_contents_with_newline: String,
        expected_migrated_owner_token: String,
    }

    fn load_auth_fixtures() -> AuthFixtureFile {
        serde_json::from_str(include_str!("../testdata/auth_legacy_fixtures.json")).expect("valid auth fixtures JSON")
    }

    fn auth_for_fixture_scope(tokens: &[Entry], s: &ScopeFixture) -> Auth {
        let scope = Scope { instance: s.instance.clone(), id: s.id.clone(), port: s.port };
        let known = tokens.iter().cloned().map(|e| Known::of(e, &scope)).collect();
        Auth::with(None, Tokens { known, modified: None, generation: 1 }, scope)
    }

    /// D26: real historical static `v1` (v0.3.2) and `v2` (v0.3.8) cookies from `testdata/auth_legacy_fixtures.json`
    /// must be rejected by both `check_at` and `knows_at`, while `v3` cookies stay accepted within 30 days and are
    /// rejected immediately after expiry.
    #[test]
    fn legacy_v1_and_v2_cookies_from_fixtures_are_rejected_while_v3_is_accepted() {
        let fixtures = load_auth_fixtures();
        assert_eq!(fixtures.cookies.len(), 8);
        let mut rejected_legacy = 0usize;
        let mut accepted_v3 = 0usize;

        for c in &fixtures.cookies {
            let auth = auth_for_fixture_scope(&fixtures.tokens, &c.scope);
            let now = c.issued_at.unwrap_or(1_750_000_000);
            let req = head(&[&format!("Cookie: {}", c.cookie_pair)]);

            match c.version.as_str() {
                "v1" | "v2" => {
                    assert_eq!(auth.check_at(&req, now), Verdict::Missing, "{} must be rejected", c.name);
                    let forged = Who {
                        name: c.token_name.clone(),
                        role: c.role,
                        bearer: false,
                        principal: String::new(),
                        proof: AuthProof::CookieV3(c.cookie_value.clone()),
                    };
                    assert!(!auth.knows_at(&forged, now), "{} must fail knows_at too", c.name);
                    rejected_legacy += 1;
                }
                "v3" => {
                    let issued = c.issued_at.expect("v3 fixture has issued_at");
                    assert_eq!(auth.set_cookie_at(&c.token_name, c.secure, issued), c.set_cookie, "{}", c.name);
                    let Verdict::Ok(w) = auth.check_at(&req, issued) else {
                        panic!("valid v3 fixture {} must be accepted", c.name);
                    };
                    assert_eq!(w.name, c.token_name, "{}", c.name);
                    assert_eq!(w.role, c.role, "{}", c.name);
                    assert!(!w.bearer, "{}", c.name);
                    assert!(auth.knows_at(&w, issued), "{}", c.name);
                    assert!(auth.knows_at(&w, issued + SESSION_SECS), "{}", c.name);
                    assert_eq!(auth.check_at(&req, issued + SESSION_SECS + 1), Verdict::Missing, "{}", c.name);
                    assert!(!auth.knows_at(&w, issued + SESSION_SECS + 1), "{}", c.name);
                    accepted_v3 += 1;
                }
                other => panic!("unexpected fixture version {other}"),
            }
        }
        assert_eq!(rejected_legacy, 5, "expected 2 v1 + 3 v2 fixtures");
        assert_eq!(accepted_v3, 3, "expected 3 v3 fixtures");
    }

    /// `set_cookie` must only ever mint timestamped `v3` cookies (`<unix_secs>.<64-hex>`), never static `v1`/`v2`.
    #[test]
    fn set_cookie_only_issues_v3_format() {
        let fixtures = load_auth_fixtures();
        let legacy_values: std::collections::HashSet<&str> = fixtures
            .cookies
            .iter()
            .filter(|c| c.version == "v1" || c.version == "v2")
            .map(|c| c.cookie_value.as_str())
            .collect();

        for (scope, name, secure) in [
            (Scope::default_instance(8202), OWNER, false),
            (Scope::default_instance(8202), "tv", true),
            (Scope { instance: "ipad".into(), id: "3f2a".into(), port: 8203 }, OWNER, false),
        ] {
            let known = fixtures.tokens.iter().cloned().map(|e| Known::of(e, &scope)).collect();
            let auth = Auth::with(None, Tokens { known, modified: None, generation: 1 }, scope.clone());
            let before = unix_now();
            let header = auth.set_cookie(name, secure);
            let after = unix_now();
            let pair = header.split(';').next().unwrap();
            let (cookie_name, value) = pair.split_once('=').unwrap();
            assert_eq!(cookie_name, format!("ictl_viewer_{}", scope.port));
            assert!(!legacy_values.contains(value), "set_cookie must never emit legacy v1/v2 value");
            let (ts_str, mac) = value.split_once('.').expect("v3 cookie must have <iat>.<hmac> format");
            let issued: u64 = ts_str.parse().expect("v3 prefix must be unix seconds");
            assert!((before..=after).contains(&issued), "issued timestamp {issued} out of [{before}, {after}]");
            assert!(
                mac.len() == 64 && mac.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "v3 HMAC must be 64 lowercase hex chars: {mac}"
            );
            assert!(matches!(auth.check(&head(&[&format!("Cookie: {pair}")])), Verdict::Ok(_)));
        }
    }

    /// Bearer `AuthProof::Bearer` is decoupled from `v3` browser cookie TTL and revokes immediately when the token
    /// is renewed (`--new`), removed, or has its role changed.
    #[test]
    fn bearer_proof_is_decoupled_from_v3_ttl_and_revokes_immediately_on_renew_or_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let auth = Auth::load(tmp.path(), 8202).unwrap();
        let owner = get(tmp.path(), OWNER).unwrap();
        let tv = add(tmp.path(), "tv", Role::View).unwrap();

        let t0 = 1_750_000_000u64;
        let owner_cookie_pair = auth.set_cookie_at(OWNER, false, t0).split(';').next().unwrap().to_owned();
        let tv_cookie_pair = auth.set_cookie_at("tv", false, t0).split(';').next().unwrap().to_owned();

        let Verdict::Ok(owner_bearer) = auth.try_token(&owner.token) else { panic!("owner bearer") };
        let Verdict::Ok(owner_cookie) = auth.check_at(&head(&[&format!("Cookie: {owner_cookie_pair}")]), t0) else {
            panic!("owner cookie")
        };
        let Verdict::Ok(tv_bearer) = auth.try_token(&tv.token) else { panic!("tv bearer") };
        let Verdict::Ok(tv_cookie) = auth.check_at(&head(&[&format!("Cookie: {tv_cookie_pair}")]), t0) else {
            panic!("tv cookie")
        };

        // Bearer proof stays valid past the 30-day browser cookie TTL while the cookie expires.
        let far_future = t0 + SESSION_SECS + 86_400 * 365;
        assert!(auth.knows_at(&owner_bearer, far_future), "Bearer must not expire on browser cookie TTL");
        assert!(!auth.knows_at(&owner_cookie, t0 + SESSION_SECS + 1), "v3 cookie must expire after 30 days");

        // Renewing `owner` keeps the name `"owner"` but rotates its secret/principal: both old Bearer and old Cookie fail.
        let renewed = renew(tmp.path(), OWNER).unwrap();
        assert!(!auth.knows_at(&owner_bearer, t0), "renewed token must revoke old Bearer proof immediately");
        assert!(!auth.knows_at(&owner_cookie, t0), "renewed token must revoke old v3 cookie immediately");
        let Verdict::Ok(new_owner_bearer) = auth.try_token(&renewed.token) else { panic!("renewed owner bearer") };
        assert!(auth.knows_at(&new_owner_bearer, t0));
        assert!(auth.knows_at(&tv_bearer, t0) && auth.knows_at(&tv_cookie, t0), "unrelated token stays valid");

        // Removing `tv` revokes both its Bearer proof and its v3 cookie immediately.
        remove(tmp.path(), "tv").unwrap();
        assert!(!auth.knows_at(&tv_bearer, t0), "removed token must revoke Bearer proof immediately");
        assert!(!auth.knows_at(&tv_cookie, t0), "removed token must revoke v3 cookie immediately");

        // Downgrading a token's role in viewer-tokens.json revokes existing sessions carrying the old role.
        let mut entries = load(tmp.path()).unwrap();
        let renewed_cookie_pair = auth.set_cookie_at(OWNER, false, t0).split(';').next().unwrap().to_owned();
        let Verdict::Ok(renewed_cookie) = auth.check_at(&head(&[&format!("Cookie: {renewed_cookie_pair}")]), t0) else {
            panic!("renewed owner cookie")
        };
        entries[0].role = Role::View;
        save(tmp.path(), &entries).unwrap();
        assert!(!auth.knows_at(&new_owner_bearer, t0), "role change must revoke Bearer proof");
        assert!(!auth.knows_at(&renewed_cookie, t0), "role change must revoke v3 cookie");
    }

    /// One-way upgrade migration from pre-multi-token `viewer-token` (8a6ee57) to `viewer-tokens.json`.
    #[test]
    fn legacy_single_token_file_fixture_migrates_to_owner_entry() {
        use ictl_fs::unixfs::PermissionsExt;
        let fixtures = load_auth_fixtures();
        let f = &fixtures.legacy_single_token_file;
        assert_eq!(f.relative_path, OLD_TOKEN_FILE);

        for (label, raw) in [("exact", &f.raw_contents_exact), ("with_newline", &f.raw_contents_with_newline)] {
            let tmp = tempfile::tempdir().unwrap();
            let old_path = tmp.path().join(&f.relative_path);
            std::fs::write(&old_path, raw).unwrap();
            let loaded = load(tmp.path()).unwrap();
            assert_eq!(loaded.len(), 1, "{label}");
            assert_eq!(loaded[0].name, OWNER, "{label}");
            assert_eq!(loaded[0].role, Role::Operate, "{label}");
            assert_eq!(loaded[0].token, f.expected_migrated_owner_token, "{label}");
            assert!(!old_path.exists(), "{label}: old viewer-token must be deleted after migration");
            let mode = std::fs::metadata(tokens_file(tmp.path())).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{label}");
        }
    }
}
