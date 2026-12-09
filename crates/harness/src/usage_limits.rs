//! Claude's 5-hour and weekly usage limits, and Codex's rate-limit windows.
//!
//! [`agents::claude_login`](crate::agents) only probes whether the OAuth
//! credential *exists* — it never reads it, by design. Showing the actual
//! percentage used needs the real number, though, and the only source for
//! that is Anthropic's own usage endpoint: the same one the CLI's `/usage`
//! command and its interactive status-line hook read from. So this module is
//! the one deliberate exception: it reads the access token, attaches it to a
//! single GET, and drops it. The token is never written to disk, cached, or
//! logged.
//!
//! Both endpoints are strict about how often they are called: Anthropic
//! answers 429 with a `retry-after` once it has seen too many requests, so
//! every caller in the app (composer, Usage page, accounts page, mobile)
//! funnels through this module, which serves a short-lived cache instead of
//! letting each surface hit the endpoint on its own.
//!
//! Reference: the same two-step lookup (credentials file, else Keychain) and
//! the same endpoint are what community status-line tools for Claude Code
//! use — there is no documented, official API for this. The Codex windows
//! come from the ChatGPT backend the CLI itself talks to when signed in with
//! a ChatGPT account (`~/.codex/auth.json`); there is no documented API for
//! that either.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// One rolling or weekly window's usage, as Anthropic's usage endpoint
/// reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// 0-100.
    pub used_percent: f64,
    /// ISO 8601, passed through verbatim — the frontend parses it with
    /// `Date`, which already understands the format the endpoint sends.
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeUsage {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    /// Sonnet-specific weekly quota, on plans that split it out.
    pub seven_day_sonnet: Option<UsageWindow>,
}

/// One Codex rate-limit window. The ChatGPT backend reports its windows in
/// seconds (`limit_window_seconds` — a five-hour window on paid plans, a
/// month-long one on free) and its reset as a Unix timestamp, so the frontend
/// gets both raw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodexWindow {
    /// 0-100.
    pub used_percent: f64,
    /// Unix seconds, or `None` when not reported.
    pub resets_at_epoch: Option<i64>,
    /// How long the window is, in seconds, when reported.
    pub window_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodexUsage {
    /// The plan's main rate-limit window ("primary" in the backend's reply).
    pub primary: Option<CodexWindow>,
    /// The weekly window, when the plan splits it out (`secondary`).
    pub secondary: Option<CodexWindow>,
    /// The plan window is spent ("limit_reached" in the reply).
    pub limit_reached: bool,
    /// `free`, `plus`, `pro`, … as the reply's `plan_type`.
    pub plan: Option<String>,
}

/// One quota bucket reported by `agy usage --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AntigravityBucket {
    pub id: String,
    pub group: String,
    pub name: String,
    pub description: Option<String>,
    pub window: String,
    /// 0-100, derived from `1.0 - remaining_fraction`.
    pub used_percent: f64,
    pub resets_at: Option<String>,
}

/// Antigravity account quota from `agy usage --json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AntigravityUsage {
    pub five_hour: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub buckets: Vec<AntigravityBucket>,
}

/// Cache rows served between the endpoint calls. Anthropic's endpoint stays
/// quiet for a couple of minutes after a 429, so the cache answers for the
/// both of us: fresh for the TTL, then still the last *real* reading while
/// we're locked out — silence from the endpoint never invents a number.
struct Cache<T> {
    last: Option<(Instant, T)>,
    /// Until when we shouldn't ask the endpoint again (from `retry-after`).
    retry_until: Option<Instant>,
    /// Last time the endpoint answered successfully — locked-out 429s don't
    /// move this, so an old reading is called old, not fresh.
    last_success: Option<Instant>,
}

const CACHE_TTL: Duration = Duration::from_secs(60);
/// Without a `retry-after` header, wait this long before the next attempt.
const BACKOFF: Duration = Duration::from_secs(120);
/// `retry-after` is trusted only this far — longer values are clamped to it.
const MAX_RETRY: Duration = Duration::from_secs(300);

impl<T> Cache<T> {
    fn new() -> Self {
        Cache {
            last: None,
            retry_until: None,
            last_success: None,
        }
    }

    fn fresh(&self, now: Instant) -> Option<&T> {
        self.last
            .iter()
            .flat_map(|(at, usage)| (*at + CACHE_TTL >= now).then_some(usage))
            .next()
    }

    fn latest(&self) -> Option<&T> {
        self.last.as_ref().map(|(_, usage)| usage)
    }

    fn record(&mut self, usage: T, now: Instant) {
        self.last = Some((now, usage));
        self.last_success = Some(now);
        self.retry_until = None;
    }
}

fn claude_cache() -> &'static Mutex<Cache<ClaudeUsage>> {
    static CACHE: OnceLock<Mutex<Cache<ClaudeUsage>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::new()))
}

fn codex_cache() -> &'static Mutex<Cache<CodexUsage>> {
    static CACHE: OnceLock<Mutex<Cache<CodexUsage>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::new()))
}

fn antigravity_cache() -> &'static Mutex<Cache<AntigravityUsage>> {
    static CACHE: OnceLock<Mutex<Cache<AntigravityUsage>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::new()))
}

const DISK_CACHE_MAX_AGE_SECS: u64 = 12 * 3600;

#[derive(Debug, Default, Serialize, Deserialize)]
struct DiskCache {
    claude: Option<(u64, ClaudeUsage)>,
    codex: Option<(u64, CodexUsage)>,
    antigravity: Option<(u64, AntigravityUsage)>,
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn disk_cache_path() -> Option<PathBuf> {
    Some(
        dirs::cache_dir()?
            .join("egant")
            .join("usage-limits-cache.json"),
    )
}

fn load_disk_cache() -> DiskCache {
    let Some(path) = disk_cache_path() else {
        return DiskCache::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_disk_cache(update: impl FnOnce(&mut DiskCache, u64)) {
    let Some(path) = disk_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut cache = load_disk_cache();
    update(&mut cache, now_epoch_secs());
    if let Ok(json) = serde_json::to_string(&cache) {
        let _ = std::fs::write(path, json);
    }
}

fn disk_fallback<T: Clone>(slot: Option<(u64, T)>) -> Option<T> {
    let (saved_at, value) = slot?;
    if now_epoch_secs().saturating_sub(saved_at) <= DISK_CACHE_MAX_AGE_SECS {
        Some(value)
    } else {
        None
    }
}

/// Serves the cache while it's fresh or while we're locked out, and only
/// then reaches the endpoint — one request per TTL across the whole app.
///
/// The inner expression returns `Ok(None)` for "nothing to fetch" (signed
/// out), which is answered without touching the cache: it's decided by a
/// local file read, costs no network, and an empty reading sitting in `last`
/// would replace "signed out" with "signed in, no limits" once a lockout
/// started serving stale rows.
macro_rules! cached_usage {
    ($cache:expr, $fetch_expr:expr, $disk_get:expr, $disk_put:expr) => {{
        let cache = $cache;
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        // The endpoint's lockout window: one attempt every retry-after.
        if guard.retry_until.is_some_and(|until| now < until) {
            return Ok(guard.latest().cloned().or_else($disk_get));
        }
        if let Some(usage) = guard.fresh(now).cloned() {
            return Ok(Some(usage));
        }
        drop(guard);

        let outcome = $fetch_expr;
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        match outcome {
            Ok(None) => Ok(None),
            Ok(Some(usage)) => {
                guard.record(usage.clone(), now);
                $disk_put(&usage);
                Ok(Some(usage))
            }
            Err(error) => {
                guard.retry_until = Some(now + error.1.unwrap_or(BACKOFF));
                // The last real reading stands, even past its TTL — a stale
                // truth beats a fresh fabrication, and the UI shows it
                // without pretending the endpoint just answered.
                if guard.last.is_some() {
                    log::warn!(
                        "usage locked out: {}; serving the last reading for a while",
                        error.0
                    );
                    return Ok(guard.latest().cloned());
                }
                if let Some(disk) = ($disk_get)() {
                    log::warn!(
                        "usage fetch failed ({}); serving last saved reading from disk",
                        error.0
                    );
                    guard.record(disk.clone(), now);
                    return Ok(Some(disk));
                }
                log::warn!("usage fetch failed: {}", error.0);
                Err(error.0)
            }
        }
    }};
}

/// Fetches the current Claude usage. `Ok(None)` means Claude isn't logged in
/// on this device — nothing to show, not an error the composer should surface.
/// A cached reading is served instead of a fresh one when the endpoint is
/// rate-limiting, so the UI keeps its real numbers rather than falling back
/// to nothing.
pub fn fetch() -> Result<Option<ClaudeUsage>, String> {
    cached_usage!(
        claude_cache(),
        fetch_uncached(),
        || disk_fallback(load_disk_cache().claude),
        |u: &ClaudeUsage| {
            let cloned = u.clone();
            save_disk_cache(|c, ts| c.claude = Some((ts, cloned)));
        }
    )
}

fn fetch_uncached() -> Result<Option<ClaudeUsage>, (String, Option<Duration>)> {
    let tokens = access_tokens();
    if tokens.is_empty() {
        log::debug!("usage fetch: not logged in");
        return Ok(None);
    }
    // Tokens themselves are never logged.

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| (error.to_string(), None))?;

    let mut last_err = None;
    for (idx, candidate) in tokens.iter().enumerate() {
        let response = client
            .get("https://api.anthropic.com/api/oauth/usage")
            .bearer_auth(&candidate.token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header(reqwest::header::USER_AGENT, "claude-code/2.1.0")
            .header(reqwest::header::ACCEPT, "application/json")
            .header("content-type", "application/json")
            .send()
            .map_err(|error| (error.to_string(), None))?;

        let status = response.status();
        if status.is_success() {
            let body: Value = response.json().map_err(|error| (error.to_string(), None))?;
            return Ok(Some(ClaudeUsage {
                five_hour: window(&body, "five_hour"),
                seven_day: window(&body, "seven_day"),
                seven_day_sonnet: window(&body, "seven_day_sonnet"),
            }));
        }

        if status.as_u16() == 401 && idx + 1 < tokens.len() {
            log::debug!("claude usage: token candidate rejected (401), trying fallback source");
            last_err = Some((format!("usage endpoint returned {status}"), None));
            continue;
        }

        if status.as_u16() == 429 {
            if let Some(seconds) = retry_after(&response) {
                return Err((format!("usage endpoint returned {status}"), Some(seconds)));
            }
        }
        return Err((format!("usage endpoint returned {status}"), None));
    }

    Err(last_err.unwrap_or_else(|| ("usage endpoint returned 401".to_string(), None)))
}

/// The `Retry-After` header in seconds, clamped to a sane maximum — the
/// macro's lockout lasts this long at most.
fn retry_after(response: &reqwest::blocking::Response) -> Option<Duration> {
    let seconds: u64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.min(MAX_RETRY.as_secs())))
}

fn window(body: &Value, key: &str) -> Option<UsageWindow> {
    let node = body.get(key)?;
    let used_percent = node.get("utilization").and_then(Value::as_f64)?;
    let resets_at = node
        .get("resets_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(UsageWindow {
        used_percent,
        resets_at,
    })
}

/// Fetches Codex's rate-limit windows from the ChatGPT backend, the way the
/// CLI itself does with the ChatGPT access token in `~/.codex/auth.json`.
/// `Ok(None)` means Codex isn't signed in with a ChatGPT account (or runs on
/// an API key, which has no plan rate limit) — nothing to show, not an error.
/// Cached exactly like the Claude call: one request per TTL app-wide, the
/// last real reading holding steady through any lockout.
pub fn fetch_codex() -> Result<Option<CodexUsage>, String> {
    cached_usage!(
        codex_cache(),
        codex_usage_uncached(),
        || disk_fallback(load_disk_cache().codex),
        |u: &CodexUsage| {
            let cloned = u.clone();
            save_disk_cache(|c, ts| c.codex = Some((ts, cloned)));
        }
    )
}

fn codex_usage_uncached() -> Result<Option<CodexUsage>, (String, Option<Duration>)> {
    let Some(path) = crate::agents::codex_auth_file() else {
        log::debug!("codex usage fetch: not signed in");
        return Ok(None);
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Ok(None);
    };
    // API-key sign-ins have no ChatGPT plan rate limit to read.
    let Some(tokens) = value.get("tokens") else {
        return Ok(None);
    };
    let Some(access_token) = tokens.get("access_token").and_then(Value::as_str) else {
        return Ok(None);
    };
    let account_id = tokens.get("account_id").and_then(Value::as_str);

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| (error.to_string(), None))?;

    let mut request = client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .bearer_auth(access_token)
        .header(reqwest::header::USER_AGENT, "codex-cli")
        .header("accept", "application/json");
    if let Some(account_id) = account_id {
        request = request.header("chatgpt-account-id", account_id);
    }

    match request.send() {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                let body: Value = response.json().map_err(|error| (error.to_string(), None))?;
                return Ok(codex_usage_from(&body));
            }
            if status.as_u16() == 401 {
                // When the cached access token hasn't been refreshed by `codex`
                // yet, fall back to the latest `rate_limits` logged in Codex's
                // local session files so we still show real plan/window data.
                if let Some(fallback) = codex_usage_from_sessions() {
                    return Ok(Some(fallback));
                }
            }
            if status.as_u16() == 429 {
                if let Some(seconds) = retry_after(&response) {
                    return Err((
                        format!("codex usage endpoint returned {status}"),
                        Some(seconds),
                    ));
                }
            }
            Err((format!("codex usage endpoint returned {status}"), None))
        }
        Err(error) => {
            if let Some(fallback) = codex_usage_from_sessions() {
                return Ok(Some(fallback));
            }
            Err((error.to_string(), None))
        }
    }
}

/// Parses the windows out of a `wham/usage` reply. Split out for tests.
fn codex_usage_from(body: &Value) -> Option<CodexUsage> {
    let rate_limit = body.get("rate_limit")?;
    Some(CodexUsage {
        primary: codex_window(rate_limit, "primary_window"),
        secondary: codex_window(rate_limit, "secondary_window"),
        limit_reached: rate_limit
            .get("limit_reached")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        plan: body
            .get("plan_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn codex_window(rate_limit: &Value, key: &str) -> Option<CodexWindow> {
    let node = rate_limit.get(key)?;
    let node = node.as_object()?; // `null` means "window doesn't apply this plan"
    let used_percent = node.get("used_percent").and_then(Value::as_f64)?;
    Some(CodexWindow {
        used_percent,
        resets_at_epoch: node.get("reset_at").and_then(Value::as_i64),
        window_seconds: node.get("limit_window_seconds").and_then(Value::as_u64),
    })
}

/// Reads the most recent `rate_limits` entry from `~/.codex/sessions` (or
/// `archived_sessions`) as a fallback when the ChatGPT OAuth token in
/// `auth.json` has expired. Any window whose `resets_at` has already passed
/// is reported as `0.0` used since the window has rolled over.
fn codex_usage_from_sessions() -> Option<CodexUsage> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))?;
    let mut files = Vec::new();
    collect_codex_jsonl(&codex_home.join("sessions"), &mut files);
    collect_codex_jsonl(&codex_home.join("archived_sessions"), &mut files);
    if files.is_empty() {
        return None;
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));
    let now = now_epoch_secs() as i64;
    for (path, _) in files.into_iter().take(5) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines().rev() {
            if !line.contains("\"rate_limits\"") {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(rl) = value.get("payload").and_then(|p| p.get("rate_limits")) else {
                continue;
            };
            if let Some(usage) = codex_session_rate_limits(rl, now) {
                return Some(usage);
            }
        }
    }
    None
}

fn collect_codex_jsonl(dir: &Path, out: &mut Vec<(PathBuf, std::time::SystemTime)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_codex_jsonl(&path, out),
            Ok(kind) if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") => {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        out.push((path, mtime));
                    }
                }
            }
            _ => {}
        }
    }
}

fn codex_session_rate_limits(rl: &Value, now_epoch: i64) -> Option<CodexUsage> {
    let parse_win = |key: &str| -> Option<CodexWindow> {
        let node = rl.get(key)?.as_object()?;
        let raw_percent = node.get("used_percent").and_then(Value::as_f64)?;
        let resets_at = node.get("resets_at").and_then(Value::as_i64);
        let window_minutes = node.get("window_minutes").and_then(Value::as_u64);
        let expired = resets_at.is_some_and(|r| r <= now_epoch);
        Some(CodexWindow {
            used_percent: if expired { 0.0 } else { raw_percent },
            resets_at_epoch: if expired { None } else { resets_at },
            window_seconds: window_minutes.map(|m| m.saturating_mul(60)),
        })
    };
    let primary = parse_win("primary");
    let secondary = parse_win("secondary");
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    let limit_reached = rl
        .get("rate_limit_reached_type")
        .is_some_and(|v| !v.is_null())
        && !primary.as_ref().is_some_and(|w| w.used_percent == 0.0);
    Some(CodexUsage {
        primary,
        secondary,
        limit_reached,
        plan: rl
            .get("plan_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Fetches Antigravity's account quota by invoking `agy usage --json`.
/// `Ok(None)` means `agy` isn't installed or isn't signed in.
pub fn fetch_antigravity() -> Result<Option<AntigravityUsage>, String> {
    fetch_antigravity_force(false)
}

/// Like [`fetch_antigravity`], but when `force` is `true`, bypasses the
/// short-lived in-memory TTL so an explicit refresh or post-turn update gets
/// fresh quota numbers right away.
pub fn fetch_antigravity_force(force: bool) -> Result<Option<AntigravityUsage>, String> {
    if force {
        let mut guard = antigravity_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retry_until = None;
        guard.last = None;
    }
    cached_usage!(
        antigravity_cache(),
        antigravity_usage_uncached(),
        || disk_fallback(load_disk_cache().antigravity),
        |u: &AntigravityUsage| {
            let cloned = u.clone();
            save_disk_cache(|c, ts| c.antigravity = Some((ts, cloned)));
        }
    )
}

fn antigravity_usage_uncached() -> Result<Option<AntigravityUsage>, (String, Option<Duration>)> {
    use std::io::Read;

    let Some(program) =
        crate::agents::resolve_executable(crate::agents::AgentId::Antigravity.descriptor())
    else {
        log::debug!("antigravity usage fetch: agy not installed");
        return Ok(None);
    };

    let (prog, prefix) = crate::agents::prepare_program_args(&program);
    let mut cmd = std::process::Command::new(prog);
    cmd.args(prefix)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PATH", crate::agents::execution_path());
    for (k, v) in crate::agents::login_shell_env() {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let mut child = cmd.spawn().map_err(|error| (error.to_string(), None))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ("agy usage started without stdout".to_string(), None))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ("agy usage started without stderr".to_string(), None))?;
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(("agy usage timed out".to_string(), None));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(error) => return Err((error.to_string(), None)),
        }
    };

    let stdout_bytes = out_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr_bytes = err_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let msg = stderr_text.trim();
        let lower = msg.to_ascii_lowercase();
        if lower.contains("not signed in")
            || lower.contains("login")
            || lower.contains("unauthenticated")
            || lower.contains("authentication required")
        {
            return Ok(None);
        }
        return Err((
            if msg.is_empty() {
                format!("agy usage exited with {status}")
            } else {
                format!("agy usage failed: {msg}")
            },
            None,
        ));
    }

    let body: Value = serde_json::from_slice(&stdout_bytes)
        .map_err(|error| (format!("agy usage returned invalid json: {error}"), None))?;
    Ok(antigravity_usage_from(&body))
}

/// Parses `agy usage --json` into `AntigravityUsage`. Split out for tests.
fn antigravity_usage_from(body: &Value) -> Option<AntigravityUsage> {
    let groups = body
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)?;

    let mut buckets = Vec::new();
    let mut five_hour: Option<UsageWindow> = None;
    let mut weekly: Option<UsageWindow> = None;

    for group in groups {
        let group_name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity")
            .to_string();
        let Some(raw_buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let mut group_buckets = Vec::new();
        for b in raw_buckets {
            let Some(remaining) = b.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let used_percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
            let id = b
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = b
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Quota")
                .to_string();
            let window = b
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let resets_at = b
                .get("reset_time")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            // Keep the bucket's own concise description (e.g. refresh info)
            // rather than repeating the group's full model list on every row.
            let description = b
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            let lower_win = window.to_ascii_lowercase();
            let lower_id = id.to_ascii_lowercase();
            let lower_name = name.to_ascii_lowercase();
            let is_five_hour = lower_win.contains("5h")
                || lower_win.contains("five")
                || lower_win == "session"
                || lower_id.contains("5h")
                || lower_id.contains("five")
                || lower_name.contains("5-hour")
                || lower_name.contains("5 hour")
                || lower_name.contains("five hour");
            let is_weekly = lower_win == "weekly"
                || lower_win == "seven_day"
                || lower_win == "7d"
                || lower_id.contains("weekly")
                || lower_name.contains("weekly");

            let win = UsageWindow {
                used_percent,
                resets_at: resets_at.clone(),
            };
            if is_five_hour
                && five_hour
                    .as_ref()
                    .is_none_or(|prev| win.used_percent > prev.used_percent)
            {
                five_hour = Some(win.clone());
            }
            if is_weekly
                && weekly
                    .as_ref()
                    .is_none_or(|prev| win.used_percent > prev.used_percent)
            {
                weekly = Some(win);
            }

            group_buckets.push((
                if is_five_hour {
                    0u8
                } else if is_weekly {
                    1u8
                } else {
                    2u8
                },
                AntigravityBucket {
                    id,
                    group: group_name.clone(),
                    name,
                    description,
                    window,
                    used_percent,
                    resets_at,
                },
            ));
        }
        // Order 5-hour before weekly within each group, matching Claude/Codex.
        group_buckets.sort_by_key(|(rank, _)| *rank);
        buckets.extend(group_buckets.into_iter().map(|(_, bucket)| bucket));
    }

    if buckets.is_empty() {
        return None;
    }

    Some(AntigravityUsage {
        five_hour,
        weekly,
        buckets,
    })
}

// ---------------------------------------------------------------------------
// Token lookup — mirrors `agents::claude_login`'s two locations, but reads
// instead of just probing.
// ---------------------------------------------------------------------------

struct TokenCandidate {
    token: String,
    expires_at: Option<u64>,
}

fn access_tokens() -> Vec<TokenCandidate> {
    let mut candidates = Vec::new();
    if let Some(c) = access_token_from_file() {
        candidates.push(c);
    }
    if let Some(c) = access_token_from_keychain() {
        if !candidates.iter().any(|existing| existing.token == c.token) {
            candidates.push(c);
        }
    }
    // Prefer whichever credential has the latest expiration timestamp.
    candidates.sort_by(|a, b| b.expires_at.cmp(&a.expires_at));
    candidates
}

fn claude_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::home_dir().map(|home| home.join(".claude"))
}

fn access_token_from_file() -> Option<TokenCandidate> {
    let path = claude_config_dir()?.join(".credentials.json");
    let text = std::fs::read_to_string(path).ok()?;
    token_candidate_from_json(&text)
}

#[cfg(target_os = "macos")]
fn access_token_from_keychain() -> Option<TokenCandidate> {
    let output = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    token_candidate_from_json(String::from_utf8(output.stdout).ok()?.trim())
}

#[cfg(not(target_os = "macos"))]
fn access_token_from_keychain() -> Option<TokenCandidate> {
    None
}

fn token_candidate_from_json(text: &str) -> Option<TokenCandidate> {
    let value: Value = serde_json::from_str(text).ok()?;
    let oauth = value.get("claudeAiOauth")?;
    let token = oauth.get("accessToken")?.as_str()?.to_owned();
    let expires_at = oauth.get("expiresAt").and_then(Value::as_u64);
    Some(TokenCandidate { token, expires_at })
}

#[cfg(test)]
fn token_from_json(text: &str) -> Option<String> {
    token_candidate_from_json(text).map(|c| c.token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_usage_window() {
        let body: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":42.5,"resets_at":"2026-09-16T22:00:00Z"},
                "seven_day":{"utilization":18.0,"resets_at":"2026-09-20T00:00:00Z"}}"#,
        )
        .unwrap();
        let five_hour = window(&body, "five_hour").unwrap();
        assert_eq!(five_hour.used_percent, 42.5);
        assert_eq!(five_hour.resets_at.unwrap(), "2026-09-16T22:00:00Z");
        assert!(window(&body, "seven_day_sonnet").is_none());
    }

    #[test]
    fn extracts_the_token_from_the_credentials_shape() {
        let text = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat-abc","expiresAt":1}}"#;
        assert_eq!(token_from_json(text).unwrap(), "sk-ant-oat-abc");
        assert!(token_from_json("{}").is_none());
        assert!(token_from_json("not json").is_none());
    }

    #[test]
    fn parses_a_codex_usage_reply() {
        let body: Value = serde_json::from_str(
            r#"{"plan_type":"free",
                "rate_limit":{"allowed":true,"limit_reached":false,
                    "primary_window":{"used_percent":7.0,"limit_window_seconds":18000,"reset_at":1793300000},
                    "secondary_window":null}}"#,
        )
        .unwrap();
        let usage = codex_usage_from(&body).unwrap();
        let primary = usage.primary.unwrap();
        assert_eq!(primary.used_percent, 7.0);
        assert_eq!(primary.window_seconds, Some(18_000));
        assert_eq!(primary.resets_at_epoch, Some(1_793_300_000));
        assert!(usage.secondary.is_none());
        assert!(!usage.limit_reached);
        assert_eq!(usage.plan.as_deref(), Some("free"));
    }

    #[test]
    fn codex_windows_can_omit_or_nullify() {
        let body: Value = serde_json::from_str(r#"{"rate_limit":{}}"#).unwrap();
        let usage = codex_usage_from(&body).unwrap();
        assert!(usage.primary.is_none());
        assert!(usage.secondary.is_none());
    }

    #[test]
    fn parses_antigravity_usage_reply() {
        let body: Value = serde_json::from_str(
            r#"{
              "status": "SUCCESS",
              "command": {
                "name": "usage",
                "data": {
                  "groups": [
                    {
                      "name": "Gemini Models",
                      "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon",
                      "buckets": [
                        {
                          "id": "gemini-weekly",
                          "name": "Weekly Limit Remaining",
                          "window": "weekly",
                          "remaining_fraction": 0.9,
                          "reset_time": "2026-12-14T09:24:10Z"
                        },
                        {
                          "id": "gemini-5h",
                          "name": "Five Hour Limit Remaining",
                          "window": "5h",
                          "remaining_fraction": 0.75,
                          "reset_time": "2026-12-09T19:37:17Z"
                        }
                      ]
                    },
                    {
                      "name": "Claude and GPT models",
                      "description": "Models within this group: Claude Opus 5.5",
                      "buckets": [
                        {
                          "id": "3p-weekly",
                          "name": "Weekly Limit Remaining",
                          "window": "weekly",
                          "remaining_fraction": 1
                        },
                        {
                          "id": "3p-5h",
                          "name": "Five Hour Limit Remaining",
                          "window": "5h",
                          "remaining_fraction": 1
                        }
                      ]
                    }
                  ]
                }
              }
            }"#,
        )
        .unwrap();
        let usage = antigravity_usage_from(&body).unwrap();
        let five_hour = usage.five_hour.unwrap();
        assert!((five_hour.used_percent - 25.0).abs() < 1e-6);
        assert_eq!(five_hour.resets_at.as_deref(), Some("2026-12-09T19:37:17Z"));
        let weekly = usage.weekly.unwrap();
        assert!((weekly.used_percent - 10.0).abs() < 1e-6);
        assert_eq!(weekly.resets_at.as_deref(), Some("2026-12-14T09:24:10Z"));
        assert_eq!(usage.buckets.len(), 4);
        // 5-hour comes before weekly within each group.
        assert_eq!(usage.buckets[0].id, "gemini-5h");
        assert_eq!(usage.buckets[1].id, "gemini-weekly");
        assert_eq!(usage.buckets[2].id, "3p-5h");
        assert_eq!(usage.buckets[3].id, "3p-weekly");
    }

    #[test]
    fn codex_session_rate_limits_zeroes_expired_window() {
        let rl: Value = serde_json::from_str(
            r#"{"primary":{"used_percent":42.0,"window_minutes":300,"resets_at":1000},
                "secondary":{"used_percent":12.0,"window_minutes":10080,"resets_at":9999999999},
                "plan_type":"plus"}"#,
        )
        .unwrap();
        let usage = codex_session_rate_limits(&rl, 5000).unwrap();
        let primary = usage.primary.unwrap();
        assert_eq!(primary.used_percent, 0.0);
        assert!(primary.resets_at_epoch.is_none());
        let secondary = usage.secondary.unwrap();
        assert_eq!(secondary.used_percent, 12.0);
        assert_eq!(secondary.window_seconds, Some(604_800));
        assert_eq!(usage.plan.as_deref(), Some("plus"));
    }
}
