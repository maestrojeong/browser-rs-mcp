//! High-level, agent-friendly browser control on top of `ab-cdp`.
//!
//! `Browser` owns the Chrome process and the CDP connection. `Page` is a single
//! attached tab (flatten-mode session). Everything is designed so an LLM agent
//! can run the loop: `snapshot -> act -> verify`.

pub mod mask;
mod motion;
pub mod pointer;
mod profile_lock;
pub mod snapshot;
pub mod stealth;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ab_cdp::{CdpClient, CdpEvent};
use rand::thread_rng;
use rand_distr::{Binomial, Distribution, LogNormal, Normal};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use profile_lock::ProfileLock;

/// `CREATE_NO_WINDOW` — spawn a child without giving it a console of its own.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub use pointer::{
    DragRange, DragUntil, DragUntilOutcome, DragUntilRequest, PointerAction, PointerLocation,
    PointerOutcome, PointerRequest, UntilMode,
};
pub use snapshot::{DocumentIdentity, ElementRef, Snapshot};

/// One logged network request/response.
#[derive(Debug, Clone)]
pub struct NetEntry {
    pub url: String,
    pub method: String,
    pub resource_type: String,
    pub status: Option<i64>,
    pub failed: bool,
    pub status_text: Option<String>,
    pub mime_type: Option<String>,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub started_at: SystemTime,
    pub finished_at: Option<SystemTime>,
}

fn headers_from(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Default)]
struct NetState {
    entries: Vec<NetEntry>,
    index: HashMap<String, usize>,
}

/// Upper bound on how many `NetEntry`/console lines a single page's log will
/// retain. Without this, a long-lived page (a multi-hour crawl session, a
/// tab that never gets closed) accumulates CDP events forever — `recent()`
/// only limits what a *caller* sees, not what's held in memory, so the
/// backing `Vec` grew without bound and eventually pushed the whole process
/// into swap. Capped at insertion time instead: oldest entries are dropped
/// once the cap is hit, same as `recent()` already does for callers.
const LOG_CAP: usize = 2000;

/// Push `item` onto `vec`, evicting the oldest entries first if `vec` is
/// already at `LOG_CAP`. Shared by `ConsoleLog`'s two event handlers.
fn push_capped<T>(vec: &mut Vec<T>, item: T) {
    if vec.len() >= LOG_CAP {
        let drop_count = vec.len() - LOG_CAP + 1;
        vec.drain(0..drop_count);
    }
    vec.push(item);
}

/// Record a new network request, evicting the oldest entries first if the
/// log is already at `LOG_CAP`. Eviction also clears `index`: entries seen
/// before the trim would otherwise resolve to indices that no longer match
/// what they were inserted for. A request whose `requestWillBeSent` arrived
/// just before an eviction simply won't get its later status/failed update
/// (the `index.get` in the caller returns `None`) — a few borderline
/// entries losing their status is a fine trade for not holding every
/// request for the life of the page.
fn push_net_entry(st: &mut NetState, id: &str, entry: NetEntry) {
    if st.entries.len() >= LOG_CAP {
        let drop_count = st.entries.len() - LOG_CAP + 1;
        st.entries.drain(0..drop_count);
        st.index.clear();
    }
    let idx = st.entries.len();
    st.entries.push(entry);
    st.index.insert(id.to_string(), idx);
}

/// A live, growing log of a page's network activity (from CDP Network events).
#[derive(Clone, Default)]
pub struct NetworkLog {
    state: Arc<Mutex<NetState>>,
}

/// A live log of a page's console messages (needs Runtime.enable — a stealth
/// tell, so only started on demand).
#[derive(Clone, Default)]
pub struct ConsoleLog {
    lines: Arc<Mutex<Vec<String>>>,
}

impl ConsoleLog {
    pub fn recent(&self, limit: usize) -> Vec<String> {
        let v = self.lines.lock().unwrap();
        let start = v.len().saturating_sub(limit);
        v[start..].to_vec()
    }
}

impl NetworkLog {
    /// The most recent `limit` entries, optionally filtered by URL substring.
    pub fn recent(&self, limit: usize, filter: Option<&str>) -> Vec<NetEntry> {
        let st = self.state.lock().unwrap();
        let mut v: Vec<NetEntry> = st
            .entries
            .iter()
            .filter(|e| filter.is_none_or(|f| e.url.contains(f)))
            .cloned()
            .collect();
        if v.len() > limit {
            v = v.split_off(v.len() - limit);
        }
        v
    }

    /// Render the log as a HAR 1.2 document (the standard HTTP Archive
    /// interchange format most network-inspection tools import). Size and
    /// timing fields CDP didn't give us use HAR's documented `-1` ("not
    /// available") rather than a guess.
    pub fn to_har(&self, filter: Option<&str>) -> Value {
        let entries = self.recent(usize::MAX, filter);
        let har_entries: Vec<Value> = entries
            .iter()
            .map(|e| {
                let time_ms = e
                    .finished_at
                    .and_then(|f| f.duration_since(e.started_at).ok())
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .unwrap_or(-1.0);
                json!({
                    "startedDateTime": iso8601(e.started_at),
                    "time": time_ms,
                    "request": {
                        "method": e.method,
                        "url": e.url,
                        "httpVersion": "HTTP/1.1",
                        "cookies": [],
                        "headers": e.request_headers.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>(),
                        "queryString": [],
                        "headersSize": -1,
                        "bodySize": -1,
                    },
                    "response": {
                        "status": e.status.unwrap_or(0),
                        "statusText": e.status_text.clone().unwrap_or_default(),
                        "httpVersion": "HTTP/1.1",
                        "cookies": [],
                        "headers": e.response_headers.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>(),
                        "content": {
                            "size": -1,
                            "mimeType": e.mime_type.clone().unwrap_or_default(),
                        },
                        "redirectURL": "",
                        "headersSize": -1,
                        "bodySize": -1,
                    },
                    "cache": {},
                    "timings": { "send": 0, "wait": time_ms.max(0.0), "receive": 0 },
                    "_resourceType": e.resource_type,
                    "_failed": e.failed,
                })
            })
            .collect();
        json!({
            "log": {
                "version": "1.2",
                "creator": { "name": "browser-rs", "version": env!("CARGO_PKG_VERSION") },
                "entries": har_entries,
            }
        })
    }
}

/// Format a `SystemTime` as the UTC ISO 8601 timestamp HAR's
/// `startedDateTime` requires, without pulling in a date/time crate.
/// Civil-date math is Howard Hinnant's well-known `civil_from_days`
/// algorithm (proleptic Gregorian, valid for the full range we need).
fn iso8601(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_millis = dur.as_millis();
    let secs = (total_millis / 1000) as i64;
    let millis = (total_millis % 1000) as u32;
    let days = secs.div_euclid(86400);
    let time_of_day = secs.rem_euclid(86400);
    let (hour, minute, second) = (
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60,
    );

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

async fn next_event(
    rx: &mut tokio::sync::broadcast::Receiver<CdpEvent>,
    cancel: &CancellationToken,
) -> Option<CdpEvent> {
    loop {
        let received = tokio::select! {
            _ = cancel.cancelled() => return None,
            received = rx.recv() => received,
        };
        match received {
            Ok(event) => return Some(event),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "CDP event listener lagged; continuing with newest event"
                );
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("chrome executable not found; set AB_CHROME to its path")]
    ChromeNotFound,
    #[error("failed to launch chrome: {0}")]
    Launch(String),
    #[error("failed to discover devtools endpoint: {0}")]
    Discovery(String),
    #[error("browser profile is already in use: {0}")]
    ProfileBusy(String),
    #[error("cdp: {0}")]
    Cdp(#[from] ab_cdp::CdpError),
    #[error("unexpected protocol response: {0}")]
    Protocol(String),
    #[error("typing cancelled")]
    TypingCancelled,
}

pub type Result<T> = std::result::Result<T, BrowserError>;

/// Verified state after bringing a page target to the foreground.
#[derive(Debug, Clone, Serialize)]
pub struct PageActivation {
    pub activated: bool,
    pub visibility: String,
    pub window_focused: bool,
    pub attempts: u8,
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Headless is a strong fingerprint tell. Off by default — a real headful
    /// window on real hardware is what makes the fingerprint match a human's.
    pub headless: bool,
    /// Enable the headless-only user-agent normalization.
    pub inject_stealth: bool,
    pub chrome_path: Option<PathBuf>,
    /// Persistent profile directory. A stable, aged profile (cookies, history)
    /// looks human; a fresh temp profile every run is itself suspicious. When
    /// None, a persistent per-user default is used (not a temp dir).
    pub user_data_dir: Option<PathBuf>,
    pub port: u16,
    pub extra_args: Vec<String>,
    pub window_size: (u32, u32),
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            headless: false,
            inject_stealth: true,
            chrome_path: None,
            user_data_dir: None,
            port: 0, // 0 => let Chrome pick, we read it back from DevToolsActivePort
            extra_args: Vec::new(),
            window_size: (1280, 800),
        }
    }
}

/// The browser process + CDP client.
pub struct Browser {
    client: CdpClient,
    child: tokio::sync::Mutex<Option<Child>>,
    child_pid: Option<u32>,
    profile_dir: Option<PathBuf>,
    /// UA override applied to new pages (only set in headless+stealth mode).
    user_agent: String,
    /// Whether to normalize the user agent for headless pages.
    inject_stealth: bool,
    input_profile: InputProfile,
    /// Held for the complete lifetime of a Chrome process launched by us.
    /// Closing the descriptor releases the OS-enforced profile ownership.
    profile_lock: tokio::sync::Mutex<Option<ProfileLock>>,
    /// Target ids with their own `Page::enable_dialog_handler` listener,
    /// refcounted per live `PageLifecycle` (several `Page`s may attach to
    /// one target). `enable_dialog_guard` skips these: the page's own
    /// listener will answer per its real policy without racing the guard's
    /// blind accept.
    dialog_handled_targets: DialogRegistry,
}

/// Target id -> number of live page lifecycles with their own dialog listener.
type DialogRegistry = Arc<Mutex<HashMap<String, u32>>>;

/// Count `target_id` as having its own dialog listener, once per lifecycle.
///
/// Skipped (returns `false`) if the lifecycle was already torn down: its
/// listener has exited, so an entry would make the guard ignore dialogs
/// on that target with nobody left to answer them. The cancellation check
/// happens under the registry lock, which `PageLifecycle::drop` also takes
/// after cancelling, so a claim can never outlive its release.
fn dialog_registry_claim(
    registry: &Mutex<HashMap<String, u32>>,
    target_id: &str,
    cancel: &CancellationToken,
    counted: &AtomicBool,
) -> bool {
    let mut map = registry.lock().unwrap();
    if cancel.is_cancelled() {
        return false;
    }
    if !counted.swap(true, Ordering::AcqRel) {
        *map.entry(target_id.to_string()).or_insert(0) += 1;
    }
    true
}

/// Undo this lifecycle's `dialog_registry_claim`, if it made one.
fn dialog_registry_release(
    registry: &Mutex<HashMap<String, u32>>,
    target_id: &str,
    counted: &AtomicBool,
) {
    let mut map = registry.lock().unwrap();
    if !counted.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(count) = map.get_mut(target_id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            map.remove(target_id);
        }
    }
}

/// Page targets in a `Target.getTargets` response that the dialog guard has
/// no session for yet.
fn unguarded_page_targets(targets: &Value, guarded: &HashMap<String, String>) -> Vec<String> {
    let known: HashSet<&str> = guarded.values().map(String::as_str).collect();
    targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|info| info.get("type").and_then(Value::as_str) == Some("page"))
        .filter_map(|info| info.get("targetId").and_then(Value::as_str))
        .filter(|id| !id.is_empty() && !known.contains(id))
        .map(str::to_string)
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct InputProfile {
    cadence_hz: f64,
    paste_midpoint_chars: f64,
    paste_slope: f64,
}

impl InputProfile {
    fn sample() -> Self {
        Self {
            cadence_hz: sample_lognormal(90.0, 0.22).clamp(55.0, 144.0),
            paste_midpoint_chars: sample_lognormal(30.0, 0.28).clamp(15.0, 70.0),
            paste_slope: sample_lognormal(0.18, 0.16).clamp(0.10, 0.32),
        }
    }
}

impl Browser {
    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    /// Whether the CDP transport to Chrome is still usable.
    ///
    /// A launched `Browser` whose Chrome has died keeps looking like a valid
    /// handle — there is no reconnect path, so every later call fails. Callers
    /// that supervise this process should treat `false` as "replace me".
    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub fn is_suspect(&self) -> bool {
        self.client.is_suspect()
    }

    pub fn last_transport_error(&self) -> Option<ab_cdp::CdpTransportError> {
        self.client.last_transport_error()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child_pid
    }

    pub fn profile_dir(&self) -> Option<&std::path::Path> {
        self.profile_dir.as_deref()
    }

    /// Launch Chrome and connect over CDP.
    ///
    /// Default mode is headful with a persistent profile. Browser-visible
    /// values remain native; the `AutomationControlled` blink feature is
    /// disabled so `navigator.webdriver` is naturally false.
    pub async fn launch(opts: LaunchOptions) -> Result<Self> {
        let inject_stealth = opts.inject_stealth && std::env::var("AB_NO_STEALTH").is_err();
        let chrome = opts
            .chrome_path
            .clone()
            .or_else(detect_chrome)
            .ok_or(BrowserError::ChromeNotFound)?;

        let data_dir = match &opts.user_data_dir {
            Some(d) => d.clone(),
            None => default_profile_dir()?,
        };

        let profile_lock = ProfileLock::acquire(&data_dir)?;

        profile_lock::prepare_chrome_profile(&data_dir)?;

        let mut args: Vec<String> = vec![
            format!("--remote-debugging-port={}", opts.port),
            format!("--user-data-dir={}", data_dir.display()),
            format!(
                "--window-size={},{}",
                opts.window_size.0, opts.window_size.1
            ),
            "--remote-allow-origins=*".to_string(),
        ];
        if opts.headless {
            args.push("--headless=new".to_string());
        }
        args.extend(stealth::launch_flags());
        args.extend(opts.extra_args.clone());
        // Extra flags from the environment (e.g. `--no-sandbox` when running as
        // root in CI/containers). Space-separated.
        if let Ok(flags) = std::env::var("AB_CHROME_FLAGS") {
            args.extend(flags.split_whitespace().map(String::from));
        }
        args.push("about:blank".to_string());

        debug!("launching chrome: {} {:?}", chrome.display(), args);
        let mut command = Command::new(&chrome);
        command
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // Chrome is a GUI process and this server reads nothing from it, so
            // it has no use for a console. A managed host launches this server
            // with CREATE_NO_WINDOW, which leaves it without one to pass down —
            // and Windows then hands the child a brand new console, blinking a
            // window on screen every time a browser starts.
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|e| BrowserError::Launch(e.to_string()))?;

        // kill_on_drop alone doesn't confirm exit; on error we must
        // force-kill and confirm before deciding profile_lock's fate.
        let setup: Result<(CdpClient, String)> = async {
            let port = read_active_port(&data_dir).await?;
            let ws_url = discover_ws_url(port).await?;
            info!("connecting to devtools: {ws_url}");
            let client = CdpClient::connect(&ws_url).await?;

            client
                .send("Target.setDiscoverTargets", json!({ "discover": true }))
                .await?;

            let user_agent = if inject_stealth && opts.headless {
                client
                    .send("Browser.getVersion", json!({}))
                    .await
                    .ok()
                    .and_then(|v| v.get("userAgent").and_then(Value::as_str).map(String::from))
                    .map(|ua| ua.replace("HeadlessChrome", "Chrome"))
                    .unwrap_or_default()
            } else {
                String::new()
            };

            Ok((client, user_agent))
        }
        .await;

        let (client, user_agent) = match setup {
            Ok(v) => v,
            Err(e) => {
                let exited = kill_and_confirm_exit(&mut child).await;
                if exited {
                    drop(profile_lock);
                } else {
                    warn!(
                        "Chrome exit could not be confirmed after failed launch; \
                         retaining profile lock until process exit"
                    );
                    std::mem::forget(profile_lock);
                }
                return Err(e);
            }
        };

        let child_pid = child.id();
        Ok(Self {
            client,
            child: tokio::sync::Mutex::new(Some(child)),
            child_pid,
            profile_dir: Some(data_dir),
            user_agent,
            inject_stealth,
            input_profile: InputProfile::sample(),
            profile_lock: tokio::sync::Mutex::new(Some(profile_lock)),
            dialog_handled_targets: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Attach to a Chrome the user is already running with
    /// `--remote-debugging-port=<port>`. This is the strongest identity mode:
    /// the fingerprint is exactly that of the user's own everyday browser,
    /// because it *is* their browser. No process is spawned or killed by us.
    pub async fn connect(port: u16) -> Result<Self> {
        let ws_url = discover_ws_url(port).await?;
        info!("attaching to existing chrome: {ws_url}");
        let client = CdpClient::connect(&ws_url).await?;
        client
            .send("Target.setDiscoverTargets", json!({ "discover": true }))
            .await?;
        Ok(Self {
            client,
            child: tokio::sync::Mutex::new(None),
            child_pid: None,
            profile_dir: None,
            user_agent: String::new(),
            inject_stealth: false,
            input_profile: InputProfile::sample(),
            profile_lock: tokio::sync::Mutex::new(None),
            dialog_handled_targets: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Keep JavaScript dialogs from wedging tabs the agent has not touched yet.
    ///
    /// A dialog blocks its tab — and, for a same-origin `window.open` popup,
    /// the opener too, since they share an event loop. Only a CDP session that
    /// had the Page domain enabled *before* the dialog opened can see or
    /// dismiss it: attaching afterwards gets "No dialog is showing" while every
    /// command on the tab times out.
    pub async fn enable_dialog_guard(&self) -> Result<()> {
        let mut rx = self.client.events();
        let client = self.client.clone();
        let dialog_handled_targets = self.dialog_handled_targets.clone();
        tokio::spawn(async move {
            // Guard session id -> target id.
            let mut guarded: HashMap<String, String> = HashMap::new();
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        // A missed attachedToTarget would leave that target
                        // unguarded (and possibly paused). Chromium won't
                        // re-announce a target it already auto-attached, so
                        // attach to every page we hold no session for.
                        warn!(skipped, "dialog guard lagged; re-attaching unguarded pages");
                        let Ok(Ok(targets)) = tokio::time::timeout(
                            DIALOG_GUARD_STEP_TIMEOUT,
                            client.send("Target.getTargets", json!({})),
                        )
                        .await
                        else {
                            continue;
                        };
                        for target_id in unguarded_page_targets(&targets, &guarded) {
                            let attached = tokio::time::timeout(
                                DIALOG_GUARD_STEP_TIMEOUT,
                                client.send(
                                    "Target.attachToTarget",
                                    json!({ "targetId": target_id, "flatten": true }),
                                ),
                            )
                            .await;
                            let Some(child) = attached
                                .ok()
                                .and_then(|r| r.ok())
                                .and_then(|r| r.get("sessionId")?.as_str().map(str::to_string))
                            else {
                                continue;
                            };
                            guarded.insert(child.clone(), target_id);
                            spawn_dialog_guard_setup(client.clone(), child, true);
                        }
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                match ev.method.as_str() {
                    "Target.attachedToTarget" if ev.session_id.is_none() => {
                        let Some(child) = ev.params.get("sessionId").and_then(Value::as_str) else {
                            continue;
                        };
                        let is_page = ev
                            .params
                            .pointer("/targetInfo/type")
                            .and_then(Value::as_str)
                            == Some("page");
                        let child = child.to_string();
                        if guarded.contains_key(&child) {
                            // Already set up by the lagged-recovery attach.
                            continue;
                        }
                        if is_page {
                            let target_id = ev
                                .params
                                .pointer("/targetInfo/targetId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            guarded.insert(child.clone(), target_id);
                        }
                        spawn_dialog_guard_setup(client.clone(), child, is_page);
                    }
                    "Target.detachedFromTarget" if ev.session_id.is_none() => {
                        if let Some(child) = ev.params.get("sessionId").and_then(Value::as_str) {
                            guarded.remove(child);
                        }
                    }
                    "Page.javascriptDialogOpening" => {
                        let Some(sid) = ev.session_id.clone() else {
                            continue;
                        };
                        let Some(target_id) = guarded.get(&sid) else {
                            continue;
                        };
                        if dialog_handled_targets
                            .lock()
                            .unwrap()
                            .contains_key(target_id)
                        {
                            // Its own listener will answer this.
                            continue;
                        }
                        let client = client.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(DIALOG_GUARD_DEFER).await;
                            let _ = tokio::time::timeout(
                                DIALOG_GUARD_STEP_TIMEOUT,
                                client.send_on(
                                    &sid,
                                    "Page.handleJavaScriptDialog",
                                    json!({ "accept": true }),
                                ),
                            )
                            .await;
                        });
                    }
                    _ => {}
                }
            }
        });
        self.client
            .send("Target.setAutoAttach", dialog_guard_auto_attach_params())
            .await?;
        Ok(())
    }

    /// Open a new tab and attach to it (flatten-mode session).
    pub async fn new_page(&self, url: &str) -> Result<Page> {
        let created = self
            .client
            .send("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("no targetId".into()))?
            .to_string();

        let page = self.attach_page(&target_id).await?;
        if self.inject_stealth && !self.user_agent.is_empty() {
            page.set_user_agent(&self.user_agent).await?;
        }
        if !url.is_empty() && url != "about:blank" {
            page.navigate(url).await?;
        }
        Ok(page)
    }

    /// Return page targets currently known to Chrome. Used by the MCP layer to
    /// discover tabs opened by target=_blank/window.open rather than by a tool.
    pub async fn page_targets(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let result = self.client.send("Target.getTargets", json!({})).await?;
        let targets = result
            .get("targetInfos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|info| info.get("type").and_then(Value::as_str) == Some("page"))
            .filter_map(|info| {
                let id = info.get("targetId")?.as_str()?.to_string();
                let url = info
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let opener_id = info
                    .get("openerId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some((id, url, opener_id))
            })
            .collect();
        Ok(targets)
    }

    /// Attach to an existing page target, such as a popup discovered after a click.
    pub async fn attach_page(&self, target_id: &str) -> Result<Page> {
        let attached = self
            .client
            .send(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("no sessionId".into()))?
            .to_string();

        Ok(Page {
            client: self.client.clone(),
            session_id,
            target_id: target_id.to_string(),
            frame_sessions: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(target_os = "macos")]
            browser_pid: self.child_pid,
            pointer: Arc::new(Mutex::new(None)),
            pointer_mutation: Arc::new(tokio::sync::Mutex::new(())),
            dialog: Arc::new(Mutex::new((true, None))),
            dialog_handler_started: Arc::new(AtomicBool::new(false)),
            routes: Arc::new(Mutex::new(RouteState::default())),
            downloads: Arc::new(Mutex::new(DownloadState::default())),
            input_profile: self.input_profile,
            lifecycle: Arc::new(PageLifecycle {
                cancel: CancellationToken::new(),
                target_id: target_id.to_string(),
                dialog_handled_targets: self.dialog_handled_targets.clone(),
                dialog_counted: Arc::new(AtomicBool::new(false)),
            }),
        })
    }

    /// Terminate the browser process (only if we launched it; connect() no-op).
    pub async fn close(&self) {
        let child = self.child.lock().await.take();
        if let Some(mut child) = child {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.client.send("Browser.close", json!({})),
            )
            .await;
            let mut exited = matches!(
                tokio::time::timeout(Duration::from_secs(3), child.wait()).await,
                Ok(Ok(_))
            );
            if !exited {
                exited = kill_and_confirm_exit(&mut child).await;
            }
            let profile_lock = self.profile_lock.lock().await.take();
            if exited {
                drop(profile_lock);
            } else if let Some(profile_lock) = profile_lock {
                // Fail closed. Releasing ownership without proving process exit
                // can start two Chromes against one persistent profile.
                warn!(
                    "Chrome exit could not be confirmed; retaining profile lock until process exit"
                );
                std::mem::forget(profile_lock);
            }
        }
    }
}

/// A mocked route: requests whose URL matches `pattern` are fulfilled with this
/// canned response instead of hitting the network.
#[derive(Clone)]
struct RouteMock {
    pattern: String,
    status: i64,
    body: String,
    content_type: String,
}

/// Outcome of a download tracked by `Page::wait_for_download`.
#[derive(Debug, Clone)]
pub struct DownloadInfo {
    pub suggested_filename: String,
    /// "inProgress", "completed", or "canceled" (Chrome's own states).
    pub state: String,
}

#[derive(Default)]
struct DownloadState {
    handler_started: bool,
    guid: Option<String>,
    latest: Option<DownloadInfo>,
}

/// Per-page network-routing state (mock rules + whether the Fetch intercept
/// loop is already running).
#[derive(Default)]
struct RouteState {
    mocks: Vec<RouteMock>,
    loop_started: bool,
}

/// What to extract in `iframe_read` / `FrameAction::Read`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// `element.outerHTML`.
    Html,
    /// `element.innerText` (falls back to `textContent`).
    Text,
}

/// Action to perform on the element resolved at the bottom of an iframe chain
/// (see `Page::act_on_iframe_element`).
enum FrameAction {
    Focus { clear: bool },
    Read(ReadMode),
}

/// Split a `frame_selector` argument into a chain of CSS selectors. Chains
/// are written Playwright-style as `"sel1 >> sel2 >> sel3"`, each hop naming
/// the `<iframe>` to descend into next; the last selector passed separately
/// to `iframe_click`/`iframe_type` targets the element inside the innermost
/// frame. A plain selector with no `>>` is a chain of length one (single
/// iframe hop), matching the pre-existing single-level API.
///
/// Known limitation: this is a naive `str::split`, not a CSS-aware parser.
/// A selector containing a literal `>>` substring inside a quoted attribute
/// value (e.g. `iframe[src*="a>>b"]`) will be incorrectly split into two
/// bogus hops. This is not expected in practice (`>>` is vanishingly rare in
/// real URLs/selectors) but is a known gap, not a supported escape hatch.
fn split_frame_chain(frame_selector: &str) -> Vec<&str> {
    frame_selector
        .split(">>")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Split and validate a `frame_selector` argument, rejecting empty/
/// whitespace/`>>`-only input up front. Without this, an accidentally empty
/// `frame_selector` (e.g. a caller-side templating bug) would silently
/// resolve to a zero-length chain and the iframe helpers would act directly
/// on the *top-level* document — which for iframe actions means acting on
/// something on the main page while the caller
/// believes they're targeting content inside an iframe.
fn require_frame_chain(frame_selector: &str) -> Result<Vec<&str>> {
    let chain = split_frame_chain(frame_selector);
    if chain.is_empty() {
        return Err(BrowserError::Protocol(format!(
            "frame_selector must contain at least one iframe CSS selector \
             (got {frame_selector:?}, which is empty/whitespace/'>>'-only)"
        )));
    }
    Ok(chain)
}

/// `Runtime.callFunctionOn` declaration and arguments that perform `action`
/// on an element already resolved (through the shadow-piercing CDP DOM walk,
/// see `Page::backend_for_piercing_selector`) inside the innermost frame of an
/// iframe chain. `this` is bound to the element, so this works identically for
/// light-DOM nodes and for nodes inside open or closed shadow roots — unlike a
/// `document.querySelector` lookup, which cannot see into shadow trees.
fn frame_action_call(action: &FrameAction) -> (&'static str, Value) {
    match action {
        FrameAction::Focus { clear } => (
            "function(clear) { this.focus(); if (clear) { if (typeof this.select === 'function') this.select(); else if (typeof this.setSelectionRange === 'function') this.setSelectionRange(0, (this.value || '').length); } return true; }",
            json!([{ "value": clear }]),
        ),
        FrameAction::Read(ReadMode::Html) => {
            ("function() { return this.outerHTML; }", json!([]))
        }
        FrameAction::Read(ReadMode::Text) => (
            "function() { return this.innerText !== undefined ? this.innerText : (this.textContent || ''); }",
            json!([]),
        ),
    }
}

/// Build an expression that returns the iframe element at `index`, walking
/// any preceding same-origin iframe hops from the current execution context.
fn build_frame_element_js(chain: &[&str], index: usize) -> String {
    let path = chain.get(..=index).unwrap_or(chain);
    let path_json = serde_json::to_string(path).unwrap_or_else(|_| "[]".into());
    format!(
        r#"(() => {{
  const chain = {path_json};
  let doc = document;
  for (let i = 0; i < chain.length; i++) {{
    const f = doc.querySelector(chain[i]);
    if (!f) throw new Error('iframe not found at step ' + i + ': ' + chain[i]);
    if (i === chain.length - 1) return f;
    let inner = null;
    try {{ inner = f.contentDocument; }} catch (e) {{ inner = null; }}
    if (!inner) throw new Error('iframe at step ' + i + ' became cross-origin');
    doc = inner;
  }}
  throw new Error('iframe path is empty');
}})()"#
    )
}

/// JS prefix: `FRAME_WALK_JS(pred)` returns true if `pred(document)` holds for
/// the top document or any reachable same-origin (nested) iframe document.
const FRAME_WALK_JS: &str = "((pred) => { const walk = (d, depth) => { if (!d) return false; try { if (pred(d)) return true; } catch (e) {} if (depth > 8) return false; for (const f of d.querySelectorAll('iframe,frame')) { let cd = null; try { cd = f.contentDocument; } catch (e) {} if (cd && walk(cd, depth + 1)) return true; } return false; }; return walk(document, 0); })";

/// `Target.setAutoAttach` params, shared by `enable_dialog_guard`'s initial
/// call and its lagged-event re-sync.
fn dialog_guard_auto_attach_params() -> Value {
    json!({
        "autoAttach": true,
        "waitForDebuggerOnStart": true,
        "flatten": true,
        "filter": [{ "type": "page", "exclude": false }, { "exclude": true }],
    })
}

/// Lets an explicit page-level dialog policy answer first.
const DIALOG_GUARD_DEFER: Duration = Duration::from_millis(300);
const DIALOG_GUARD_STEP_TIMEOUT: Duration = Duration::from_secs(5);

// A subframe that starts loading after an action is very often an ad
// slot, tracking pixel, or recommendation widget: it keeps "loading"
// (lazy scripts, refreshing ad networks) long after anything the agent
// cares about has already settled. Waiting the old 3s budget for it to
// finish turned every action on an ad-heavy page into a multi-second
// stall. Bound this to the same short window used elsewhere in this
// file for "did something real happen" (see the phase-1 detection
// window above) instead of a full load wait; a subframe that is still
// loading past this falls through to `dom_grace()` below, and a main-
// frame navigation landing right behind it is still caught by
// `SUBFRAME_MAIN_NAV_GRACE`.
const SUBFRAME_SETTLE_TIMEOUT: Duration = Duration::from_millis(400);
/// After a watched subframe settles (or its wait times out), keep watching
/// this long for a main-frame navigation that lands just behind it.
const SUBFRAME_MAIN_NAV_GRACE: Duration = Duration::from_millis(300);

/// Guard-session setup: enable the Page domain (pages only) so dialogs are
/// seen, then always resume a target paused by `waitForDebuggerOnStart`.
fn spawn_dialog_guard_setup(client: CdpClient, child: String, is_page: bool) {
    tokio::spawn(async move {
        if is_page {
            let _ = tokio::time::timeout(
                DIALOG_GUARD_STEP_TIMEOUT,
                client.send_on(&child, "Page.enable", json!({})),
            )
            .await;
        }
        // Always resume: a target left paused would hang.
        let _ = tokio::time::timeout(
            DIALOG_GUARD_STEP_TIMEOUT,
            client.send_on(&child, "Runtime.runIfWaitingForDebugger", json!({})),
        )
        .await;
    });
}

/// What one event means to `Page::wait_for_subframe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubframeWatch {
    /// The main frame started navigating: escalate to a full load wait.
    MainNavigation,
    /// The watched subframe stopped loading or went away.
    SubframeDone,
}

fn classify_subframe_event(
    ev: &CdpEvent,
    frame_id: &str,
    main_frame_id: &str,
) -> Option<SubframeWatch> {
    if matches!(
        classify_settle_event(ev, main_frame_id),
        Some(SettleEvent::MainNavigation)
    ) {
        return Some(SubframeWatch::MainNavigation);
    }
    (matches!(
        ev.method.as_str(),
        "Page.frameStoppedLoading" | "Page.frameDetached"
    ) && ev.params.get("frameId").and_then(Value::as_str) == Some(frame_id))
    .then_some(SubframeWatch::SubframeDone)
}

/// Read events until one decides the subframe wait; `None` means the stream
/// closed. With `main_only`, only a main-frame navigation ends the watch.
async fn watch_subframe(
    rx: &mut tokio::sync::broadcast::Receiver<CdpEvent>,
    sid: &str,
    frame_id: &str,
    main_frame_id: &str,
    main_only: bool,
) -> Option<SubframeWatch> {
    loop {
        match rx.recv().await {
            Ok(ev) if ev.session_id.as_deref() == Some(sid) => {
                match classify_subframe_event(&ev, frame_id, main_frame_id) {
                    Some(SubframeWatch::SubframeDone) if main_only => {}
                    Some(outcome) => return Some(outcome),
                    None => {}
                }
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(_) => return None,
        }
    }
}

/// What one event means to `Page::wait_for_load_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadWait {
    Done,
    DomReady,
}

fn classify_load_event(ev: &CdpEvent, main_frame_id: &str) -> Option<LoadWait> {
    match ev.method.as_str() {
        "Page.loadEventFired" => Some(LoadWait::Done),
        // A main-frame navigation that turns into a download (or is
        // otherwise aborted) stops loading without ever firing a load or
        // DOMContentLoaded event. Normal loads fire this after the load
        // event, so it never cuts one short.
        "Page.frameStoppedLoading"
            if ev
                .params
                .get("frameId")
                .and_then(Value::as_str)
                .is_none_or(|frame| frame == main_frame_id) =>
        {
            Some(LoadWait::Done)
        }
        "Page.domContentEventFired" => Some(LoadWait::DomReady),
        _ => None,
    }
}

/// What `Page::settle` saw right after an action.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SettleEvent {
    Loaded,
    MainNavigation,
    SubframeLoading(String),
    /// Same-document navigation or nothing navigation-like.
    SameDocument,
}

/// Map a CDP page event to a settle decision; `None` means keep listening.
/// Events without a `frameId` are treated as main-frame events.
fn classify_settle_event(ev: &CdpEvent, main_frame_id: &str) -> Option<SettleEvent> {
    match ev.method.as_str() {
        "Page.loadEventFired" => Some(SettleEvent::Loaded),
        "Page.frameStartedLoading" | "Page.frameRequestedNavigation" => {
            // disposition != "currentTab" (newTab/newWindow/download): the
            // current page itself never navigates there.
            if matches!(
                ev.params.get("disposition").and_then(Value::as_str),
                Some(d) if d != "currentTab"
            ) {
                return None;
            }
            match ev.params.get("frameId").and_then(Value::as_str) {
                Some(frame) if frame != main_frame_id => {
                    Some(SettleEvent::SubframeLoading(frame.to_string()))
                }
                _ => Some(SettleEvent::MainNavigation),
            }
        }
        "Page.navigatedWithinDocument" => match ev.params.get("frameId").and_then(Value::as_str) {
            Some(frame) if frame != main_frame_id => None,
            _ => Some(SettleEvent::SameDocument),
        },
        _ => None,
    }
}

/// Flatten a `Page.getFrameTree` response into `(frameId, name, url)` triples
/// for every frame, regardless of nesting depth or origin. Pulled out as a
/// standalone function (rather than a closure inside `frame_id_by_hint`) so
/// the matching logic in `resolve_frame_id` can be unit-tested against
/// hand-built fixtures without a live CDP connection.
fn collect_frames<'a>(node: &'a Value, out: &mut Vec<(&'a str, &'a str, &'a str)>) {
    if let Some(frame) = node.get("frame") {
        let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
        let fname = frame.get("name").and_then(Value::as_str).unwrap_or("");
        let furl = frame.get("url").and_then(Value::as_str).unwrap_or("");
        if !id.is_empty() {
            out.push((id, fname, furl));
        }
    }
    for child in node
        .get("childFrames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_frames(child, out);
    }
}

/// Resolve a single frame id from a flattened frame list by `name` or `src`
/// hint. `name` is preferred and matched exactly; `src` is matched exactly
/// against the frame's committed `url` first, then by substring (to
/// tolerate relative-vs-absolute differences). Any hint that matches *more
/// than one* frame is rejected as ambiguous rather than silently resolved to
/// the first entry — see `Page::frame_id_by_hint` doc comment for the
/// rationale and known limitations (non-unique names/URLs, redirects).
fn resolve_frame_id(frames: &[(&str, &str, &str)], name: &str, src: &str) -> Result<String> {
    let ambiguous = |what: &str, matched: &[&str]| {
        BrowserError::Protocol(format!(
            "ambiguous cross-origin iframe: {} frames match {what} (name={name:?}, src={src:?}); \
             give the iframe a unique name/id, or use a `>>` chain hop that narrows the search",
            matched.len()
        ))
    };

    if !name.is_empty() {
        let matches: Vec<&str> = frames
            .iter()
            .filter(|(_, fname, _)| *fname == name)
            .map(|(id, _, _)| *id)
            .collect();
        match matches.len() {
            0 => {} // fall through to src matching
            1 => return Ok(matches[0].to_string()),
            _ => return Err(ambiguous("by name", &matches)),
        }
    }

    if !src.is_empty() {
        let exact: Vec<&str> = frames
            .iter()
            .filter(|(_, _, furl)| *furl == src)
            .map(|(id, _, _)| *id)
            .collect();
        match exact.len() {
            1 => return Ok(exact[0].to_string()),
            n if n > 1 => return Err(ambiguous("exactly by url", &exact)),
            _ => {}
        }

        let sub: Vec<&str> = frames
            .iter()
            .filter(|(_, _, furl)| !furl.is_empty() && (furl.contains(src) || src.contains(*furl)))
            .map(|(id, _, _)| *id)
            .collect();
        match sub.len() {
            1 => return Ok(sub[0].to_string()),
            n if n > 1 => return Err(ambiguous("loosely by url substring", &sub)),
            _ => {}
        }
    }

    Err(BrowserError::Protocol({
        let urls: Vec<&str> = frames
            .iter()
            .map(|(_, _, u)| *u)
            .filter(|u| !u.is_empty())
            .collect();
        format!(
            "cross-origin iframe not found in frame tree (name={name:?}, src={src:?}); \
             {n} frames in tree: {urls:?}. \
             note: a frame that redirected or navigated after load may no longer have a \
             URL containing its original `src` attribute; \
             the caller may retry by resolving the iframe DOM node directly",
            n = frames.len(),
        )
    }))
}

/// A single attached tab.
#[derive(Clone)]
pub struct Page {
    client: CdpClient,
    session_id: String,
    target_id: String,
    /// Flatten-mode CDP sessions attached to out-of-process iframe targets,
    /// keyed by the frame/target id returned from `DOM.describeNode`.
    frame_sessions: Arc<Mutex<HashMap<String, String>>>,
    /// Browser process launched by this crate. Used only for a best-effort
    /// macOS foreground fallback; externally connected browsers leave it unset.
    #[cfg(target_os = "macos")]
    browser_pid: Option<u32>,
    /// Last known pointer position (shared across clones of this page) so mouse
    /// motion is *continuous* — the next move starts where the last one ended,
    /// instead of teleporting to a fresh random origin every click.
    pointer: Arc<Mutex<Option<(f64, f64)>>>,
    /// Serialize pointer validation and dispatch by the real page target.
    pointer_mutation: Arc<tokio::sync::Mutex<()>>,
    /// JS-dialog handling policy: (accept, prompt_text). Read by the auto-handler.
    dialog: Arc<Mutex<(bool, Option<String>)>>,
    /// Whether explicit dialog handling has installed its Page-domain listener.
    dialog_handler_started: Arc<AtomicBool>,
    /// Network mock rules + intercept-loop state.
    routes: Arc<Mutex<RouteState>>,
    /// Download tracking state armed by `arm_downloads`.
    downloads: Arc<Mutex<DownloadState>>,
    /// Stable latent input characteristics shared by all actions on this page.
    input_profile: InputProfile,
    lifecycle: Arc<PageLifecycle>,
}

struct PageLifecycle {
    cancel: CancellationToken,
    target_id: String,
    dialog_handled_targets: DialogRegistry,
    /// Whether this lifecycle holds a count in `dialog_handled_targets`.
    dialog_counted: Arc<AtomicBool>,
}

impl Drop for PageLifecycle {
    fn drop(&mut self) {
        // Cancel before releasing: a claim racing this drop either sees the
        // cancellation (and skips) or lands first and is released here.
        self.cancel.cancel();
        dialog_registry_release(
            &self.dialog_handled_targets,
            &self.target_id,
            &self.dialog_counted,
        );
    }
}

#[derive(Clone, Debug)]
struct FrameExecutionContext {
    session_id: String,
    context_id: i64,
}

#[derive(Clone, Debug)]
struct FramePointerTarget {
    session_id: String,
    root_point: (f64, f64),
    frame_point: (f64, f64),
    backend: i64,
}

/// True when `expr` starts with an anonymous `function`/`async function`
/// literal used as a bare top-level statement — e.g. `function() { ... }`.
/// That exact shape is always a SyntaxError on its own (a function
/// *declaration* requires a name), so callers of this helper can
/// unconditionally parenthesize it into a valid function *expression*
/// without changing the meaning of anything else.
fn looks_like_anonymous_function_statement(expr: &str) -> bool {
    let t = expr.trim_start();
    let t = t.strip_prefix("async").map(str::trim_start).unwrap_or(t);
    t.strip_prefix("function")
        .map(str::trim_start)
        .is_some_and(|rest| rest.starts_with('('))
}

/// True when `expr` starts with `function`/`async function`, named or not
/// (e.g. `function foo() {...}`). Unlike the anonymous case, a named
/// function *declaration* is valid top-level script — it just evaluates to
/// `undefined` rather than the function itself, so it silently discards a
/// `page.evaluate(function named(){...})`-style caller intent instead of
/// erroring. Parenthesizing is only safe to *try*, not assume: `expr` may be
/// that declaration followed by more statements (`function foo(){} foo()`),
/// which becomes a SyntaxError once wrapped — callers must fall back to the
/// unwrapped source if the wrapped evaluate fails.
fn looks_like_function_statement(expr: &str) -> bool {
    let t = expr.trim_start();
    let t = t.strip_prefix("async").map(str::trim_start).unwrap_or(t);
    let Some(rest) = t.strip_prefix("function") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.starts_with('(') {
        return true;
    }
    let name_end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(rest.len());
    name_end > 0 && rest[name_end..].trim_start().starts_with('(')
}

impl Page {
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    /// Whether two handles refer to the exact attached-page lifetime. Target
    /// ids and owner aliases may be reused after a browser generation change.
    pub fn same_identity(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.lifecycle, &other.lifecycle)
    }

    /// Close this tab at the browser target level.
    pub async fn close(&self) -> Result<()> {
        self.lifecycle.cancel.cancel();
        self.client
            .send("Target.closeTarget", json!({ "targetId": self.target_id }))
            .await?;
        Ok(())
    }

    /// Bring this target to the foreground and verify the document is visible.
    ///
    /// `Target.activateTarget` is the canonical CDP operation. On macOS, when
    /// this crate launched Chrome and CDP activation alone did not focus the
    /// window, a best-effort process-level foreground request is made before
    /// retrying. Externally connected browsers are never guessed by app name.
    pub async fn activate(&self) -> Result<PageActivation> {
        let mut visibility = String::from("unknown");
        let mut window_focused = false;

        for attempts in 1..=3_u8 {
            self.client
                .send(
                    "Target.activateTarget",
                    json!({ "targetId": self.target_id }),
                )
                .await?;

            if attempts > 1 {
                self.bring_browser_process_to_front().await;
            }
            tokio::time::sleep(Duration::from_millis(100 * u64::from(attempts))).await;

            let state = match self
                .evaluate(
                    "({visibility: document.visibilityState, windowFocused: document.hasFocus()})",
                )
                .await
            {
                Ok(state) => state,
                Err(error) if attempts < 3 => {
                    debug!(
                        "page activation visibility check failed on attempt {attempts}: {error}"
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            visibility = state
                .get("visibility")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            window_focused = state
                .get("windowFocused")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if activation_verified(&visibility, window_focused) {
                return Ok(PageActivation {
                    activated: true,
                    visibility,
                    window_focused,
                    attempts,
                });
            }
        }

        Ok(PageActivation {
            activated: activation_verified(&visibility, window_focused),
            visibility,
            window_focused,
            attempts: 3,
        })
    }

    #[cfg(target_os = "macos")]
    async fn bring_browser_process_to_front(&self) {
        let Some(pid) = self.browser_pid else {
            return;
        };
        let script = format!(
            "tell application \"System Events\" to set frontmost of first process whose unix id is {pid} to true"
        );
        let _ = Command::new("osascript")
            .args(["-e", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    #[cfg(not(target_os = "macos"))]
    async fn bring_browser_process_to_front(&self) {}

    /// Override the User-Agent for this page (session-scoped, not page-visible).
    pub async fn set_user_agent(&self, ua: &str) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": ua }),
            )
            .await?;
        Ok(())
    }

    /// Navigate and wait for the load event.
    pub async fn navigate(&self, url: &str) -> Result<()> {
        // Enable Page domain only (needed for lifecycle); avoid Runtime.enable.
        self.client
            .send_on(&self.session_id, "Page.enable", json!({}))
            .await?;
        self.client
            .send_on(&self.session_id, "Page.navigate", json!({ "url": url }))
            .await?;
        self.wait_for_load().await?;
        Ok(())
    }

    async fn wait_for_load(&self) -> Result<()> {
        let rx = self.client.events();
        self.wait_for_load_on(rx).await
    }

    /// Wait for the page's load event on an already-subscribed event stream.
    /// Once the DOM is ready (DOMContentLoaded), the load event gets at most
    /// a few more seconds: heavy pages (ads, trackers, endless images) may not
    /// fire it for tens of seconds although the document is usable, and every
    /// act tool waited the full 30 s for them.
    async fn wait_for_load_on(
        &self,
        mut rx: tokio::sync::broadcast::Receiver<CdpEvent>,
    ) -> Result<()> {
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut dom_ready = false;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.session_id.as_deref() != Some(&self.session_id) {
                        continue;
                    }
                    match classify_load_event(&ev, &self.target_id) {
                        Some(LoadWait::Done) => return Ok(()),
                        Some(LoadWait::DomReady) if !dom_ready => {
                            dom_ready = true;
                            deadline =
                                deadline.min(tokio::time::Instant::now() + Duration::from_secs(5));
                        }
                        _ => {}
                    }
                }
                Ok(Err(_)) => return Ok(()), // lagged/closed: proceed best-effort
                Err(_) => return Ok(()),     // timeout: proceed best-effort
            }
        }
    }

    /// One-shot JS evaluation. Defaults to an **isolated world** so the
    /// execution isn't observable by the page (avoids the `mainWorldExecution`
    /// automation tell). Never enables the Runtime domain. Note: isolated-world
    /// code shares the DOM but cannot see JS globals the page set on `window` —
    /// use `evaluate_main` for that.
    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.eval_raw(expression, true).await
    }

    /// Evaluate in the page's **main world** (can read page-set `window`
    /// globals, but the execution is observable). Prefer `evaluate`.
    pub async fn evaluate_main(&self, expression: &str) -> Result<Value> {
        self.eval_raw(expression, false).await
    }

    async fn main_frame_id(&self) -> Result<String> {
        let tree = self
            .client
            .send_on(&self.session_id, "Page.getFrameTree", json!({}))
            .await?;
        tree.get("frameTree")
            .and_then(|t| t.get("frame"))
            .and_then(|f| f.get("id"))
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| BrowserError::Protocol("no main frame id".into()))
    }

    async fn eval_raw(&self, expression: &str, isolated: bool) -> Result<Value> {
        // Anonymous `function(){}` is always a SyntaxError unwrapped, so
        // wrapping it in parens is unconditionally safe. A named function
        // declaration is valid on its own but evaluates to `undefined`, not
        // the function, so it's also worth wrapping — but only as an
        // attempt: `expr` could be that declaration plus more statements,
        // which becomes a SyntaxError once wrapped. The raw source is the
        // fallback in that case (see below).
        let is_anonymous_fn = looks_like_anonymous_function_statement(expression);
        let wrapped = (is_anonymous_fn || looks_like_function_statement(expression))
            .then(|| format!("({expression})"));
        let mut params = json!({
            "expression": wrapped.as_deref().unwrap_or(expression),
            "returnByValue": true,
            "awaitPromise": true,
        });
        if isolated {
            // Create a fresh isolated world (valid after navigation) and target it.
            // Fall back to the main world if the page domain isn't ready.
            if let Ok(frame) = self.main_frame_id().await {
                if let Ok(w) = self
                    .client
                    .send_on(
                        &self.session_id,
                        "Page.createIsolatedWorld",
                        json!({
                            "frameId": frame,
                            "worldName": "ab_isolated",
                            "grantUniversalAccess": false,
                        }),
                    )
                    .await
                {
                    if let Some(ctx) = w.get("executionContextId").and_then(Value::as_i64) {
                        params["contextId"] = json!(ctx);
                    }
                }
            }
        }
        let mut res = self
            .client
            .send_on(&self.session_id, "Runtime.evaluate", params.clone())
            .await?;
        let mut current_expr = wrapped.as_deref().unwrap_or(expression);
        if res.get("exceptionDetails").is_some() && wrapped.is_some() && !is_anonymous_fn {
            params["expression"] = json!(expression);
            res = self
                .client
                .send_on(&self.session_id, "Runtime.evaluate", params.clone())
                .await?;
            current_expr = expression;
        }
        if let Some(exc) = res.get("exceptionDetails") {
            return Err(BrowserError::Protocol(format!("JS exception: {exc}")));
        }
        // Callers routinely pass a bare function literal (arrow or
        // `function`), copying the Playwright `page.evaluate(() => ...)`
        // idiom. `Runtime.evaluate` treats the string as a raw expression —
        // it does NOT call it — so `() => foo` yields the Function value
        // itself, which can't be serialized by `returnByValue` (comes back
        // as `{}`), silently discarding the caller's intent. Defining a
        // function literal has no side effects, so it's safe to notice the
        // mismatch and re-run once, wrapped as an immediately-invoked call.
        if res
            .get("result")
            .and_then(|r| r.get("type"))
            .and_then(Value::as_str)
            == Some("function")
        {
            let mut retry_params = params;
            retry_params["expression"] = json!(format!("({current_expr})()"));
            // The retry is a real re-execution of caller-provided code, not a
            // side-effect-free formality: it can throw (`() => { throw ... }`)
            // or the transport can fail. Both must surface like any other
            // evaluate() failure — swallowing them previously turned a thrown
            // error into a silently-wrong `null` result.
            let retry_res = self
                .client
                .send_on(&self.session_id, "Runtime.evaluate", retry_params)
                .await?;
            if let Some(exc) = retry_res.get("exceptionDetails") {
                return Err(BrowserError::Protocol(format!("JS exception: {exc}")));
            }
            res = retry_res;
        }
        let result = res.get("result");
        // JSON can't represent NaN/Infinity/-0/BigInt, so `returnByValue`
        // reports them via `unserializableValue` (a display string like
        // "NaN" or "10n") instead of `value`, which used to be silently
        // read as absent and returned as `null`. Fail loudly instead so
        // callers know to convert the value themselves (e.g. `String(x)`).
        if let Some(unserializable) = result
            .and_then(|r| r.get("unserializableValue"))
            .and_then(Value::as_str)
        {
            return Err(BrowserError::Protocol(format!(
                "evaluate() result is not JSON-serializable ({unserializable}); convert it in the expression first (e.g. wrap in String(...))"
            )));
        }
        Ok(result
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Current document URL.
    pub async fn url(&self) -> Result<String> {
        Ok(self
            .evaluate("location.href")
            .await?
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    /// Accessibility-tree snapshot with [ref] handles for interactive nodes.
    pub async fn snapshot(&self) -> Result<Snapshot> {
        self.client
            .send_on(&self.session_id, "Accessibility.enable", json!({}))
            .await?;
        let res = self
            .client
            .send_on(&self.session_id, "Accessibility.getFullAXTree", json!({}))
            .await?;
        let nodes = res
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let document = self.current_main_document_identity().await?;
        let mut snap = snapshot::render_with_document(&nodes, Some(document));
        snap.text = mask::mask(snap.text);
        Ok(snap)
    }

    async fn current_main_document_identity(&self) -> Result<DocumentIdentity> {
        let tree = self
            .client
            .send_on(&self.session_id, "Page.getFrameTree", json!({}))
            .await?;
        let frame = tree
            .get("frameTree")
            .and_then(|tree| tree.get("frame"))
            .ok_or_else(|| BrowserError::Protocol("no main frame identity".into()))?;
        let frame_id = frame
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("main frame has no id".into()))?;
        let loader_id = frame
            .get("loaderId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("main frame has no loaderId".into()))?;
        Ok(DocumentIdentity {
            target_id: self.target_id.clone(),
            frame_id: frame_id.to_string(),
            loader_id: loader_id.to_string(),
        })
    }

    /// Re-prove that a snapshot ref still belongs to this exact live document.
    pub async fn validate_element_ref(&self, element: &ElementRef) -> Result<()> {
        let expected = element.document.as_ref().ok_or_else(|| {
            BrowserError::Protocol("unproven ref: re-snapshot the live page".into())
        })?;
        let live = self.current_main_document_identity().await?;
        if &live != expected {
            return Err(BrowserError::Protocol(
                "stale ref: the page target or document changed; re-snapshot".into(),
            ));
        }
        let resolved = self
            .client
            .send_on(
                &self.session_id,
                "DOM.resolveNode",
                json!({ "backendNodeId": element.backend_node_id }),
            )
            .await
            .map_err(|_| BrowserError::Protocol("stale ref: node no longer resolves".into()))?;
        if resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(BrowserError::Protocol(
                "stale ref: node has no live object".into(),
            ));
        }
        Ok(())
    }

    /// Bind a selector-resolved backend node to the current document identity.
    pub async fn element_ref_for_backend(&self, backend_node_id: i64) -> Result<ElementRef> {
        Ok(ElementRef {
            backend_node_id,
            document: Some(self.current_main_document_identity().await?),
        })
    }

    /// Full-page PNG screenshot, returned as raw bytes.
    pub async fn screenshot(&self) -> Result<Vec<u8>> {
        let res = self
            .client
            .send_on(
                &self.session_id,
                "Page.captureScreenshot",
                json!({ "format": "png", "captureBeyondViewport": true }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("no screenshot data".into()))?;
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| BrowserError::Protocol(e.to_string()))
    }

    /// Extract readable page text (best-effort, main content).
    pub async fn text(&self) -> Result<String> {
        Ok(mask::mask(
            self.evaluate("document.body ? document.body.innerText : ''")
                .await?
                .as_str()
                .unwrap_or("")
                .to_string(),
        ))
    }

    /// Extract the page as Markdown (headings, links, lists, code, quotes).
    /// A pragmatic DOM walker — smaller and more stable than raw HTML.
    pub async fn read_markdown(&self) -> Result<String> {
        let js = r#"(() => {
          const skip = new Set(['SCRIPT','STYLE','NOSCRIPT','SVG','CANVAS','IFRAME','HEAD','NAV','FOOTER']);
          const out = [];
          const inline = (el) => {
            let s = '';
            el.childNodes.forEach((n) => {
              if (n.nodeType === 3) s += n.textContent;
              else if (n.nodeType === 1) {
                const t = n.tagName;
                if (t === 'A' && n.getAttribute('href')) s += '[' + inline(n).trim() + '](' + n.href + ')';
                else if (t === 'STRONG' || t === 'B') s += '**' + inline(n).trim() + '**';
                else if (t === 'EM' || t === 'I') s += '*' + inline(n).trim() + '*';
                else if (t === 'CODE') s += '`' + n.textContent + '`';
                else if (t === 'BR') s += '\n';
                else s += inline(n);
              }
            });
            return s;
          };
          const walk = (el) => {
            for (const n of el.children) {
              const t = n.tagName;
              if (skip.has(t)) continue;
              if (/^H[1-6]$/.test(t)) { const s = inline(n).trim(); if (s) out.push('#'.repeat(+t[1]) + ' ' + s); }
              else if (t === 'P') { const s = inline(n).trim(); if (s) out.push(s); }
              else if (t === 'LI') { const s = inline(n).trim(); if (s) out.push('- ' + s); }
              else if (t === 'PRE') { const s = n.textContent.trim(); if (s) out.push('```\n' + s + '\n```'); }
              else if (t === 'BLOCKQUOTE') { const s = inline(n).trim(); if (s) out.push('> ' + s); }
              else walk(n);
            }
          };
          walk(document.body || document.documentElement);
          return out.join('\n\n');
        })()"#;
        Ok(mask::mask(
            self.evaluate(js).await?.as_str().unwrap_or("").to_string(),
        ))
    }
}

fn ax_hit_has_backend_ancestor(nodes: &[Value], hit_backend: i64, target_backend: i64) -> bool {
    let mut current = nodes
        .iter()
        .find(|node| node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(hit_backend));
    for _ in 0..nodes.len() {
        let Some(node) = current else { return false };
        if node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(target_backend) {
            return true;
        }
        let Some(parent_id) = node.get("parentId").and_then(Value::as_str) else {
            return false;
        };
        current = nodes
            .iter()
            .find(|candidate| candidate.get("nodeId").and_then(Value::as_str) == Some(parent_id));
    }
    false
}

fn collect_piercing_query_roots(node: &Value, include_node: bool, out: &mut Vec<i64>) {
    if include_node {
        if let Some(backend) = node.get("backendNodeId").and_then(Value::as_i64) {
            out.push(backend);
        }
    }
    if let Some(shadow_roots) = node.get("shadowRoots").and_then(Value::as_array) {
        for shadow_root in shadow_roots {
            collect_piercing_query_roots(shadow_root, true, out);
        }
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            collect_piercing_query_roots(child, false, out);
        }
    }
}

/// Actions driven by an accessibility `[ref]` (its backendDOMNodeId).
impl Page {
    /// Resolve an interior click point and effective target width from a node's
    /// box model. The width feeds the Fitts-law movement-time model.
    async fn node_pointer_target(&self, backend: i64) -> Result<Option<(f64, f64, f64)>> {
        let res = self
            .client
            .send_on(
                &self.session_id,
                "DOM.getBoxModel",
                json!({ "backendNodeId": backend }),
            )
            .await;
        let Ok(res) = res else { return Ok(None) };
        let quad = res
            .get("model")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array);
        let Some(q) = quad else { return Ok(None) };
        if q.len() < 8 {
            return Ok(None);
        }
        let xs: Vec<f64> = [q[0].as_f64(), q[2].as_f64(), q[4].as_f64(), q[6].as_f64()]
            .into_iter()
            .flatten()
            .collect();
        let ys: Vec<f64> = [q[1].as_f64(), q[3].as_f64(), q[5].as_f64(), q[7].as_f64()]
            .into_iter()
            .flatten()
            .collect();
        if xs.len() < 4 || ys.len() < 4 {
            return Ok(None);
        }
        let cx = xs.iter().sum::<f64>() / 4.0;
        let cy = ys.iter().sum::<f64>() / 4.0;
        // Humans never click the pixel-perfect center of a target — detectors
        // flag `hasClickedExactCenter`. Aim at an off-center point inside the box.
        let half_w = (xs.iter().cloned().fold(f64::MIN, f64::max)
            - xs.iter().cloned().fold(f64::MAX, f64::min))
            / 2.0;
        let half_h = (ys.iter().cloned().fold(f64::MIN, f64::max)
            - ys.iter().cloned().fold(f64::MAX, f64::min))
            / 2.0;
        Ok(Some((
            cx + centered_offset(half_w),
            cy + centered_offset(half_h),
            (half_w * 2.0).min(half_h * 2.0).max(8.0),
        )))
    }

    /// Resolve a CSS selector to a backendDOMNodeId (for act-by-selector).
    pub async fn backend_for_selector(&self, selector: &str) -> Result<Option<i64>> {
        let doc = self
            .client
            .send_on(&self.session_id, "DOM.getDocument", json!({ "depth": 0 }))
            .await?;
        let Some(root) = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(Value::as_i64)
        else {
            return Ok(None);
        };
        let q = self
            .client
            .send_on(
                &self.session_id,
                "DOM.querySelector",
                json!({ "nodeId": root, "selector": selector }),
            )
            .await;
        let nid = q
            .ok()
            .and_then(|v| v.get("nodeId").and_then(Value::as_i64))
            .filter(|n| *n != 0);
        let Some(nid) = nid else { return Ok(None) };
        let d = self
            .client
            .send_on(
                &self.session_id,
                "DOM.describeNode",
                json!({ "nodeId": nid }),
            )
            .await?;
        Ok(d.get("node")
            .and_then(|n| n.get("backendNodeId"))
            .and_then(Value::as_i64))
    }

    /// Search the page's visible text for a query; returns matching snippets.
    pub async fn find(
        &self,
        query: &str,
        regex: bool,
        ignore_case: bool,
        max: usize,
    ) -> Result<Value> {
        let js = format!(
            r#"(() => {{
              const q = {q}, rx = {rx}, ic = {ic}, max = {max};
              let re = null; try {{ if (rx) re = new RegExp(q, ic ? 'i' : ''); }} catch (_) {{}}
              const test = (s) => rx ? (re && re.test(s)) : (ic ? s.toLowerCase().includes(q.toLowerCase()) : s.includes(q));
              const out = [];
              for (const n of document.body ? document.body.querySelectorAll('*') : []) {{
                if (n.children.length) continue;
                const t = (n.innerText || n.textContent || '').trim();
                if (t && t.length < 300 && test(t)) out.push(t);
                if (out.length >= max * 3) break;
              }}
              return [...new Set(out)].slice(0, max);
            }})()"#,
            q = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into()),
            rx = regex,
            ic = ignore_case,
            max = max,
        );
        let v = self.evaluate(&js).await?;
        Ok(match v {
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|i| match i {
                        Value::String(s) => Value::String(mask::mask(s)),
                        o => o,
                    })
                    .collect(),
            ),
            o => o,
        })
    }

    /// Actionability hit-test using only browser protocol domains, avoiding
    /// main-world Runtime execution that a page can observe. Returns true when
    /// the point lands on the target or its accessibility ancestor chain.
    async fn point_hits_node(&self, backend: i64, x: f64, y: f64) -> Result<bool> {
        self.point_hits_node_on(&self.session_id, backend, x, y)
            .await
    }

    /// Same as [`point_hits_node`](Self::point_hits_node), scoped to an
    /// arbitrary CDP session (e.g. an OOPIF's own target session, where
    /// coordinates are relative to that frame's own viewport rather than the
    /// top-level page's).
    async fn point_hits_node_on(
        &self,
        session_id: &str,
        backend: i64,
        x: f64,
        y: f64,
    ) -> Result<bool> {
        // Input events use viewport coordinates, while DOM.getNodeForLocation
        // expects document coordinates.
        let metrics = self
            .client
            .send_on(session_id, "Page.getLayoutMetrics", json!({}))
            .await?;
        let viewport = metrics
            .get("cssVisualViewport")
            .or_else(|| metrics.get("visualViewport"));
        let page_x = viewport
            .and_then(|value| value.get("pageX"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let page_y = viewport
            .and_then(|value| value.get("pageY"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let hit = self
            .client
            .send_on(
                session_id,
                "DOM.getNodeForLocation",
                json!({
                    "x": (x + page_x).round() as i64,
                    "y": (y + page_y).round() as i64,
                }),
            )
            .await
            .map_err(|error| {
                BrowserError::Protocol(format!("DOM hit-test failed at ({x:.2}, {y:.2}): {error}"))
            })?;
        let Some(hit_backend) = hit.get("backendNodeId").and_then(Value::as_i64) else {
            return Ok(false);
        };
        if hit_backend == backend {
            return Ok(true);
        }

        let relatives = self
            .client
            .send_on(
                session_id,
                "Accessibility.getPartialAXTree",
                json!({
                    "backendNodeId": hit_backend,
                    "fetchRelatives": true,
                }),
            )
            .await?;
        Ok(relatives
            .get("nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| ax_hit_has_backend_ancestor(nodes, hit_backend, backend)))
    }

    /// Resolve a backend node to a Runtime objectId (for JS calls on it).
    /// Whether the focused element belongs to a canvas-rendered terminal
    /// emulator (xterm.js is the overwhelming majority of these in the wild —
    /// RunPod, Jupyter, code-server, GitHub Codespaces web terminals all
    /// embed it). These emulators keep a decoy off-screen `<textarea>`
    /// purely to capture OS keyboard/IME events and then drive the visible
    /// `<canvas>` themselves; they don't rely on the browser's native text-
    /// editing/composition pipeline the way a normal `<input>`/`<textarea>`
    /// does. `dispatch_paste_cancellable`'s `Input.insertText` step never
    /// reaches them, so long text silently vanishes. Only checks the
    /// top-level page's focus — same documented limitation as
    /// `reject_if_key_would_open_focused_select_popup`.
    async fn focused_element_is_terminal_like(&self) -> bool {
        self.evaluate(
            "(() => { const el = document.activeElement; if (!el) return false; \
             return !!(el.closest && el.closest('.xterm, .xterm-helper-textarea')); })()",
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    }

    async fn resolve_object(&self, backend: i64) -> Result<Option<String>> {
        let res = self
            .client
            .send_on(
                &self.session_id,
                "DOM.resolveNode",
                json!({ "backendNodeId": backend }),
            )
            .await;
        Ok(res.ok().and_then(|r| {
            r.get("object")
                .and_then(|o| o.get("objectId"))
                .and_then(Value::as_str)
                .map(String::from)
        }))
    }

    async fn resolve_object_in_context(
        &self,
        backend: i64,
        execution_context_id: i64,
    ) -> Result<Option<String>> {
        let res = self
            .client
            .send_on(
                &self.session_id,
                "DOM.resolveNode",
                json!({
                    "backendNodeId": backend,
                    "executionContextId": execution_context_id,
                }),
            )
            .await;
        Ok(res.ok().and_then(|response| {
            response
                .get("object")
                .and_then(|object| object.get("objectId"))
                .and_then(Value::as_str)
                .map(String::from)
        }))
    }

    /// Move the pointer to (x, y) along a curved path sampled at a variable
    /// input cadence. Event count follows estimated movement time rather than
    /// a fixed pixels-per-event ratio.
    async fn human_move_to(&self, x: f64, y: f64, target_width: f64) -> Result<()> {
        let (sx, sy) = {
            let p = self.pointer.lock().unwrap();
            match *p {
                Some(pos) => pos,
                None => (x - 120.0 + rand_f64(90.0), y - 90.0 + rand_f64(70.0)),
            }
        };
        self.move_pointer_path(sx, sy, x, y, target_width, 0).await
    }

    /// Dispatch one pointer trajectory. `buttons` is zero for ordinary travel
    /// and one while carrying an active left-button drag.
    async fn move_pointer_path(
        &self,
        sx: f64,
        sy: f64,
        x: f64,
        y: f64,
        target_width: f64,
        buttons: u8,
    ) -> Result<()> {
        if buttons == 0 {
            // Free travel follows a human motion template (see motion.rs).
            // Plan synchronously: ThreadRng must not live across an await.
            let plan = motion::plan_travel(sx, sy, x, y, &mut thread_rng());
            if let Some(steps) = plan {
                for step in steps {
                    let ms = step.delay_ms.round().clamp(0.0, 400.0) as u64;
                    if ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    self.client
                        .send_on(
                            &self.session_id,
                            "Input.dispatchMouseEvent",
                            json!({ "type": "mouseMoved", "x": step.x.max(0.0), "y": step.y.max(0.0) }),
                        )
                        .await?;
                }
                *self.pointer.lock().unwrap() = Some((x, y));
                return Ok(());
            }
        }

        let dx = x - sx;
        let dy = y - sy;
        let dist = (dx * dx + dy * dy).sqrt().max(1.0);
        let drag_scale = if buttons == 0 { 1.0 } else { 1.15 };
        let duration_ms =
            fitts_duration_ms(dist, target_width) * sample_lognormal(1.0, 0.18) * drag_scale;
        let index_of_difficulty = fitts_index_of_difficulty(dist, target_width);
        let steps = if buttons == 0 {
            movement_step_count(duration_ms, self.input_profile.cadence_hz)
        } else {
            drag_step_count(index_of_difficulty)
        };
        let cadence_ms = duration_ms / steps as f64;

        // Correlated lateral deviation, tapered to zero at both endpoints.
        let nx = -dy / dist;
        let ny = dx / dist;
        let lateral_scale = if buttons == 0 { 0.08 } else { 0.04 };
        let bow = sample_normal(0.0, (dist * lateral_scale).min(36.0));
        let mut correlated_noise = 0.0;

        for i in 1..=steps {
            let u = i as f64 / steps as f64;
            let progress = minimum_jerk(u);
            let envelope = 4.0 * u * (1.0 - u);
            correlated_noise = 0.82 * correlated_noise + sample_normal(0.0, 0.7);
            let lateral = envelope * (bow + correlated_noise);
            let px = sx + dx * progress + nx * lateral;
            let py = sy + dy * progress + ny * lateral;
            let mut params = json!({ "type": "mouseMoved", "x": px, "y": py });
            if buttons != 0 {
                params["button"] = json!("left");
                params["buttons"] = json!(buttons);
            }
            self.client
                .send_on(&self.session_id, "Input.dispatchMouseEvent", params)
                .await?;
            let ms = sample_lognormal(cadence_ms, 0.16).clamp(2.0, 40.0) as u64;
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        *self.pointer.lock().unwrap() = Some((x, y));
        Ok(())
    }

    /// Playwright-style pre-action: bring the node into the viewport so its
    /// box-model coordinates are valid, then let layout settle briefly. Used by
    /// every coordinate-based action (click/hover/drag) and by focus/type so
    /// off-screen targets don't silently miss.
    async fn scroll_into_view(&self, backend: i64) {
        let _ = self
            .client
            .send_on(
                &self.session_id,
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(rand_u64(30, 80))).await;
    }

    /// Focus a node and enter text. Delivery is selected from a smooth,
    /// length-weighted mix of per-character key events and paste-style input.
    pub async fn type_text(&self, backend: i64, text: &str, clear: bool) -> Result<()> {
        self.type_text_cancellable(backend, text, clear, &CancellationToken::new())
            .await
    }

    /// Like [`Page::type_text`], but stops between key events when `cancel`
    /// is triggered. Text already entered remains in the field.
    pub async fn type_text_cancellable(
        &self,
        backend: i64,
        text: &str,
        clear: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure_typing_active(cancel)?;
        self.scroll_into_view(backend).await;
        self.client
            .send_on(
                &self.session_id,
                "DOM.focus",
                json!({ "backendNodeId": backend }),
            )
            .await?;
        if clear {
            if let Some(obj) = self.resolve_object(backend).await? {
                self.client
                    .send_on(
                        &self.session_id,
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": obj,
                            "functionDeclaration":
                                "function(){ if (this.select) this.select(); else if (this.setSelectionRange) this.setSelectionRange(0, (this.value||'').length); }",
                        }),
                    )
                    .await?;
            }
        }

        self.dispatch_text_cancellable(&self.session_id, text, clear, cancel)
            .await
    }

    /// Dispatch text to the element currently focused in `session_id`.
    /// Keeping the session explicit lets iframe typing target an OOPIF's own
    /// renderer session instead of always falling back to the top-level page.
    async fn dispatch_text_cancellable(
        &self,
        session_id: &str,
        text: &str,
        clear: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if clear {
            // Delete the selection so typed keys replace it.
            for kind in ["keyDown", "keyUp"] {
                self.client
                    .send_on(
                        session_id,
                        "Input.dispatchKeyEvent",
                        json!({ "type": kind, "key": "Delete", "code": "Delete", "windowsVirtualKeyCode": 46, "nativeVirtualKeyCode": 46, "modifiers": 0 }),
                    )
                    .await?;
            }
        }

        ensure_typing_active(cancel)?;
        // Canvas-based terminal emulators (xterm.js) don't react to the
        // simulated-paste path (`Input.insertText`) — fall back to real
        // per-character keydown dispatch regardless of length. See
        // `focused_element_is_terminal_like`.
        let force_char_mode =
            session_id == self.session_id && self.focused_element_is_terminal_like().await;
        if !force_char_mode
            && should_paste_text(
                text,
                self.input_profile.paste_midpoint_chars,
                self.input_profile.paste_slope,
            )
        {
            return self
                .dispatch_paste_cancellable(session_id, text, cancel)
                .await;
        }

        let mut shift_held = false;
        for ch in text.chars() {
            if cancel.is_cancelled() {
                if shift_held {
                    self.release_shift_on(session_id).await?;
                }
                return Err(BrowserError::TypingCancelled);
            }
            // A space keystroke is also the native "open the dropdown"
            // activation key for a focused <select> on macOS — see
            // `reject_if_key_would_open_focused_select_popup`. Typed text
            // containing a space (e.g. filling "Productivity Apps" into a
            // select-labeled form field) can hit this mid-string.
            if ch == ' ' {
                self.reject_if_key_would_open_focused_select_popup(" ")
                    .await?;
            }
            let s = ch.to_string();
            let (code, vk) = us_qwerty_key(ch);
            let need_shift = needs_shift(ch);
            // Real keyboards produce shifted chars (uppercase, @, !, …) only
            // while Shift is physically held. Detectors flag e.g. "@ typed
            // without a modifier". Press/release Shift around such characters.
            if need_shift && !shift_held {
                self.client
                    .send_on(
                        session_id,
                        "Input.dispatchKeyEvent",
                        json!({ "type": "keyDown", "key": "Shift", "code": "ShiftLeft", "windowsVirtualKeyCode": 16, "nativeVirtualKeyCode": modifier_native_key_code(16), "modifiers": 8 }),
                    )
                    .await?;
                shift_held = true;
                if typing_delay(cancel, sample_lognormal_ms(27.0, 0.28, 12, 70))
                    .await
                    .is_err()
                {
                    self.release_shift_on(session_id).await?;
                    return Err(BrowserError::TypingCancelled);
                }
            } else if !need_shift && shift_held {
                self.release_shift_on(session_id).await?;
                shift_held = false;
            }
            let modifiers = if need_shift { 8 } else { 0 };
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyDown", "text": s, "key": s, "unmodifiedText": s, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk, "modifiers": modifiers }),
                )
                .await?;
            // Key hold time (press duration), then release.
            let cancelled = typing_delay(cancel, sample_lognormal_ms(48.0, 0.35, 15, 140))
                .await
                .is_err();
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyUp", "key": s, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk, "modifiers": modifiers }),
                )
                .await?;
            if cancelled {
                if shift_held {
                    self.release_shift_on(session_id).await?;
                }
                return Err(BrowserError::TypingCancelled);
            }
            // Inter-key gap with real human burstiness (bimodal): most keys are
            // moderate, ~12% are fast bursts, ~18% are longer "thinking" pauses.
            // High variance is itself a human signal — metronomic typing is a tell.
            let roll = rand::random::<f64>();
            let gap = if roll < 0.12 {
                sample_lognormal_ms(32.0, 0.28, 12, 80)
            } else if roll < 0.30 {
                sample_lognormal_ms(320.0, 0.38, 120, 900)
            } else {
                sample_lognormal_ms(105.0, 0.32, 35, 300)
            };
            if typing_delay(cancel, gap).await.is_err() {
                if shift_held {
                    self.release_shift_on(session_id).await?;
                }
                return Err(BrowserError::TypingCancelled);
            }
        }
        if shift_held {
            self.release_shift_on(session_id).await?;
        }
        Ok(())
    }

    async fn dispatch_paste_cancellable(
        &self,
        session_id: &str,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure_typing_active(cancel)?;
        typing_delay(cancel, sample_lognormal_ms(145.0, 0.30, 60, 400)).await?;

        // Prefer the real OS clipboard (see `write_system_clipboard`); if no
        // clipboard tool is available in this environment, fall back to the
        // old `Input.insertText` behavior rather than failing the whole
        // typing action.
        let previous_clipboard = read_system_clipboard().await;
        let use_real_clipboard = match write_system_clipboard(text).await {
            Ok(()) => true,
            Err(error) => {
                warn!("clipboard write failed, falling back to Input.insertText: {error}");
                false
            }
        };

        #[cfg(target_os = "macos")]
        let (modifier_key, modifier_code, modifier_vk, modifiers) = ("Meta", "MetaLeft", 91, 4);
        #[cfg(not(target_os = "macos"))]
        let (modifier_key, modifier_code, modifier_vk, modifiers) =
            ("Control", "ControlLeft", 17, 2);

        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "key": modifier_key, "code": modifier_code, "windowsVirtualKeyCode": modifier_vk, "nativeVirtualKeyCode": modifier_native_key_code(modifier_vk), "modifiers": modifiers }),
            )
            .await?;
        if typing_delay(cancel, sample_lognormal_ms(34.0, 0.28, 15, 90))
            .await
            .is_err()
        {
            self.release_modifier_on(session_id, modifier_key, modifier_code, modifier_vk)
                .await?;
            if use_real_clipboard {
                restore_system_clipboard(previous_clipboard).await;
            }
            return Err(BrowserError::TypingCancelled);
        }

        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "key": "v", "code": "KeyV", "windowsVirtualKeyCode": 86, "nativeVirtualKeyCode": 86, "modifiers": modifiers }),
            )
            .await?;
        let cancelled = typing_delay(cancel, sample_lognormal_ms(45.0, 0.30, 15, 120))
            .await
            .is_err();
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": "v", "code": "KeyV", "windowsVirtualKeyCode": 86, "nativeVirtualKeyCode": 86, "modifiers": modifiers }),
            )
            .await?;
        if cancelled {
            self.release_modifier_on(session_id, modifier_key, modifier_code, modifier_vk)
                .await?;
            if use_real_clipboard {
                restore_system_clipboard(previous_clipboard).await;
            }
            return Err(BrowserError::TypingCancelled);
        }

        if typing_delay(cancel, sample_lognormal_ms(20.0, 0.28, 8, 60))
            .await
            .is_err()
        {
            self.release_modifier_on(session_id, modifier_key, modifier_code, modifier_vk)
                .await?;
            if use_real_clipboard {
                restore_system_clipboard(previous_clipboard).await;
            }
            return Err(BrowserError::TypingCancelled);
        }
        self.release_modifier_on(session_id, modifier_key, modifier_code, modifier_vk)
            .await?;

        if use_real_clipboard {
            // Give the browser a beat to actually process the paste before
            // putting the user's previous clipboard contents back.
            let _ = typing_delay(cancel, sample_lognormal_ms(60.0, 0.25, 30, 150)).await;
            restore_system_clipboard(previous_clipboard).await;
            return if cancel.is_cancelled() {
                Err(BrowserError::TypingCancelled)
            } else {
                Ok(())
            };
        }

        ensure_typing_active(cancel)?;
        // No working clipboard tool in this environment: fall back to
        // `Input.insertText`. This works for native `<input>`/`<textarea>`/
        // `contenteditable` targets but is silently ignored by canvas-based
        // terminal emulators (xterm.js) — see `write_system_clipboard`.
        self.client
            .send_on(session_id, "Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    async fn release_modifier_on(
        &self,
        session_id: &str,
        key: &str,
        code: &str,
        vk: u32,
    ) -> Result<()> {
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": modifier_native_key_code(vk), "modifiers": 0 }),
            )
            .await?;
        Ok(())
    }

    async fn release_shift_on(&self, session_id: &str) -> Result<()> {
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": "Shift", "code": "ShiftLeft", "windowsVirtualKeyCode": 16, "nativeVirtualKeyCode": modifier_native_key_code(16), "modifiers": 0 }),
            )
            .await?;
        Ok(())
    }

    /// Wait for the page to settle after an action: if a navigation starts,
    /// wait for its load; otherwise apply a short DOM grace period. This is the
    /// cheap "did something happen" signal the act tools read back.
    pub async fn settle(&self) {
        let mut rx = self.client.events();
        let sid = self.session_id.clone();
        // In Chrome a page target's main frame id is its target id, so the
        // main frame can be told apart from subframes without a round trip.
        let main_frame = self.target_id.clone();
        // Phase 1: within a short window, detect whether a navigation began.
        // A same-document navigation (history.pushState in a single-page app)
        // never fires Page.loadEventFired, so it must not wait for a load: it
        // takes the no-navigation path below (DOM grace + two paint frames).
        // Waiting for the load there cost the full 30 s on every SPA link click.
        //
        // Subframe loads are classified separately: `Page.loadEventFired` never
        // fires for an iframe-only load.
        let detected = tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                match rx.recv().await {
                    Ok(ev) if ev.session_id.as_deref() == Some(&sid) => {
                        if let Some(kind) = classify_settle_event(&ev, &main_frame) {
                            return kind;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => return SettleEvent::SameDocument,
                }
            }
        })
        .await;

        match detected {
            Ok(SettleEvent::Loaded) => {}
            // Keep consuming the same stream: a fresh subscription would
            // drop events already queued (e.g. the load event itself).
            Ok(SettleEvent::MainNavigation) => self.wait_for_load_on(rx).await.unwrap_or(()),
            Ok(SettleEvent::SubframeLoading(frame_id)) => {
                // A real main-frame nav can still arrive after the subframe
                // event won phase 1; escalate to the full wait if it does.
                if self
                    .wait_for_subframe(&mut rx, &frame_id, &main_frame)
                    .await
                {
                    self.wait_for_load_on(rx).await.unwrap_or(());
                } else {
                    self.dom_grace().await;
                }
            }
            Ok(SettleEvent::SameDocument) | Err(_) => self.dom_grace().await,
        }
    }

    /// Wait (bounded) for a subframe to stop loading. Returns `true` if a
    /// main-frame navigation was seen instead, so the caller should escalate
    /// to `wait_for_load_on`. A frame that turns into a download or never
    /// finishes must not hold the caller for long. Once the subframe is done
    /// (or the wait times out) a short grace window still watches for a
    /// main-frame navigation landing right behind it.
    async fn wait_for_subframe(
        &self,
        rx: &mut tokio::sync::broadcast::Receiver<CdpEvent>,
        frame_id: &str,
        main_frame_id: &str,
    ) -> bool {
        let sid = self.session_id.as_str();
        match tokio::time::timeout(
            SUBFRAME_SETTLE_TIMEOUT,
            watch_subframe(rx, sid, frame_id, main_frame_id, false),
        )
        .await
        {
            Ok(Some(SubframeWatch::MainNavigation)) => return true,
            Ok(None) => return false,
            Ok(Some(SubframeWatch::SubframeDone)) | Err(_) => {}
        }
        matches!(
            tokio::time::timeout(
                SUBFRAME_MAIN_NAV_GRACE,
                watch_subframe(rx, sid, frame_id, main_frame_id, true),
            )
            .await,
            Ok(Some(SubframeWatch::MainNavigation))
        )
    }

    /// Brief DOM grace period plus two paint frames, so CSS-transition-driven
    /// popups have a final layout before the next snapshot/click. Bounded so a
    /// page that never paints can't hang.
    async fn dom_grace(&self) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.evaluate(
                "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))",
            ),
        )
        .await;
    }

    /// Click an element inside an iframe with trusted browser-generated pointer
    /// input. `frame_selector` may chain multiple
    /// CSS selectors with `>>` to descend through nested iframes (e.g.
    /// `"iframe.wrapper >> iframe.popup"`). Each frame is entered through an
    /// isolated CDP execution context, including OOPIF targets. The final CSS
    /// selector is queried against the document and every CDP-exposed shadow
    /// root, so open and closed shadow trees are supported. The resolved box is
    /// translated into top-level viewport coordinates before trusted input is
    /// dispatched.
    pub async fn iframe_click(&self, frame_selector: &str, selector: &str) -> Result<()> {
        let chain = require_frame_chain(frame_selector)?;
        let target = self.iframe_pointer_target(&chain, selector).await?;
        if target.session_id == self.session_id {
            self.trusted_click_at(target.backend, target.root_point.0, target.root_point.1)
                .await
        } else {
            self.trusted_frame_click_at(
                &target.session_id,
                target.backend,
                target.root_point,
                target.frame_point,
            )
            .await
        }
    }

    /// Hover an element inside an iframe with trusted browser-generated pointer
    /// input. Selector resolution pierces open and closed shadow roots through
    /// CDP, matching [`iframe_click`](Self::iframe_click).
    pub async fn iframe_hover(&self, frame_selector: &str, selector: &str) -> Result<()> {
        let chain = require_frame_chain(frame_selector)?;
        let target = self.iframe_pointer_target(&chain, selector).await?;
        self.trusted_frame_hover_at(&target.session_id, target.root_point, target.frame_point)
            .await
    }

    async fn iframe_pointer_target(
        &self,
        chain: &[&str],
        selector: &str,
    ) -> Result<FramePointerTarget> {
        // A target scroll can move an ancestor browsing context. Resolve and
        // scroll once, then repeat the full chain before using coordinates.
        let (context, _) = self.resolve_frame_chain_for_pointer(chain).await?;
        self.frame_selector_point(&context, selector).await?;
        let (context, root_offset) = self.resolve_frame_chain_for_pointer(chain).await?;
        let (frame_point, half_size, backend) =
            self.frame_selector_point(&context, selector).await?;
        let frame_point = (
            frame_point.0 + centered_offset(half_size.0),
            frame_point.1 + centered_offset(half_size.1),
        );
        Ok(FramePointerTarget {
            session_id: context.session_id,
            root_point: (root_offset.0 + frame_point.0, root_offset.1 + frame_point.1),
            frame_point,
            backend,
        })
    }

    async fn resolve_frame_chain_for_pointer(
        &self,
        chain: &[&str],
    ) -> Result<(FrameExecutionContext, (f64, f64))> {
        self.enter_frame_chain(chain, true).await
    }

    /// Walk `chain` hop by hop, entering each iframe through a fresh isolated
    /// execution context created *inside* that frame (OOPIF targets are
    /// attached on demand), and return the innermost frame's context. Every
    /// hop goes through CDP rather than `contentDocument`, so the innermost
    /// frame always has its own context/session in which shadow-piercing
    /// selector resolution (`backend_for_piercing_selector`) can run.
    ///
    /// With `measure`, each iframe is scrolled into view and its viewport
    /// offset accumulated into the returned top-level offset (pointer input
    /// needs it). Without it, no scrolling happens and the offset is `(0, 0)`.
    async fn enter_frame_chain(
        &self,
        chain: &[&str],
        measure: bool,
    ) -> Result<(FrameExecutionContext, (f64, f64))> {
        let mut context: Option<FrameExecutionContext> = None;
        let mut root_offset = (0.0, 0.0);
        for selector in chain {
            let js = build_frame_element_js(&[selector], 0);
            let remote = self.eval_remote(&js, context.as_ref()).await?;
            let result = remote
                .get("result")
                .ok_or_else(|| BrowserError::Protocol("iframe query returned no result".into()))?;
            let object_id = result
                .get("objectId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    BrowserError::Protocol(format!(
                        "iframe element `{selector}` did not return a remote object"
                    ))
                })?;
            let session_id = context
                .as_ref()
                .map(|value| value.session_id.as_str())
                .unwrap_or(&self.session_id);
            // Scroll and rect-read used to happen in one JS callback via
            // Element.scrollIntoView(), whose default `behavior: 'auto'`
            // follows the page's CSS `scroll-behavior`. On a page/container
            // with `scroll-behavior: smooth` that scroll animates for
            // 150-400ms+, so a getBoundingClientRect() taken in the same
            // callback could land mid-scroll. CDP's DOM.scrollIntoViewIfNeeded
            // is implemented with an always-instant scroll (Blink forces
            // ScrollBehavior::kInstant regardless of the page's CSS), so
            // doing the scroll through it first and only then reading the
            // rect avoids the race entirely.
            // Best-effort, matching `scroll_into_view()`'s own handling: an
            // element that's already visible or that CDP can't scroll (e.g.
            // `position: fixed` edge cases) shouldn't fail iframe pointer
            // resolution outright.
            let rect = if measure {
                let _ = self
                    .client
                    .send_on(
                        session_id,
                        "DOM.scrollIntoViewIfNeeded",
                        json!({ "objectId": object_id }),
                    )
                    .await;
                Some(
                    self.client
                        .send_on(
                            session_id,
                            "Runtime.callFunctionOn",
                            json!({
                                "objectId": object_id,
                                "functionDeclaration": "function() { const r=this.getBoundingClientRect(); return {x:r.left+(this.clientLeft||0),y:r.top+(this.clientTop||0)}; }",
                                "returnByValue": true,
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            let desc = self
                .client
                .send_on(
                    session_id,
                    "DOM.describeNode",
                    json!({ "objectId": object_id }),
                )
                .await;
            let frame_id = desc
                .as_ref()
                .ok()
                .and_then(|desc| desc.pointer("/node/frameId"))
                .and_then(Value::as_str)
                .map(String::from);
            // Compatibility fallback for frames whose owner element does not
            // report a frameId: match the iframe's name/src against the frame
            // tree (ambiguous matches are rejected by `resolve_frame_id`).
            let hint = if frame_id.is_none() {
                self.client
                    .send_on(
                        session_id,
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": object_id,
                            "functionDeclaration": "function() { return { src: this.src || this.getAttribute('src') || '', name: this.name || this.getAttribute('name') || '' }; }",
                            "returnByValue": true,
                        }),
                    )
                    .await
                    .ok()
                    .and_then(|res| res.pointer("/result/value").cloned())
            } else {
                None
            };
            let _ = self
                .client
                .send_on(
                    session_id,
                    "Runtime.releaseObject",
                    json!({ "objectId": object_id }),
                )
                .await;
            if let Some(rect) = rect {
                let rect = rect?;
                let rect = rect.pointer("/result/value").ok_or_else(|| {
                    BrowserError::Protocol(format!("iframe `{selector}` has no viewport box"))
                })?;
                root_offset.0 += rect.get("x").and_then(Value::as_f64).ok_or_else(|| {
                    BrowserError::Protocol(format!("iframe `{selector}` has no viewport x"))
                })?;
                root_offset.1 += rect.get("y").and_then(Value::as_f64).ok_or_else(|| {
                    BrowserError::Protocol(format!("iframe `{selector}` has no viewport y"))
                })?;
            }
            let frame_id = match frame_id {
                Some(frame_id) => frame_id,
                None => {
                    let field = |key: &str| {
                        hint.as_ref()
                            .and_then(|hint| hint.get(key))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    let (name, src) = (field("name"), field("src"));
                    let node_err = match desc {
                        Ok(_) => "DOM.describeNode returned no frameId".to_string(),
                        Err(err) => err.to_string(),
                    };
                    if name.is_empty() && src.is_empty() {
                        return Err(BrowserError::Protocol(format!(
                            "iframe element `{selector}` has no CDP frame id ({node_err}) \
                             and no name/src fallback"
                        )));
                    }
                    self.frame_id_by_hint(&name, &src)
                        .await
                        .map_err(|hint_err| {
                            BrowserError::Protocol(format!(
                                "iframe element `{selector}` has no CDP frame id ({node_err}); \
                             frame-tree hint lookup also failed (name={name:?}, src={src:?}): \
                             {hint_err}"
                            ))
                        })?
                }
            };
            context = Some(
                self.create_isolated_world_for_frame(&frame_id, session_id)
                    .await?,
            );
        }
        context
            .map(|value| (value, root_offset))
            .ok_or_else(|| BrowserError::Protocol("iframe chain is empty".into()))
    }

    async fn frame_selector_point(
        &self,
        context: &FrameExecutionContext,
        selector: &str,
    ) -> Result<((f64, f64), (f64, f64), i64)> {
        let backend = self
            .backend_for_piercing_selector(context, selector)
            .await?
            .ok_or_else(|| BrowserError::Protocol(format!("element not found: {selector}")))?;
        self.client
            .send_on(
                &context.session_id,
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend }),
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(rand_u64(30, 80))).await;
        let resolved = self
            .client
            .send_on(
                &context.session_id,
                "DOM.resolveNode",
                json!({
                    "backendNodeId": backend,
                    "executionContextId": context.context_id,
                }),
            )
            .await?;
        let object_id = resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("iframe target did not resolve".into()))?;
        let rect = self
            .client
            .send_on(
                &context.session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function() { const r=this.getBoundingClientRect(); return {x:r.left+r.width/2,y:r.top+r.height/2,halfWidth:r.width/2,halfHeight:r.height/2}; }",
                    "returnByValue": true,
                }),
            )
            .await;
        let _ = self
            .client
            .send_on(
                &context.session_id,
                "Runtime.releaseObject",
                json!({ "objectId": object_id }),
            )
            .await;
        let rect = rect?
            .pointer("/result/value")
            .cloned()
            .ok_or_else(|| BrowserError::Protocol("iframe target has no viewport box".into()))?;
        let width = rect.get("halfWidth").and_then(Value::as_f64).unwrap_or(0.0);
        let height = rect
            .get("halfHeight")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if width <= 0.0 || height <= 0.0 {
            return Err(BrowserError::Protocol(
                "iframe target has no visible box".into(),
            ));
        }
        Ok((
            (
                rect.get("x").and_then(Value::as_f64).ok_or_else(|| {
                    BrowserError::Protocol("iframe target has no viewport x".into())
                })?,
                rect.get("y").and_then(Value::as_f64).ok_or_else(|| {
                    BrowserError::Protocol("iframe target has no viewport y".into())
                })?,
            ),
            (width, height),
            backend,
        ))
    }

    async fn backend_for_piercing_selector(
        &self,
        context: &FrameExecutionContext,
        selector: &str,
    ) -> Result<Option<i64>> {
        // Populate frontend node ids, then describe this frame's exact document
        // with `pierce` so closed shadow roots are represented as query roots.
        self.client
            .send_on(
                &context.session_id,
                "DOM.getDocument",
                json!({ "depth": 0, "pierce": true }),
            )
            .await?;
        let remote = self.eval_remote("document", Some(context)).await?;
        let object_id = remote
            .pointer("/result/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("frame document did not resolve".into()))?;
        let described = self
            .client
            .send_on(
                &context.session_id,
                "DOM.describeNode",
                json!({ "objectId": object_id, "depth": -1, "pierce": true }),
            )
            .await;
        let _ = self
            .client
            .send_on(
                &context.session_id,
                "Runtime.releaseObject",
                json!({ "objectId": object_id }),
            )
            .await;
        let described = described?;
        let root = described
            .get("node")
            .ok_or_else(|| BrowserError::Protocol("frame document has no DOM node".into()))?;
        let mut root_backends = Vec::new();
        collect_piercing_query_roots(root, true, &mut root_backends);
        let pushed = self
            .client
            .send_on(
                &context.session_id,
                "DOM.pushNodesByBackendIdsToFrontend",
                json!({ "backendNodeIds": root_backends }),
            )
            .await?;
        let roots = pushed
            .get("nodeIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .filter(|node_id| *node_id != 0);
        for node_id in roots {
            let result = self
                .client
                .send_on(
                    &context.session_id,
                    "DOM.querySelector",
                    json!({ "nodeId": node_id, "selector": selector }),
                )
                .await
                .map_err(|error| {
                    BrowserError::Protocol(format!(
                        "failed to query iframe DOM root {node_id} for {selector:?}: {error}"
                    ))
                })?;
            let Some(node_id) = result
                .get("nodeId")
                .and_then(Value::as_i64)
                .filter(|value| *value != 0)
            else {
                continue;
            };
            let node = self
                .client
                .send_on(
                    &context.session_id,
                    "DOM.describeNode",
                    json!({ "nodeId": node_id }),
                )
                .await?;
            return Ok(node.pointer("/node/backendNodeId").and_then(Value::as_i64));
        }
        Ok(None)
    }

    /// Focus an input inside a same-origin, cross-origin, or OOPIF iframe and
    /// type through CDP's Input domain. Controlled inputs receive the
    /// browser-generated keyboard/input event sequence.
    pub async fn iframe_type_text_cancellable(
        &self,
        frame_selector: &str,
        selector: &str,
        text: &str,
        clear: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let chain = require_frame_chain(frame_selector)?;
        let (_, session_id) = self
            .act_on_iframe_element(&chain, selector, &FrameAction::Focus { clear })
            .await?;
        self.dispatch_text_cancellable(&session_id, text, clear, cancel)
            .await
    }

    /// Read an element's `outerHTML` (`ReadMode::Html`) or rendered text
    /// (`ReadMode::Text`) from inside an iframe. `frame_selector` may be a
    /// single CSS selector or a `>>`-separated chain for nested iframes, and
    /// `selector` targets the element inside the innermost one (pass `"html"`
    /// to read the whole frame document). Same-origin and cross-origin
    /// frames are both supported, and `selector` pierces open and closed
    /// shadow roots — the same resolution path as `iframe_click`.
    pub async fn iframe_read(
        &self,
        frame_selector: &str,
        selector: &str,
        mode: ReadMode,
    ) -> Result<String> {
        let chain = require_frame_chain(frame_selector)?;
        let (value, _) = self
            .act_on_iframe_element(&chain, selector, &FrameAction::Read(mode))
            .await?;
        Ok(value.as_str().unwrap_or("").to_string())
    }

    /// Set files on a file `<input>` inside a same-origin, cross-origin, or
    /// OOPIF iframe. `frame_selector` may chain multiple CSS selectors with
    /// `>>` to descend through nested iframes, matching `iframe_click`. The
    /// target `<input type="file">` is resolved with the same shadow-piercing
    /// CDP DOM walk used by `iframe_click`/`iframe_type`/`iframe_read`, so
    /// inputs hidden behind open or closed shadow roots are supported too.
    /// Unlike `upload_files`, `DOM.setFileInputFiles` is sent on the
    /// innermost frame's own CDP session (not the top-level `self.session_id`)
    /// — required for cross-origin/OOPIF frames, where the input's backend
    /// node id only resolves against its owning frame's session.
    pub async fn iframe_upload_files(
        &self,
        frame_selector: &str,
        selector: &str,
        paths: &[String],
    ) -> Result<()> {
        let chain = require_frame_chain(frame_selector)?;
        let (context, _offset) = self.enter_frame_chain(&chain, false).await?;
        let backend = self
            .backend_for_piercing_selector(&context, selector)
            .await?
            .ok_or_else(|| {
                BrowserError::Protocol(format!(
                    "no element matches selector {selector:?} inside iframe"
                ))
            })?;
        self.client
            .send_on(
                &context.session_id,
                "DOM.setFileInputFiles",
                json!({ "files": paths, "backendNodeId": backend }),
            )
            .await?;
        Ok(())
    }

    /// Descend through `chain` (see `enter_frame_chain`), resolve `selector`
    /// in the innermost frame with the same shadow-piercing CDP DOM walk used
    /// by `iframe_click`/`iframe_hover`, and perform `action` on the resolved
    /// element through `Runtime.callFunctionOn` in that frame's isolated
    /// world. Returns the call's by-value result together with the CDP
    /// session owning the innermost frame — keyboard input must be dispatched
    /// on that session when Site Isolation places the frame in an OOPIF.
    async fn act_on_iframe_element(
        &self,
        chain: &[&str],
        selector: &str,
        action: &FrameAction,
    ) -> Result<(Value, String)> {
        let (context, _) = self.enter_frame_chain(chain, false).await?;
        let backend = self
            .backend_for_piercing_selector(&context, selector)
            .await?
            .ok_or_else(|| BrowserError::Protocol(format!("element not found: {selector}")))?;
        let resolved = self
            .client
            .send_on(
                &context.session_id,
                "DOM.resolveNode",
                json!({
                    "backendNodeId": backend,
                    "executionContextId": context.context_id,
                }),
            )
            .await?;
        let object_id = resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                BrowserError::Protocol(format!("iframe element `{selector}` did not resolve"))
            })?;
        let (function_declaration, arguments) = frame_action_call(action);
        let res = self
            .client
            .send_on(
                &context.session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": function_declaration,
                    "arguments": arguments,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await;
        let _ = self
            .client
            .send_on(
                &context.session_id,
                "Runtime.releaseObject",
                json!({ "objectId": object_id }),
            )
            .await;
        let res = res?;
        if let Some(exc) = res.get("exceptionDetails") {
            return Err(BrowserError::Protocol(format!("JS exception: {exc}")));
        }
        let value = res.pointer("/result/value").cloned().unwrap_or(Value::Null);
        Ok((value, context.session_id))
    }

    /// Find a frame in the CDP frame tree by iframe `name` or `src` hint.
    ///
    /// `name` is matched exactly (CDP's `Frame.name` mirrors the iframe
    /// element's `name` attribute) and is preferred when present. `src`
    /// falls back to an exact match against the frame's resolved `url`
    /// first, then a substring match to tolerate relative-vs-absolute
    /// differences. This is not affected by cross-origin restrictions:
    /// `Page.getFrameTree` enumerates every frame regardless of origin.
    ///
    /// Known limitation: none of these hints are guaranteed unique. If two
    /// sibling iframes share a `name`/`url` (or a redirected/subsequently
    /// navigated frame's committed `url` no longer contains the iframe's
    /// original `src` attribute at all), this can fail to disambiguate or
    /// fail to match. Rather than silently guessing (and risking reading
    /// from or acting on the wrong origin), an ambiguous hint is treated as
    /// an error — see `IframeReadArgs`/tool docs for the `>>` chain
    /// workaround (make the hop more specific, e.g. by nesting further or
    /// giving the iframe a unique `name`/`id`).
    async fn frame_id_by_hint(&self, name: &str, src: &str) -> Result<String> {
        let tree = self
            .client
            .send_on(&self.session_id, "Page.getFrameTree", json!({}))
            .await?;
        let root = tree
            .get("frameTree")
            .ok_or_else(|| BrowserError::Protocol("no frame tree".into()))?;

        let mut frames = Vec::new();
        collect_frames(root, &mut frames);
        resolve_frame_id(&frames, name, src)
    }

    async fn create_world_in_session(&self, session_id: &str, frame_id: &str) -> Result<i64> {
        let world = self
            .client
            .send_on(
                session_id,
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id,
                    "worldName": "ab_cross_frame",
                    "grantUniveralAccess": false,
                }),
            )
            .await?;
        world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                BrowserError::Protocol(
                    "failed to create isolated world for cross-origin frame".into(),
                )
            })
    }

    async fn attach_frame_target(&self, frame_id: &str) -> Result<String> {
        if let Some(session_id) = self.frame_sessions.lock().unwrap().get(frame_id).cloned() {
            return Ok(session_id);
        }

        // For an out-of-process iframe Chromium uses the frame token as the
        // iframe target id. A command scoped to the parent page session cannot
        // address that target's Page/Runtime domains, so attach a flattened
        // child session on the browser connection.
        let attached = self
            .client
            .send(
                "Target.attachToTarget",
                json!({ "targetId": frame_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("no OOPIF sessionId".into()))?
            .to_string();
        self.frame_sessions
            .lock()
            .unwrap()
            .insert(frame_id.to_string(), session_id.clone());
        Ok(session_id)
    }

    /// Create an isolated world for `frame_id`, routing the command to an
    /// OOPIF target session when the parent session does not own that frame.
    async fn create_isolated_world_for_frame(
        &self,
        frame_id: &str,
        parent_session: &str,
    ) -> Result<FrameExecutionContext> {
        match self.create_world_in_session(parent_session, frame_id).await {
            Ok(context_id) => Ok(FrameExecutionContext {
                session_id: parent_session.to_string(),
                context_id,
            }),
            Err(parent_err) => {
                let mut session_id = self.attach_frame_target(frame_id).await.map_err(|err| {
                    BrowserError::Protocol(format!(
                        "frame {frame_id:?} is not owned by parent CDP session: {parent_err}; \
                         attaching its OOPIF target also failed: {err}"
                    ))
                })?;

                let context_id = match self.create_world_in_session(&session_id, frame_id).await {
                    Ok(context_id) => context_id,
                    Err(cached_err) => {
                        // The cached session may have detached after a frame
                        // navigation. Drop it and attach a fresh target session.
                        self.frame_sessions.lock().unwrap().remove(frame_id);
                        session_id = self.attach_frame_target(frame_id).await?;
                        self.create_world_in_session(&session_id, frame_id)
                            .await
                            .map_err(|fresh_err| {
                                BrowserError::Protocol(format!(
                                    "failed to create an isolated world for OOPIF frame \
                                     {frame_id:?}; parent session: {parent_err}; cached child \
                                     session: {cached_err}; fresh child session: {fresh_err}"
                                ))
                            })?
                    }
                };
                Ok(FrameExecutionContext {
                    session_id,
                    context_id,
                })
            }
        }
    }

    /// Like `evaluate_main`, but evaluated in an optional frame context and with
    /// `returnByValue: false` so the result may include `objectId`
    /// references for non-primitive values (e.g. DOM elements).
    /// Used by `enter_frame_chain` to resolve an iframe element to its
    /// CDP frame id via `DOM.describeNode`.
    async fn eval_remote(
        &self,
        expression: &str,
        context: Option<&FrameExecutionContext>,
    ) -> Result<Value> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": false,
            "awaitPromise": true,
        });
        if let Some(ctx) = context {
            params["contextId"] = json!(ctx.context_id);
        }
        let session_id = context
            .map(|ctx| ctx.session_id.as_str())
            .unwrap_or(&self.session_id);
        let res = self
            .client
            .send_on(session_id, "Runtime.evaluate", params)
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            return Err(BrowserError::Protocol(format!("JS exception: {exc}")));
        }
        Ok(res)
    }

    /// Start capturing console messages. Enables the Runtime domain (a stealth
    /// tell), so this is opt-in. Captures messages from now on.
    pub async fn enable_console_log(&self) -> Result<ConsoleLog> {
        self.client
            .send_on(&self.session_id, "Runtime.enable", json!({}))
            .await?;
        let log = ConsoleLog::default();
        let mut rx = self.client.events();
        let sid = self.session_id.clone();
        let l = log.clone();
        let cancel = self.lifecycle.cancel.clone();
        tokio::spawn(async move {
            while let Some(ev) = next_event(&mut rx, &cancel).await {
                if ev.session_id.as_deref() != Some(&sid) {
                    continue;
                }
                match ev.method.as_str() {
                    "Runtime.consoleAPICalled" => {
                        let kind = ev
                            .params
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("log");
                        let args: Vec<String> = ev
                            .params
                            .get("args")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .map(|x| {
                                        x.get("value")
                                            .map(|v| v.to_string())
                                            .or_else(|| {
                                                x.get("description")
                                                    .and_then(Value::as_str)
                                                    .map(String::from)
                                            })
                                            .unwrap_or_default()
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        push_capped(
                            &mut l.lines.lock().unwrap(),
                            format!("[{kind}] {}", args.join(" ")),
                        );
                    }
                    "Runtime.exceptionThrown" => {
                        let txt = ev
                            .params
                            .get("exceptionDetails")
                            .and_then(|e| e.get("exception"))
                            .and_then(|e| e.get("description").or_else(|| e.get("value")))
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "exception".into());
                        push_capped(&mut l.lines.lock().unwrap(), format!("[error] {txt}"));
                    }
                    _ => {}
                }
            }
        });
        Ok(log)
    }

    /// Focus an element by backend node id.
    pub async fn focus(&self, backend: i64) -> Result<()> {
        self.scroll_into_view(backend).await;
        self.client
            .send_on(
                &self.session_id,
                "DOM.focus",
                json!({ "backendNodeId": backend }),
            )
            .await?;
        Ok(())
    }

    /// Press a single named key (e.g. "Enter", "Tab", "Escape").
    pub async fn press(&self, key: &str) -> Result<()> {
        self.press_key_on(&self.session_id, key).await
    }

    async fn press_key_on(&self, session_id: &str, key: &str) -> Result<()> {
        if let Some(combo) = parse_key_combo(key)? {
            return self.dispatch_key_combo(session_id, combo).await;
        }
        self.reject_if_key_would_open_focused_select_popup(key)
            .await?;

        let (event_key, code, vk) = key_definition(key);
        // Printable single characters need `text`/`unmodifiedText` or Chromium
        // never synthesizes a character insertion (no beforeinput/input
        // fires) — control keys like Enter/Tab/Escape don't need it since
        // consumers (e.g. xterm.js) branch on `code`/`key` for those instead.
        let is_printable = event_key.chars().count() == 1;
        let mut key_down_payload = json!({
            "type": "keyDown",
            "key": event_key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if is_printable {
            key_down_payload["text"] = json!(event_key);
            key_down_payload["unmodifiedText"] = json!(event_key);
        }
        self.client
            .send_on(session_id, "Input.dispatchKeyEvent", key_down_payload)
            .await?;
        tokio::time::sleep(Duration::from_millis(sample_lognormal_ms(
            48.0, 0.35, 15, 150,
        )))
        .await;
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": event_key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                }),
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(sample_lognormal_ms(
            82.0, 0.32, 25, 240,
        )))
        .await;
        Ok(())
    }

    /// On macOS, Space/Enter and the arrow/paging/Home/End keys are native
    /// "open the dropdown" activation keys for a focused, popup-capable
    /// `<select>` — the same `NSPopUpButton` hang risk as a mouse click (see
    /// `pointer::reject_if_native_select_popup`), just reached through the
    /// keyboard. Keyboard events don't carry a target coordinate to
    /// hit-test, so this reads `document.activeElement` in an isolated
    /// world instead (no `main_world`/`Runtime.enable` needed).
    ///
    /// Only checks the top-level page's focus (`self.session_id`); a
    /// same-session `browser_press_key`/`browser_type` call into an
    /// out-of-process iframe still bypasses this — see the v0.3.1 changelog
    /// note.
    async fn reject_if_key_would_open_focused_select_popup(&self, key: &str) -> Result<()> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        const ACTIVATION_KEYS: &[&str] = &[
            " ",
            "Space",
            "Enter",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "PageUp",
            "PageDown",
            "Home",
            "End",
        ];
        if !ACTIVATION_KEYS.contains(&key) {
            return Ok(());
        }
        let focused = self
            .evaluate(
                "(() => { const el = document.activeElement; if (!el) return null; \
                 return { tag: el.tagName, multiple: !!el.multiple, \
                 size: el.size || 1, disabled: !!el.disabled }; })()",
            )
            .await
            .map_err(|error| {
                BrowserError::Protocol(format!(
                    "cannot verify the focused element is safe on macOS before \
                     sending {key:?}; refusing rather than risking a \
                     native-popup hang: {error}"
                ))
            })?;
        let is_select = focused
            .get("tag")
            .and_then(Value::as_str)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("select"));
        if !is_select {
            return Ok(());
        }
        let is_multiple = focused
            .get("multiple")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let size = focused.get("size").and_then(Value::as_i64).unwrap_or(1);
        let is_disabled = focused
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if pointer::select_is_popup_capable(is_multiple, size, is_disabled) {
            return Err(BrowserError::Protocol(format!(
                "sending {key:?} to a focused native single-option <select> \
                 on macOS can open an OS-level popup menu that blocks CDP \
                 for minutes; use browser_select_option (trusted \
                 type-ahead) instead"
            )));
        }
        Ok(())
    }

    async fn dispatch_key_combo(&self, session_id: &str, combo: KeyCombo<'_>) -> Result<()> {
        let mut modifiers = 0;
        for modifier in &combo.modifiers {
            modifiers |= modifier.mask();
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "rawKeyDown",
                        "key": modifier.key(),
                        "code": modifier.code(),
                        "windowsVirtualKeyCode": modifier.windows_vk(),
                        "modifiers": modifiers,
                    }),
                )
                .await?;
        }

        let (event_key, code, vk) = key_definition(combo.key);
        // CDP key events bypass Chrome's native UI accelerator routing. Attach
        // the matching editor command so Copy/Paste reaches the OS clipboard.
        let commands = shortcut_command(&combo.modifiers, combo.key)
            .into_iter()
            .collect::<Vec<_>>();
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": event_key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                    "commands": commands,
                }),
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(sample_lognormal_ms(
            48.0, 0.35, 15, 150,
        )))
        .await;
        self.client
            .send_on(
                session_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": event_key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )
            .await?;

        for modifier in combo.modifiers.iter().rev() {
            modifiers &= !modifier.mask();
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyUp",
                        "key": modifier.key(),
                        "code": modifier.code(),
                        "windowsVirtualKeyCode": modifier.windows_vk(),
                        "modifiers": modifiers,
                    }),
                )
                .await?;
        }
        tokio::time::sleep(Duration::from_millis(sample_lognormal_ms(
            82.0, 0.32, 25, 240,
        )))
        .await;
        Ok(())
    }

    async fn type_select_search_on(&self, session_id: &str, label: &str) -> Result<()> {
        for ch in label.to_lowercase().chars() {
            let key = ch.to_string();
            let (code, vk) = type_ahead_key(ch);
            let modifiers = if needs_shift(ch) { 8 } else { 0 };
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyDown",
                        "text": key,
                        "key": key,
                        "unmodifiedText": key,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers,
                    }),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(rand_u64(25, 85))).await;
            self.client
                .send_on(
                    session_id,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk, "modifiers": modifiers }),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(rand_u64(35, 120))).await;
        }
        Ok(())
    }
}

/// More navigation / interaction primitives (parity with mature drivers).
impl Page {
    /// Select one enabled option using trusted browser-generated keyboard input.
    pub async fn select_option(&self, backend: i64, value: &str) -> Result<()> {
        self.scroll_into_view(backend).await;
        let frame_id = self.main_frame_id().await?;
        let context_id = self
            .create_world_in_session(&self.session_id, &frame_id)
            .await?;
        let obj = self
            .resolve_object_in_context(backend, context_id)
            .await?
            .ok_or_else(|| BrowserError::Protocol("cannot resolve element".into()))?;
        let result = async {
            let inspected = self
                .client
                .send_on(
                    &self.session_id,
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": obj,
                        "arguments": [{ "value": value }],
                        "functionDeclaration": "function(v){if(this.tagName!=='SELECT')return{error:'target is not a select'};if(this.disabled)return{error:'select is disabled'};if(this.multiple)return{error:'multiple select is not supported by trusted single-option input'};const enabled=Array.from(this.options).filter(o=>!o.disabled&&!(o.parentElement&&o.parentElement.tagName==='OPTGROUP'&&o.parentElement.disabled));const target=enabled.find(o=>o.value===v);if(!target)return{error:'enabled option value not found'};return{currentValue:this.value,targetLabel:target.label||target.textContent||''};}",
                        "returnByValue": true,
                    }),
                )
                .await?;
            if let Some(exception) = inspected.get("exceptionDetails") {
                return Err(BrowserError::Protocol(format!(
                    "select inspection failed: {exception}"
                )));
            }
            let metadata = inspected
                .pointer("/result/value")
                .ok_or_else(|| BrowserError::Protocol("select inspection returned no value".into()))?;
            if let Some(error) = metadata.get("error").and_then(Value::as_str) {
                return Err(BrowserError::Protocol(error.into()));
            }
            if metadata.get("currentValue").and_then(Value::as_str) == Some(value) {
                return Ok(());
            }
            let target_label = metadata
                .get("targetLabel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .ok_or_else(|| BrowserError::Protocol("select target label is missing".into()))?;
            if target_label.chars().count() > 200 {
                return Err(BrowserError::Protocol(
                    "select target label is too long for trusted type-ahead".into(),
                ));
            }

            self.client
                .send_on(
                    &self.session_id,
                    "DOM.focus",
                    json!({ "backendNodeId": backend }),
                )
                .await?;
            self.type_select_search_on(&self.session_id, target_label)
                .await?;

            let verified = self
                .client
                .send_on(
                    &self.session_id,
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": obj,
                        "functionDeclaration": "function(){return this.value;}",
                        "returnByValue": true,
                    }),
                )
                .await?;
            let actual = verified.pointer("/result/value").and_then(Value::as_str);
            if actual != Some(value) {
                return Err(BrowserError::Protocol(format!(
                    "trusted select input chose {:?}, expected {value:?}",
                    actual.unwrap_or("")
                )));
            }
            Ok(())
        }
        .await;
        let _ = self
            .client
            .send_on(
                &self.session_id,
                "Runtime.releaseObject",
                json!({ "objectId": obj }),
            )
            .await;
        result
    }

    /// Install a CDP virtual authenticator so WebAuthn / passkey prompts are
    /// handled programmatically instead of blocking on the native OS passkey
    /// dialog (which captures input and stalls automation). With no registered
    /// credential, `navigator.credentials.get()` fails fast, so sites fall back
    /// to another sign-in method (e.g. password) instead of hanging. Returns the
    /// authenticatorId. `transport` is typically "internal" (platform passkey).
    pub async fn webauthn_enable(
        &self,
        transport: &str,
        user_verified: bool,
        resident_key: bool,
    ) -> Result<String> {
        self.client
            .send_on(
                &self.session_id,
                "WebAuthn.enable",
                json!({ "enableUI": false }),
            )
            .await?;
        let res = self
            .client
            .send_on(
                &self.session_id,
                "WebAuthn.addVirtualAuthenticator",
                json!({
                    "options": {
                        "protocol": "ctap2",
                        "transport": transport,
                        "hasResidentKey": resident_key,
                        "hasUserVerification": true,
                        "isUserVerified": user_verified,
                        "automaticPresenceSimulation": true,
                    }
                }),
            )
            .await?;
        Ok(res
            .get("authenticatorId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    /// Remove a previously installed virtual authenticator and disable the
    /// WebAuthn domain, so the page goes back to the native OS passkey
    /// dialog path `webauthn_enable` was bypassing. There is no CDP
    /// "reconfigure in place": the caller must remove the old one before
    /// installing a differently configured one.
    pub async fn webauthn_disable(&self, authenticator_id: &str) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "WebAuthn.removeVirtualAuthenticator",
                json!({ "authenticatorId": authenticator_id }),
            )
            .await?;
        self.client
            .send_on(&self.session_id, "WebAuthn.disable", json!({}))
            .await?;
        Ok(())
    }

    /// Navigate back one entry in the tab's history and wait for load.
    pub async fn go_back(&self) -> Result<()> {
        let hist = self
            .client
            .send_on(&self.session_id, "Page.getNavigationHistory", json!({}))
            .await?;
        let idx = hist
            .get("currentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if idx <= 0 {
            return Ok(());
        }
        let entries = hist.get("entries").and_then(Value::as_array);
        if let Some(entry) = entries.and_then(|e| e.get((idx - 1) as usize)) {
            if let Some(id) = entry.get("id").and_then(Value::as_i64) {
                // Subscribe before navigating so no event is missed. Going back
                // within a single-page app is a same-document navigation that
                // never fires a load event: waiting for one cost 30 s.
                let mut rx = self.client.events();
                self.client
                    .send_on(
                        &self.session_id,
                        "Page.navigateToHistoryEntry",
                        json!({ "entryId": id }),
                    )
                    .await?;
                // Done when: the traversal stayed in the document, the frame
                // stopped loading, or the load event fired. Nothing at all
                // within 1 s: nothing is loading. Once the DOM is ready the
                // load gets at most 5 s more (as in wait_for_load_on).
                let sid = self.session_id.clone();
                let mut deadline = tokio::time::Instant::now() + Duration::from_millis(1_000);
                let mut loading = false;
                let mut dom_ready = false;
                loop {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Ok(ev)) if ev.session_id.as_deref() == Some(&sid) => {
                            match ev.method.as_str() {
                                "Page.navigatedWithinDocument"
                                | "Page.frameStoppedLoading"
                                | "Page.loadEventFired" => break,
                                "Page.frameStartedLoading" | "Page.frameRequestedNavigation"
                                    if !loading =>
                                {
                                    loading = true;
                                    deadline =
                                        tokio::time::Instant::now() + Duration::from_secs(30);
                                }
                                "Page.domContentEventFired" if !dom_ready => {
                                    dom_ready = true;
                                    deadline = deadline
                                        .min(tokio::time::Instant::now() + Duration::from_secs(5));
                                }
                                _ => {}
                            }
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(_)) | Err(_) => break,
                    }
                }
            }
        }
        Ok(())
    }

    /// Poll until `text` appears in the page (or timeout). Returns whether found.
    pub async fn wait_for_text(&self, text: &str, timeout_ms: u64) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let expr = format!(
            "{FRAME_WALK_JS}(d => (d.body ? d.body.innerText : '').includes({}))",
            serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
        );
        loop {
            if self.evaluate(&expr).await?.as_bool().unwrap_or(false) {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Poll until a CSS selector matches (or timeout). Returns whether found.
    pub async fn wait_for_selector(&self, selector: &str, timeout_ms: u64) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let expr = format!(
            "{FRAME_WALK_JS}(d => !!d.querySelector({}))",
            serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into())
        );
        loop {
            if self.evaluate(&expr).await?.as_bool().unwrap_or(false) {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Enable the Network domain and start collecting request/response events
    /// into a `NetworkLog`. Network.enable is not page-observable (unlike
    /// Runtime.enable), so this is safe for stealth.
    pub async fn enable_network_log(&self) -> Result<NetworkLog> {
        self.client
            .send_on(&self.session_id, "Network.enable", json!({}))
            .await?;
        let log = NetworkLog::default();
        let mut rx = self.client.events();
        let sid = self.session_id.clone();
        let l = log.clone();
        let cancel = self.lifecycle.cancel.clone();
        tokio::spawn(async move {
            while let Some(ev) = next_event(&mut rx, &cancel).await {
                if ev.session_id.as_deref() != Some(&sid) {
                    continue;
                }
                let p = &ev.params;
                let rid = p.get("requestId").and_then(Value::as_str);
                match ev.method.as_str() {
                    "Network.requestWillBeSent" => {
                        if let (Some(id), Some(req)) = (rid, p.get("request")) {
                            let entry = NetEntry {
                                url: req
                                    .get("url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                method: req
                                    .get("method")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                resource_type: p
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                status: None,
                                failed: false,
                                status_text: None,
                                mime_type: None,
                                request_headers: headers_from(req.get("headers")),
                                response_headers: Vec::new(),
                                started_at: SystemTime::now(),
                                finished_at: None,
                            };
                            let mut st = l.state.lock().unwrap();
                            push_net_entry(&mut st, id, entry);
                        }
                    }
                    "Network.responseReceived" => {
                        if let Some(id) = rid {
                            let response = p.get("response");
                            let status = response
                                .and_then(|r| r.get("status"))
                                .and_then(Value::as_i64);
                            let status_text = response
                                .and_then(|r| r.get("statusText"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let mime_type = response
                                .and_then(|r| r.get("mimeType"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let response_headers =
                                headers_from(response.and_then(|r| r.get("headers")));
                            let mut st = l.state.lock().unwrap();
                            if let Some(&idx) = st.index.get(id) {
                                if let Some(e) = st.entries.get_mut(idx) {
                                    e.status = status;
                                    e.status_text = status_text;
                                    e.mime_type = mime_type;
                                    e.response_headers = response_headers;
                                }
                            }
                        }
                    }
                    "Network.loadingFinished" => {
                        if let Some(id) = rid {
                            let mut st = l.state.lock().unwrap();
                            if let Some(&idx) = st.index.get(id) {
                                if let Some(e) = st.entries.get_mut(idx) {
                                    e.finished_at = Some(SystemTime::now());
                                }
                            }
                        }
                    }
                    "Network.loadingFailed" => {
                        if let Some(id) = rid {
                            let mut st = l.state.lock().unwrap();
                            if let Some(&idx) = st.index.get(id) {
                                if let Some(e) = st.entries.get_mut(idx) {
                                    e.failed = true;
                                    e.finished_at = Some(SystemTime::now());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(log)
    }

    /// Block requests whose URL matches any of the given wildcard patterns
    /// (e.g. "*.png", "*doubleclick*"). Uses Network.setBlockedURLs.
    pub async fn set_blocked_urls(&self, patterns: &[String]) -> Result<()> {
        self.client
            .send_on(&self.session_id, "Network.enable", json!({}))
            .await?;
        self.client
            .send_on(
                &self.session_id,
                "Network.setBlockedURLs",
                json!({ "urls": patterns }),
            )
            .await?;
        Ok(())
    }

    /// Clear all blocked-URL patterns.
    pub async fn clear_blocked_urls(&self) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "Network.setBlockedURLs",
                json!({ "urls": [] }),
            )
            .await?;
        Ok(())
    }

    /// Toggle offline emulation.
    pub async fn set_offline(&self, offline: bool) -> Result<()> {
        self.client
            .send_on(&self.session_id, "Network.enable", json!({}))
            .await?;
        self.client
            .send_on(
                &self.session_id,
                "Network.emulateNetworkConditions",
                json!({
                    "offline": offline,
                    "latency": 0,
                    "downloadThroughput": -1,
                    "uploadThroughput": -1,
                }),
            )
            .await?;
        Ok(())
    }

    /// Make an HTTP request from the page context (uses the page's cookies/session).
    /// Returns `{ status, ok, body }` (body truncated). Runs in the main world so
    /// same-origin credentials apply.
    pub async fn api_request(
        &self,
        url: &str,
        method: &str,
        headers: &Value,
        body: Option<&str>,
    ) -> Result<Value> {
        let opts = json!({
            "method": method,
            "headers": headers,
            "body": body,
            "credentials": "include",
        });
        let js = format!(
            r#"(async () => {{
              try {{
                const o = {opts};
                if (o.body == null) delete o.body;
                const r = await fetch({url}, o);
                const text = await r.text();
                return JSON.stringify({{ status: r.status, ok: r.ok, body: text.slice(0, 40000) }});
              }} catch (e) {{ return JSON.stringify({{ error: String(e) }}); }}
            }})()"#,
            opts = opts,
            url = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into()),
        );
        self.evaluate_main(&js).await
    }

    /// Set files on a file `<input>` by backend node id.
    pub async fn upload_files(&self, backend: i64, paths: &[String]) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "DOM.setFileInputFiles",
                json!({ "files": paths, "backendNodeId": backend }),
            )
            .await?;
        Ok(())
    }

    /// All cookies (browser-wide), as the CDP cookie array.
    pub async fn cookies(&self) -> Result<Value> {
        let r = self
            .client
            .send_on(&self.session_id, "Network.getAllCookies", json!({}))
            .await?;
        Ok(r.get("cookies").cloned().unwrap_or_else(|| json!([])))
    }

    /// Restore cookies from a CDP cookie array.
    pub async fn set_cookies(&self, cookies: &Value) -> Result<()> {
        self.client
            .send_on(&self.session_id, "Network.enable", json!({}))
            .await?;
        self.client
            .send_on(
                &self.session_id,
                "Network.setCookies",
                json!({ "cookies": cookies }),
            )
            .await?;
        Ok(())
    }

    /// Set a single cookie from a CDP cookie object (name/value + url or domain).
    pub async fn cookie_set(&self, cookie: &Value) -> Result<()> {
        self.client
            .send_on(&self.session_id, "Network.enable", json!({}))
            .await?;
        self.client
            .send_on(&self.session_id, "Network.setCookie", cookie.clone())
            .await?;
        Ok(())
    }

    /// Delete cookies matching name (+ optional domain/path).
    pub async fn cookie_delete(
        &self,
        name: &str,
        domain: Option<&str>,
        path: Option<&str>,
    ) -> Result<()> {
        let mut p = json!({ "name": name });
        if let Some(d) = domain {
            p["domain"] = json!(d);
        }
        if let Some(pp) = path {
            p["path"] = json!(pp);
        }
        self.client
            .send_on(&self.session_id, "Network.deleteCookies", p)
            .await?;
        Ok(())
    }

    /// Clear all browser cookies.
    pub async fn cookie_clear(&self) -> Result<()> {
        self.client
            .send_on(&self.session_id, "Network.clearBrowserCookies", json!({}))
            .await?;
        Ok(())
    }

    // --- Web storage (localStorage / sessionStorage). `kind` is validated by
    // the caller (only "localStorage" | "sessionStorage"), so it's injection-safe.
    pub async fn web_storage_get(&self, kind: &str, key: &str) -> Result<Value> {
        self.evaluate_main(&format!(
            "window.{kind}.getItem({})",
            serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into())
        ))
        .await
    }
    pub async fn web_storage_set(&self, kind: &str, key: &str, value: &str) -> Result<()> {
        self.evaluate_main(&format!(
            "window.{kind}.setItem({},{})",
            serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
        ))
        .await?;
        Ok(())
    }
    pub async fn web_storage_list(&self, kind: &str) -> Result<Value> {
        self.evaluate_main(&format!(
            "JSON.parse(JSON.stringify(Object.fromEntries(Object.entries(window.{kind}))))"
        ))
        .await
    }
    pub async fn web_storage_delete(&self, kind: &str, key: &str) -> Result<()> {
        self.evaluate_main(&format!(
            "window.{kind}.removeItem({})",
            serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into())
        ))
        .await?;
        Ok(())
    }
    pub async fn web_storage_clear(&self, kind: &str) -> Result<()> {
        self.evaluate_main(&format!("window.{kind}.clear()"))
            .await?;
        Ok(())
    }

    /// localStorage of the current origin as a `{ key: value }` object.
    pub async fn local_storage(&self) -> Result<Value> {
        self.evaluate_main(
            "JSON.parse(JSON.stringify(Object.fromEntries(Object.entries(localStorage))))",
        )
        .await
    }

    /// Restore localStorage for the current origin from a `{ key: value }` object.
    pub async fn set_local_storage(&self, data: &Value) -> Result<()> {
        let script = format!(
            "(() => {{ const d = {}; for (const k in d) try {{ localStorage.setItem(k, d[k]); }} catch(_){{}} }})()",
            serde_json::to_string(data).unwrap_or_else(|_| "{}".into())
        );
        self.evaluate_main(&script).await?;
        Ok(())
    }

    /// Render the page to a PDF (bytes). Note: Chrome only supports printToPDF
    /// in headless mode; in headful this returns a protocol error.
    pub async fn pdf(&self) -> Result<Vec<u8>> {
        let res = self
            .client
            .send_on(
                &self.session_id,
                "Page.printToPDF",
                json!({ "printBackground": true }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("no pdf data".into()))?;
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| BrowserError::Protocol(e.to_string()))
    }

    /// Full serialized HTML of the current document.
    pub async fn html(&self) -> Result<String> {
        Ok(mask::mask(
            self.evaluate("document.documentElement.outerHTML")
                .await?
                .as_str()
                .unwrap_or("")
                .to_string(),
        ))
    }

    /// Current document title.
    /// Arm Chrome's download manager to save this page's downloads into
    /// `dir` and start tracking them for `wait_for_download`.
    /// `Browser.setDownloadBehavior` is server-side only, so arming it
    /// carries no page-visible tell. Safe to call again with a new `dir`;
    /// it just re-arms and clears the last tracked download.
    pub async fn arm_downloads(&self, dir: &str) -> Result<()> {
        self.client
            .send(
                "Browser.setDownloadBehavior",
                json!({ "behavior": "allow", "downloadPath": dir, "eventsEnabled": true }),
            )
            .await?;
        let already_watching = {
            let mut st = self.downloads.lock().unwrap();
            let was = st.handler_started;
            st.handler_started = true;
            st.guid = None;
            st.latest = None;
            was
        };
        if already_watching {
            return Ok(());
        }
        let mut rx = self.client.events();
        let state = self.downloads.clone();
        let target_id = self.target_id.clone();
        let cancel = self.lifecycle.cancel.clone();
        tokio::spawn(async move {
            while let Some(ev) = next_event(&mut rx, &cancel).await {
                let p = &ev.params;
                match ev.method.as_str() {
                    // Global stream (no session_id): Browser.downloadWillBegin
                    // does carry frameId, so a download kicked off by another
                    // page sharing this browser is filtered out right here.
                    "Browser.downloadWillBegin" => {
                        if p.get("frameId").and_then(Value::as_str) == Some(target_id.as_str()) {
                            let guid = p
                                .get("guid")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let filename = p
                                .get("suggestedFilename")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let mut st = state.lock().unwrap();
                            st.guid = Some(guid);
                            st.latest = Some(DownloadInfo {
                                suggested_filename: filename,
                                state: "inProgress".to_string(),
                            });
                        }
                    }
                    // downloadProgress carries no frameId, only guid: correlate
                    // against the one downloadWillBegin already matched to us.
                    "Browser.downloadProgress" => {
                        let guid = p.get("guid").and_then(Value::as_str);
                        let new_state = p
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let mut st = state.lock().unwrap();
                        if st.guid.as_deref() == guid {
                            if let Some(info) = st.latest.as_mut() {
                                info.state = new_state;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(())
    }

    /// Wait (bounded by `timeout_ms`) for the download armed by
    /// `arm_downloads` to finish. Returns the last known state (possibly
    /// still "inProgress") on timeout, or `None` if nothing started on
    /// this page's main frame at all.
    pub async fn wait_for_download(&self, timeout_ms: u64) -> Option<DownloadInfo> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            {
                let st = self.downloads.lock().unwrap();
                if let Some(info) = &st.latest {
                    if info.state != "inProgress" {
                        return Some(info.clone());
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let st = self.downloads.lock().unwrap();
                return st.latest.clone();
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Read the real OS clipboard (not the page's `navigator.clipboard`,
    /// which a site can intercept). Same mechanism already used to paste
    /// trusted keyboard shortcuts, so no new CDP domain and nothing
    /// page-visible.
    pub async fn clipboard_read(&self) -> Option<String> {
        read_system_clipboard().await
    }

    /// Write to the real OS clipboard (not the page's `navigator.clipboard`).
    pub async fn clipboard_write(&self, text: &str) -> Result<()> {
        write_system_clipboard(text).await
    }

    /// Override this page's reported geolocation and grant the
    /// `geolocation` permission for its current origin, so
    /// `navigator.geolocation` resolves the override instead of hanging
    /// on an unanswered permission prompt. Both CDP calls are server-side
    /// only: the resulting position/permission state looks exactly like a
    /// real user who granted location access, so this carries no new
    /// page-observable tell beyond the position value itself.
    pub async fn set_geolocation(
        &self,
        latitude: f64,
        longitude: f64,
        accuracy: f64,
    ) -> Result<()> {
        let origin = self.url().await.ok().and_then(|u| {
            url::Url::parse(&u)
                .ok()
                .map(|parsed| parsed.origin().ascii_serialization())
        });
        let mut grant_params = json!({ "permissions": ["geolocation"] });
        if let (Some(origin), Some(obj)) = (origin, grant_params.as_object_mut()) {
            obj.insert("origin".to_string(), Value::String(origin));
        }
        self.client
            .send("Browser.grantPermissions", grant_params)
            .await?;
        self.client
            .send_on(
                &self.session_id,
                "Emulation.setGeolocationOverride",
                json!({ "latitude": latitude, "longitude": longitude, "accuracy": accuracy }),
            )
            .await?;
        Ok(())
    }

    /// Remove a geolocation override installed by `set_geolocation` and
    /// reset granted permissions, restoring native behavior.
    pub async fn clear_geolocation(&self) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "Emulation.clearGeolocationOverride",
                json!({}),
            )
            .await?;
        self.client
            .send("Browser.resetPermissions", json!({}))
            .await?;
        Ok(())
    }

    pub async fn title(&self) -> Result<String> {
        Ok(self
            .evaluate("document.title")
            .await?
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    /// Resize the page's viewport via device-metrics override.
    pub async fn resize(&self, width: u32, height: u32) -> Result<()> {
        self.client
            .send_on(
                &self.session_id,
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                }),
            )
            .await?;
        Ok(())
    }

    /// Start the explicit JavaScript-dialog handler. Idempotent per page.
    ///
    /// Runs the setup in a detached task so a caller's `timeout` around this
    /// call can't cancel it mid-flight and leave `dialog_handler_started`
    /// stuck `true` with no listener ever spawned.
    pub async fn enable_dialog_handler(&self) -> Result<bool> {
        if self.dialog_handler_started.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let sid = self.session_id.clone();
        let client = self.client.clone();
        let policy = self.dialog.clone();
        let cancel = self.lifecycle.cancel.clone();
        let started = self.dialog_handler_started.clone();
        let target_id = self.target_id.clone();
        let dialog_handled_targets = self.lifecycle.dialog_handled_targets.clone();
        let dialog_counted = self.lifecycle.dialog_counted.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Err(error) = client.send_on(&sid, "Page.enable", json!({})).await {
                started.store(false, Ordering::Release);
                let _ = done_tx.send(Err(error));
                return;
            }
            // Let `enable_dialog_guard` know this target now has its own
            // listener, so it skips blind-accepting dialogs here and leaves
            // them to the real policy below. If the page was already dropped
            // (the caller gave up waiting), the listener below exits at once
            // and must not be registered.
            dialog_registry_claim(
                &dialog_handled_targets,
                &target_id,
                &cancel,
                &dialog_counted,
            );
            let _ = done_tx.send(Ok(()));
            let mut rx = client.events();
            while let Some(ev) = next_event(&mut rx, &cancel).await {
                if ev.session_id.as_deref() == Some(&sid)
                    && ev.method == "Page.javascriptDialogOpening"
                {
                    // Snapshot the policy without holding the lock across await.
                    let (accept, text) = {
                        let p = policy.lock().unwrap();
                        (p.0, p.1.clone())
                    };
                    let mut params = json!({ "accept": accept });
                    if let Some(t) = text {
                        params["promptText"] = json!(t);
                    }
                    // A left-open dialog blocks every later CDP call on this
                    // session until it's dismissed (same failure class as
                    // the macOS native-popup hangs elsewhere in this crate),
                    // so retry once instead of silently leaving it open.
                    if let Err(error) = client
                        .send_on(&sid, "Page.handleJavaScriptDialog", params.clone())
                        .await
                    {
                        tracing::warn!(
                            %error,
                            "Page.handleJavaScriptDialog failed; retrying once"
                        );
                        if let Err(error) = client
                            .send_on(&sid, "Page.handleJavaScriptDialog", params)
                            .await
                        {
                            tracing::error!(
                                %error,
                                "Page.handleJavaScriptDialog failed twice; a JS dialog \
                                 may be left open, blocking further CDP calls on this page"
                            );
                        }
                    }
                }
            }
        });
        // The spawned task keeps running even if the caller stops awaiting us.
        match done_rx.await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(error)) => Err(error.into()),
            // The setup task died (panicked) before reporting: no listener.
            Err(_) => {
                self.dialog_handler_started.store(false, Ordering::Release);
                Err(BrowserError::Protocol(
                    "dialog handler setup task ended unexpectedly".into(),
                ))
            }
        }
    }

    /// Set how the next JS dialogs (alert/confirm/prompt/beforeunload) are
    /// handled: accept vs dismiss, plus optional prompt text.
    pub fn set_dialog_policy(&self, accept: bool, prompt_text: Option<String>) {
        *self.dialog.lock().unwrap() = (accept, prompt_text);
    }

    pub fn dialog_handler_enabled(&self) -> bool {
        self.dialog_handler_started.load(Ordering::Acquire)
    }

    /// Draw a highlight box over an element (debug/inspection aid).
    pub async fn highlight(&self, backend: i64) -> Result<()> {
        self.scroll_into_view(backend).await;
        let Some(obj) = self.resolve_object(backend).await? else {
            return Err(BrowserError::Protocol("cannot resolve element".into()));
        };
        self.client
            .send_on(
                &self.session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": obj,
                    "functionDeclaration": r#"function(){
                        const r = this.getBoundingClientRect();
                        let o = document.getElementById('__brs_hl');
                        if (!o) { o = document.createElement('div'); o.id = '__brs_hl'; document.body.appendChild(o); }
                        o.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;box-sizing:border-box;'
                          + 'border:2px solid #ff3b30;background:rgba(255,59,48,0.15);'
                          + `left:${r.left}px;top:${r.top}px;width:${r.width}px;height:${r.height}px`;
                    }"#,
                }),
            )
            .await?;
        Ok(())
    }

    /// Remove the highlight box.
    pub async fn hide_highlight(&self) -> Result<()> {
        self.evaluate("(()=>{ const o=document.getElementById('__brs_hl'); if(o) o.remove(); return true; })()")
            .await?;
        Ok(())
    }

    /// Mock all requests whose URL matches `pattern` (CDP wildcard, e.g.
    /// "*/api/*") with a canned response. Uses the Fetch domain; the intercept
    /// loop is started once and consults the accumulated mock rules.
    pub async fn route_mock(
        &self,
        pattern: &str,
        status: i64,
        body: &str,
        content_type: &str,
    ) -> Result<()> {
        // Register/replace the rule for this pattern.
        let start_loop = {
            let mut st = self.routes.lock().unwrap();
            st.mocks.retain(|m| m.pattern != pattern);
            st.mocks.push(RouteMock {
                pattern: pattern.to_string(),
                status,
                body: body.to_string(),
                content_type: content_type.to_string(),
            });
            let first = !st.loop_started;
            st.loop_started = true;
            first
        };

        // (Re)enable Fetch with the union of all mock patterns.
        let patterns: Vec<Value> = {
            let st = self.routes.lock().unwrap();
            st.mocks
                .iter()
                .map(|m| json!({ "urlPattern": m.pattern }))
                .collect()
        };
        self.client
            .send_on(
                &self.session_id,
                "Fetch.enable",
                json!({ "patterns": patterns }),
            )
            .await?;

        if start_loop {
            let mut rx = self.client.events();
            let sid = self.session_id.clone();
            let client = self.client.clone();
            let routes = self.routes.clone();
            let cancel = self.lifecycle.cancel.clone();
            tokio::spawn(async move {
                use base64::Engine;
                while let Some(ev) = next_event(&mut rx, &cancel).await {
                    if ev.session_id.as_deref() != Some(&sid) || ev.method != "Fetch.requestPaused"
                    {
                        continue;
                    }
                    let request_id = ev
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let url = ev
                        .params
                        .get("request")
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    // Find a matching mock (simple wildcard: '*' = any run).
                    let hit = {
                        let st = routes.lock().unwrap();
                        st.mocks
                            .iter()
                            .find(|m| wildcard_match(&m.pattern, url))
                            .cloned()
                    };
                    match hit {
                        Some(m) => {
                            let b64 =
                                base64::engine::general_purpose::STANDARD.encode(m.body.as_bytes());
                            let _ = client
                                .send_on(
                                    &sid,
                                    "Fetch.fulfillRequest",
                                    json!({
                                        "requestId": request_id,
                                        "responseCode": m.status,
                                        "responseHeaders": [
                                            { "name": "Content-Type", "value": m.content_type },
                                            { "name": "Access-Control-Allow-Origin", "value": "*" }
                                        ],
                                        "body": b64,
                                    }),
                                )
                                .await;
                        }
                        None => {
                            let _ = client
                                .send_on(
                                    &sid,
                                    "Fetch.continueRequest",
                                    json!({ "requestId": request_id }),
                                )
                                .await;
                        }
                    }
                }
            });
        }
        Ok(())
    }

    /// Drop all mock rules and disable request interception.
    pub async fn clear_routes(&self) -> Result<()> {
        {
            let mut st = self.routes.lock().unwrap();
            st.mocks.clear();
        }
        let _ = self
            .client
            .send_on(&self.session_id, "Fetch.disable", json!({}))
            .await;
        Ok(())
    }
}

fn activation_verified(visibility: &str, window_focused: bool) -> bool {
    visibility == "visible" && window_focused
}

/// The user's home directory.
///
/// `HOME` is the POSIX spelling and the only one that used to be consulted.
/// Windows sets `USERPROFILE` instead and leaves `HOME` unset unless a
/// POSIX-ish shell puts it there — so a browser-rs launched straight from a
/// native Windows process (an MCP host, a service) failed to resolve a profile
/// even though the home directory was perfectly well known. `HOME` still wins
/// where it is set, leaving POSIX behaviour untouched.
fn home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    #[cfg(windows)]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    None
}

/// Persistent per-user profile directory (aged profiles look human). Override
/// with `AB_PROFILE`. We deliberately avoid a throwaway temp dir.
fn default_profile_dir() -> Result<PathBuf> {
    let base = std::env::var("AB_PROFILE")
        .ok()
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".browser-rs").join("profile")))
        .ok_or_else(|| BrowserError::Launch("cannot resolve profile dir; set AB_PROFILE".into()))?;
    std::fs::create_dir_all(&base).map_err(|e| BrowserError::Launch(e.to_string()))?;
    Ok(base)
}

/// Cheap non-crypto randomness for input jitter (no extra dependency). Seeded
/// from the clock, xorshift-mixed — plenty for humanizing timings/paths.
fn rand_u64(min: u64, max: u64) -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = n
        .wrapping_mul(2654435761)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 13;
    x ^= x << 7;
    x ^= x >> 17;
    if max <= min {
        min
    } else {
        min + (x % (max - min + 1))
    }
}

/// Random offset in [-spread, +spread].
fn rand_f64(spread: f64) -> f64 {
    let r = rand_u64(0, 10_000) as f64 / 10_000.0; // 0..1
    (r * 2.0 - 1.0) * spread
}

fn sample_normal(mean: f64, std_dev: f64) -> f64 {
    if std_dev <= f64::EPSILON {
        return mean;
    }
    Normal::new(mean, std_dev)
        .map(|distribution| distribution.sample(&mut thread_rng()))
        .unwrap_or(mean)
}

/// Sample a positive multiplicative quantity around `median`.
fn sample_lognormal(median: f64, sigma: f64) -> f64 {
    if median <= 0.0 || sigma <= f64::EPSILON {
        return median.max(0.0);
    }
    LogNormal::new(median.ln(), sigma)
        .map(|distribution| distribution.sample(&mut thread_rng()))
        .unwrap_or(median)
}

fn sample_lognormal_ms(median: f64, sigma: f64, min: u64, max: u64) -> u64 {
    sample_lognormal(median, sigma)
        .round()
        .clamp(min as f64, max as f64) as u64
}

/// Shannon-form Fitts law for aimed movement. Target width prevents equal-
/// distance moves toward large and tiny controls from sharing one duration.
fn fitts_duration_ms(distance: f64, target_width: f64) -> f64 {
    const INTERCEPT_MS: f64 = 80.0;
    const SLOPE_MS_PER_BIT: f64 = 110.0;
    let index_of_difficulty = fitts_index_of_difficulty(distance, target_width);
    INTERCEPT_MS + SLOPE_MS_PER_BIT * index_of_difficulty
}

fn fitts_index_of_difficulty(distance: f64, target_width: f64) -> f64 {
    (distance.max(0.0) / target_width.max(1.0) + 1.0).log2()
}

fn movement_step_count(duration_ms: f64, cadence_hz: f64) -> usize {
    ((duration_ms.max(0.0) * cadence_hz.max(1.0) / 1_000.0).round() as usize).clamp(6, 96)
}

fn drag_step_probability(index_of_difficulty: f64) -> f64 {
    1.0 / (1.0 + (-((index_of_difficulty - 3.0) / 1.2)).exp())
}

fn drag_step_count(index_of_difficulty: f64) -> usize {
    let probability = drag_step_probability(index_of_difficulty).clamp(0.0, 1.0);
    let extra = Binomial::new(8, probability)
        .map(|distribution| distribution.sample(&mut thread_rng()) as usize)
        .unwrap_or(0);
    4 + extra
}

/// Minimum-jerk progress has zero velocity and acceleration at both endpoints.
fn minimum_jerk(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    10.0 * u.powi(3) - 15.0 * u.powi(4) + 6.0 * u.powi(5)
}

/// Native key code for a standalone modifier key event (Shift, Control, Alt,
/// Meta).
///
/// On macOS Chrome reads `nativeVirtualKeyCode` as an AppKit key code and
/// routes unhandled key-downs through the application menu's key
/// equivalents. A modifier-only key-down carrying any non-zero native code
/// (the Windows VK 16, or even the AppKit Shift code 56) is matched against
/// the menu and opens `chrome://settings/help`, stealing focus from the page
/// mid-typing whenever a shifted character (uppercase, `@`, ...) is typed.
/// Real AppKit modifier presses arrive as `flagsChanged`, never as key-downs,
/// so 0 is the faithful value there. Pages never observe this field.
fn modifier_native_key_code(windows_vk: u32) -> u32 {
    if cfg!(target_os = "macos") {
        0
    } else {
        windows_vk
    }
}

/// Whether producing this character on a US keyboard requires the Shift key
/// (uppercase letters and the shifted symbol row). Typing e.g. '@' without a
/// modifier is physically impossible for a human — a behavioral tell.
fn needs_shift(ch: char) -> bool {
    ch.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(ch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyModifier {
    Alt,
    Control,
    Meta,
    Shift,
}

impl KeyModifier {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "Alt" | "Option" => Some(Self::Alt),
            "Control" | "Ctrl" => Some(Self::Control),
            "Meta" | "Cmd" | "Command" => Some(Self::Meta),
            "Shift" => Some(Self::Shift),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Alt => "Alt",
            Self::Control => "Control",
            Self::Meta => "Meta",
            Self::Shift => "Shift",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Alt => "AltLeft",
            Self::Control => "ControlLeft",
            Self::Meta => "MetaLeft",
            Self::Shift => "ShiftLeft",
        }
    }

    fn windows_vk(self) -> u32 {
        match self {
            Self::Alt => 18,
            Self::Control => 17,
            Self::Meta => 91,
            Self::Shift => 16,
        }
    }

    fn mask(self) -> u32 {
        match self {
            Self::Alt => 1,
            Self::Control => 2,
            Self::Meta => 4,
            Self::Shift => 8,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct KeyCombo<'a> {
    modifiers: Vec<KeyModifier>,
    key: &'a str,
}

fn parse_key_combo(key: &str) -> Result<Option<KeyCombo<'_>>> {
    if !key.contains('+') {
        return Ok(None);
    }

    let mut parts = key.split('+').collect::<Vec<_>>();
    let event_key = parts
        .pop()
        .filter(|part| !part.is_empty())
        .ok_or_else(|| BrowserError::Protocol(format!("invalid key combo: {key}")))?;
    let mut modifiers = Vec::with_capacity(parts.len());
    for part in parts {
        let modifier = KeyModifier::parse(part)
            .ok_or_else(|| BrowserError::Protocol(format!("unknown key modifier: {part}")))?;
        if modifiers.contains(&modifier) {
            return Err(BrowserError::Protocol(format!(
                "duplicate key modifier: {part}"
            )));
        }
        modifiers.push(modifier);
    }
    if modifiers.is_empty() {
        return Err(BrowserError::Protocol(format!("invalid key combo: {key}")));
    }
    Ok(Some(KeyCombo {
        modifiers,
        key: event_key,
    }))
}

fn key_definition(key: &str) -> (&str, &'static str, u32) {
    match key {
        "Enter" => (key, "Enter", 13),
        "Tab" => (key, "Tab", 9),
        "Escape" => (key, "Escape", 27),
        "Backspace" => (key, "Backspace", 8),
        "Delete" => (key, "Delete", 46),
        "ArrowDown" => (key, "ArrowDown", 40),
        "ArrowUp" => (key, "ArrowUp", 38),
        "ArrowLeft" => (key, "ArrowLeft", 37),
        "ArrowRight" => (key, "ArrowRight", 39),
        "Home" => (key, "Home", 36),
        "End" => (key, "End", 35),
        _ if key.chars().count() == 1 => {
            let (code, vk) = us_qwerty_key(key.chars().next().expect("one character checked"));
            (key, code, vk)
        }
        _ => (key, "", 0),
    }
}

fn shortcut_command(modifiers: &[KeyModifier], key: &str) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    let primary = KeyModifier::Meta;
    #[cfg(not(target_os = "macos"))]
    let primary = KeyModifier::Control;

    if modifiers != [primary] {
        return None;
    }
    match key.to_ascii_lowercase().as_str() {
        "a" => Some("SelectAll"),
        "c" => Some("Copy"),
        "v" => Some("Paste"),
        "x" => Some("Cut"),
        _ => None,
    }
}

fn us_qwerty_key(ch: char) -> (&'static str, u32) {
    match ch {
        'a' | 'A' => ("KeyA", 65),
        'b' | 'B' => ("KeyB", 66),
        'c' | 'C' => ("KeyC", 67),
        'd' | 'D' => ("KeyD", 68),
        'e' | 'E' => ("KeyE", 69),
        'f' | 'F' => ("KeyF", 70),
        'g' | 'G' => ("KeyG", 71),
        'h' | 'H' => ("KeyH", 72),
        'i' | 'I' => ("KeyI", 73),
        'j' | 'J' => ("KeyJ", 74),
        'k' | 'K' => ("KeyK", 75),
        'l' | 'L' => ("KeyL", 76),
        'm' | 'M' => ("KeyM", 77),
        'n' | 'N' => ("KeyN", 78),
        'o' | 'O' => ("KeyO", 79),
        'p' | 'P' => ("KeyP", 80),
        'q' | 'Q' => ("KeyQ", 81),
        'r' | 'R' => ("KeyR", 82),
        's' | 'S' => ("KeyS", 83),
        't' | 'T' => ("KeyT", 84),
        'u' | 'U' => ("KeyU", 85),
        'v' | 'V' => ("KeyV", 86),
        'w' | 'W' => ("KeyW", 87),
        'x' | 'X' => ("KeyX", 88),
        'y' | 'Y' => ("KeyY", 89),
        'z' | 'Z' => ("KeyZ", 90),
        '0' | ')' => ("Digit0", 48),
        '1' | '!' => ("Digit1", 49),
        '2' | '@' => ("Digit2", 50),
        '3' | '#' => ("Digit3", 51),
        '4' | '$' => ("Digit4", 52),
        '5' | '%' => ("Digit5", 53),
        '6' | '^' => ("Digit6", 54),
        '7' | '&' => ("Digit7", 55),
        '8' | '*' => ("Digit8", 56),
        '9' | '(' => ("Digit9", 57),
        ' ' => ("Space", 32),
        '-' | '_' => ("Minus", 189),
        '=' | '+' => ("Equal", 187),
        '[' | '{' => ("BracketLeft", 219),
        ']' | '}' => ("BracketRight", 221),
        '\\' | '|' => ("Backslash", 220),
        ';' | ':' => ("Semicolon", 186),
        '\'' | '"' => ("Quote", 222),
        ',' | '<' => ("Comma", 188),
        '.' | '>' => ("Period", 190),
        '/' | '?' => ("Slash", 191),
        '`' | '~' => ("Backquote", 192),
        _ => ("", 0),
    }
}

/// `<select>` type-ahead needs a nonzero `windowsVirtualKeyCode`, or Blink
/// treats the keyDown as non-character and never emits the keypress the
/// search reads. `us_qwerty_key` only covers ASCII, so non-Latin characters
/// (Hangul, CJK, ...) get the same VK_PROCESSKEY (229) real browsers send
/// for IME-composed input.
fn type_ahead_key(ch: char) -> (&'static str, u32) {
    const VK_PROCESSKEY: u32 = 229;
    let (code, vk) = us_qwerty_key(ch);
    (code, if vk == 0 { VK_PROCESSKEY } else { vk })
}

/// Binary random-utility choice: direct typing cost grows with length while
/// paste cost is approximately constant, yielding a logistic choice curve.
fn paste_probability(text_len: usize, midpoint_chars: f64, slope: f64) -> f64 {
    if text_len == 0 {
        return 0.0;
    }
    1.0 / (1.0 + (-slope * (text_len as f64 - midpoint_chars)).exp())
}

fn should_paste_text_for_draw(text: &str, midpoint_chars: f64, slope: f64, draw: f64) -> bool {
    debug_assert!((0.0..1.0).contains(&draw));
    draw < paste_probability(text.chars().count(), midpoint_chars, slope)
}

fn should_paste_text(text: &str, midpoint_chars: f64, slope: f64) -> bool {
    let draw = rand::random::<f64>();
    should_paste_text_for_draw(text, midpoint_chars, slope, draw)
}

/// Write `text` to the real OS clipboard so a Cmd+V/Ctrl+V keyboard shortcut
/// produces a genuinely trusted browser `paste` event with real
/// `clipboardData` — the only thing canvas-rendered apps (xterm.js
/// terminals, custom rich-text editors with their own paste handling)
/// actually react to; `Input.insertText` silently misses them. Shelling out
/// to the platform clipboard tool, instead of
/// `navigator.clipboard.writeText()` via `Runtime.evaluate`, keeps this
/// invisible to the page's own JS.
#[cfg(target_os = "macos")]
async fn write_system_clipboard(text: &str) -> Result<()> {
    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| BrowserError::Protocol(format!("failed to spawn pbcopy: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| BrowserError::Protocol(format!("failed to write to pbcopy: {e}")))?;
    }
    let status = child
        .wait()
        .await
        .map_err(|e| BrowserError::Protocol(format!("pbcopy did not exit: {e}")))?;
    if !status.success() {
        return Err(BrowserError::Protocol(format!(
            "pbcopy exited with {status}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn read_system_clipboard() -> Option<String> {
    let output = Command::new("pbpaste").output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Tries `xclip` first, then `wl-copy` (Wayland), since neither is
/// guaranteed to be installed.
#[cfg(all(unix, not(target_os = "macos")))]
async fn write_system_clipboard(text: &str) -> Result<()> {
    let attempts: &[(&str, &[&str])] = &[("xclip", &["-selection", "clipboard"]), ("wl-copy", &[])];
    let mut last_error = String::from("no clipboard tool attempted");
    for (cmd, args) in attempts {
        let spawned = Command::new(cmd).args(*args).stdin(Stdio::piped()).spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                last_error = format!("{cmd}: {e}");
                continue;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(text.as_bytes()).await {
                last_error = format!("{cmd}: write failed: {e}");
                continue;
            }
        }
        match child.wait().await {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_error = format!("{cmd} exited with {status}"),
            Err(e) => last_error = format!("{cmd} did not exit: {e}"),
        }
    }
    Err(BrowserError::Protocol(format!(
        "no working clipboard tool found (tried xclip, wl-copy): {last_error}"
    )))
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn read_system_clipboard() -> Option<String> {
    let attempts: &[(&str, &[&str])] = &[
        ("xclip", &["-selection", "clipboard", "-o"]),
        ("wl-paste", &["--no-newline"]),
    ];
    for (cmd, args) in attempts {
        if let Ok(output) = Command::new(cmd).args(*args).output().await {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    return Some(text);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
async fn write_system_clipboard(text: &str) -> Result<()> {
    // `Set-Clipboard` reads its value from argv, not stdin; escape embedded
    // single quotes for the surrounding PowerShell literal.
    let escaped = text.replace('\'', "''");
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Set-Clipboard -Value '{escaped}'"),
        ])
        .status()
        .await
        .map_err(|e| BrowserError::Protocol(format!("Set-Clipboard failed: {e}")))?;
    if !status.success() {
        return Err(BrowserError::Protocol(format!(
            "Set-Clipboard exited with {status}"
        )));
    }
    Ok(())
}

#[cfg(windows)]
async fn read_system_clipboard() -> Option<String> {
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Best-effort restore; a failure here would otherwise surface as a
/// confusing error on an action that already succeeded from the caller's
/// point of view.
async fn restore_system_clipboard(previous: Option<String>) {
    let Some(previous) = previous else { return };
    if let Err(error) = write_system_clipboard(&previous).await {
        warn!("failed to restore previous clipboard contents: {error}");
    }
}

fn ensure_typing_active(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(BrowserError::TypingCancelled)
    } else {
        Ok(())
    }
}

async fn typing_delay(cancel: &CancellationToken, millis: u64) -> Result<()> {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(millis)) => Ok(()),
        _ = cancel.cancelled() => Err(BrowserError::TypingCancelled),
    }
}

/// Center-biased click location with tails truncated inside the hit box.
fn centered_offset(half: f64) -> f64 {
    let half = half.max(0.0);
    sample_normal(0.0, half * 0.28).clamp(-half * 0.72, half * 0.72)
}

/// Minimal glob matcher supporting `*` (matches any run, including empty), to
/// pick which mock rule a paused request URL belongs to. Mirrors the CDP
/// Fetch `urlPattern` wildcard semantics closely enough for routing.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut pos = 0usize;
    let first = parts[0];
    if !text.starts_with(first) {
        return false;
    }
    pos += first.len();
    for seg in &parts[1..parts.len() - 1] {
        if seg.is_empty() {
            continue;
        }
        match text[pos..].find(seg) {
            Some(i) => pos += i + seg.len(),
            None => return false,
        }
    }
    let last = parts[parts.len() - 1];
    last.is_empty() || text[pos..].ends_with(last)
}

fn detect_chrome() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AB_CHROME") {
        return Some(PathBuf::from(p));
    }
    chrome_candidates().into_iter().find(|p| p.exists())
}

#[cfg(not(windows))]
fn chrome_candidates() -> Vec<PathBuf> {
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/BrowserOS.app/Contents/MacOS/BrowserOS",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

/// Windows installs Chrome under a per-machine or per-user program directory.
///
/// Those roots are read from the environment rather than hardcoded: the system
/// drive is not always `C:`, and `Program Files` is localized on some installs,
/// so a literal path would miss perfectly ordinary setups. Without this the
/// POSIX-only candidate list matched nothing and every launch failed with
/// "chrome executable not found" even with Chrome installed.
#[cfg(windows)]
fn chrome_candidates() -> Vec<PathBuf> {
    const RELATIVE: [&str; 4] = [
        r"Google\Chrome\Application\chrome.exe",
        r"Google\Chrome Beta\Application\chrome.exe",
        r"Google\Chrome SxS\Application\chrome.exe",
        r"Chromium\Application\chrome.exe",
    ];
    ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .flat_map(|root| {
            RELATIVE
                .iter()
                .map(|rel| PathBuf::from(&root).join(rel))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Force-kill a Chrome child and wait (bounded) to confirm it exited.
async fn kill_and_confirm_exit(child: &mut Child) -> bool {
    if let Err(error) = child.start_kill() {
        warn!(%error, "failed to send kill to chrome process");
    }
    matches!(
        tokio::time::timeout(Duration::from_secs(2), child.wait()).await,
        Ok(Ok(_))
    )
}

/// Chrome writes the chosen debugging port to `<user-data-dir>/DevToolsActivePort`.
async fn read_active_port(data_dir: &std::path::Path) -> Result<u16> {
    let path = data_dir.join("DevToolsActivePort");
    for _ in 0..100 {
        if let Ok(contents) = tokio::fs::read_to_string(&path).await {
            if let Some(line) = contents.lines().next() {
                if let Ok(port) = line.trim().parse::<u16>() {
                    return Ok(port);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(BrowserError::Discovery(
        "DevToolsActivePort not written in time".into(),
    ))
}

async fn discover_ws_url(port: u16) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    for _ in 0..50 {
        if let Ok(resp) = reqwest::get(&url).await {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    return Ok(ws.to_string());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(BrowserError::Discovery(format!(
        "no webSocketDebuggerUrl at {url}"
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        activation_verified, ax_hit_has_backend_ancestor, build_frame_element_js,
        collect_piercing_query_roots, drag_step_probability, fitts_duration_ms, frame_action_call,
        iso8601, minimum_jerk, movement_step_count, parse_key_combo, paste_probability,
        push_capped, push_net_entry, require_frame_chain, resolve_frame_id, shortcut_command,
        should_paste_text_for_draw, split_frame_chain, type_ahead_key, us_qwerty_key, FrameAction,
        KeyCombo, KeyModifier, NetEntry, NetState, PageLifecycle, ReadMode, LOG_CAP,
    };
    use super::{
        classify_load_event, classify_settle_event, classify_subframe_event, dialog_registry_claim,
        dialog_registry_release, unguarded_page_targets, LoadWait, SettleEvent, SubframeWatch,
    };
    use ab_cdp::CdpEvent;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    fn page_event(method: &str, params: serde_json::Value) -> CdpEvent {
        CdpEvent {
            session_id: Some("s".into()),
            method: method.into(),
            params,
        }
    }

    #[test]
    fn dialog_registry_is_refcounted_per_lifecycle() {
        let registry = std::sync::Mutex::new(HashMap::new());
        let (real_cancel, real_counted) = (CancellationToken::new(), AtomicBool::new(false));
        let (dup_cancel, dup_counted) = (CancellationToken::new(), AtomicBool::new(false));
        assert!(dialog_registry_claim(
            &registry,
            "t",
            &real_cancel,
            &real_counted
        ));
        // A repeated claim by the same lifecycle does not double count.
        assert!(dialog_registry_claim(
            &registry,
            "t",
            &real_cancel,
            &real_counted
        ));
        assert!(dialog_registry_claim(
            &registry,
            "t",
            &dup_cancel,
            &dup_counted
        ));
        assert_eq!(registry.lock().unwrap().get("t"), Some(&2));
        // Discarding a short-lived duplicate keeps the live page registered.
        dup_cancel.cancel();
        dialog_registry_release(&registry, "t", &dup_counted);
        dialog_registry_release(&registry, "t", &dup_counted);
        assert_eq!(registry.lock().unwrap().get("t"), Some(&1));
        real_cancel.cancel();
        dialog_registry_release(&registry, "t", &real_counted);
        assert!(registry.lock().unwrap().is_empty());
    }

    #[test]
    fn dialog_registry_skips_claims_for_dropped_lifecycles() {
        let registry = std::sync::Mutex::new(HashMap::new());
        let cancel = CancellationToken::new();
        let counted = AtomicBool::new(false);
        cancel.cancel();
        assert!(!dialog_registry_claim(&registry, "t", &cancel, &counted));
        assert!(registry.lock().unwrap().is_empty());
        // Releasing without a claim must not touch another lifecycle's count.
        registry.lock().unwrap().insert("t".to_string(), 1);
        dialog_registry_release(&registry, "t", &counted);
        assert_eq!(registry.lock().unwrap().get("t"), Some(&1));
    }

    #[test]
    fn dropping_a_registered_page_lifecycle_releases_its_count() {
        let registry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let lifecycle = |registry: &Arc<std::sync::Mutex<HashMap<String, u32>>>| PageLifecycle {
            cancel: CancellationToken::new(),
            target_id: "t".into(),
            dialog_handled_targets: registry.clone(),
            dialog_counted: Arc::new(AtomicBool::new(false)),
        };
        let real = lifecycle(&registry);
        let duplicate = lifecycle(&registry);
        let unclaimed = lifecycle(&registry);
        for l in [&real, &duplicate] {
            assert!(dialog_registry_claim(
                &registry,
                &l.target_id,
                &l.cancel,
                &l.dialog_counted
            ));
        }
        drop(unclaimed);
        drop(duplicate);
        assert!(registry.lock().unwrap().contains_key("t"));
        drop(real);
        assert!(registry.lock().unwrap().is_empty());
    }

    #[test]
    fn lagged_guard_recovery_attaches_only_unguarded_pages() {
        let guarded = HashMap::from([("s1".to_string(), "A".to_string())]);
        let targets = json!({ "targetInfos": [
            { "targetId": "A", "type": "page" },
            { "targetId": "B", "type": "page" },
            { "targetId": "W", "type": "service_worker" },
            { "targetId": "", "type": "page" },
        ]});
        assert_eq!(unguarded_page_targets(&targets, &guarded), vec!["B"]);
        assert!(unguarded_page_targets(&json!({}), &guarded).is_empty());
    }

    #[test]
    fn subframe_watch_escalates_on_main_navigation_and_ends_on_subframe_stop() {
        let main = "MAINFRAME";
        let ev = |method: &str, frame: &str| page_event(method, json!({ "frameId": frame }));
        assert_eq!(
            classify_subframe_event(&ev("Page.frameStartedLoading", main), "SUB", main),
            Some(SubframeWatch::MainNavigation)
        );
        assert_eq!(
            classify_subframe_event(&ev("Page.frameStoppedLoading", "SUB"), "SUB", main),
            Some(SubframeWatch::SubframeDone)
        );
        assert_eq!(
            classify_subframe_event(&ev("Page.frameDetached", "SUB"), "SUB", main),
            Some(SubframeWatch::SubframeDone)
        );
        assert_eq!(
            classify_subframe_event(&ev("Page.frameStoppedLoading", "OTHER"), "SUB", main),
            None
        );
        assert_eq!(
            classify_subframe_event(&ev("Page.frameStartedLoading", "OTHER"), "SUB", main),
            None
        );
    }

    #[test]
    fn load_wait_ends_on_main_frame_stop_for_downloads() {
        let main = "MAINFRAME";
        assert_eq!(
            classify_load_event(&page_event("Page.loadEventFired", json!({})), main),
            Some(LoadWait::Done)
        );
        assert_eq!(
            classify_load_event(
                &page_event("Page.frameStoppedLoading", json!({ "frameId": main })),
                main
            ),
            Some(LoadWait::Done)
        );
        // A subframe finishing must not end the main-frame wait.
        assert_eq!(
            classify_load_event(
                &page_event("Page.frameStoppedLoading", json!({ "frameId": "SUB" })),
                main
            ),
            None
        );
        // DOMContentLoaded still only shortens the deadline (grace path).
        assert_eq!(
            classify_load_event(&page_event("Page.domContentEventFired", json!({})), main),
            Some(LoadWait::DomReady)
        );
        assert_eq!(
            classify_load_event(&page_event("Page.frameStartedLoading", json!({})), main),
            None
        );
    }

    #[test]
    fn settle_treats_subframe_loads_as_subframe_not_main_navigation() {
        let main = "MAINFRAME";
        assert_eq!(
            classify_settle_event(
                &page_event("Page.frameStartedLoading", json!({ "frameId": "CHILD" })),
                main
            ),
            Some(SettleEvent::SubframeLoading("CHILD".into()))
        );
        assert_eq!(
            classify_settle_event(
                &page_event(
                    "Page.frameRequestedNavigation",
                    json!({ "frameId": "CHILD" })
                ),
                main
            ),
            Some(SettleEvent::SubframeLoading("CHILD".into()))
        );
    }

    #[test]
    fn settle_main_frame_and_unknown_frame_events_wait_for_load() {
        let main = "MAINFRAME";
        assert_eq!(
            classify_settle_event(
                &page_event("Page.frameStartedLoading", json!({ "frameId": main })),
                main
            ),
            Some(SettleEvent::MainNavigation)
        );
        // No frameId → main frame.
        assert_eq!(
            classify_settle_event(&page_event("Page.frameStartedLoading", json!({})), main),
            Some(SettleEvent::MainNavigation)
        );
        assert_eq!(
            classify_settle_event(&page_event("Page.loadEventFired", json!({})), main),
            Some(SettleEvent::Loaded)
        );
    }

    #[test]
    fn settle_ignores_navigation_requests_that_do_not_target_the_current_tab() {
        let main = "MAINFRAME";
        for disposition in ["newTab", "newWindow", "download"] {
            assert_eq!(
                classify_settle_event(
                    &page_event(
                        "Page.frameRequestedNavigation",
                        json!({ "frameId": main, "disposition": disposition })
                    ),
                    main
                ),
                None,
                "disposition {disposition} must not count as a main-frame navigation"
            );
        }
        assert_eq!(
            classify_settle_event(
                &page_event(
                    "Page.frameRequestedNavigation",
                    json!({ "frameId": main, "disposition": "currentTab" })
                ),
                main
            ),
            Some(SettleEvent::MainNavigation)
        );
    }

    #[test]
    fn settle_same_document_navigation_only_counts_for_main_frame() {
        let main = "MAINFRAME";
        assert_eq!(
            classify_settle_event(
                &page_event("Page.navigatedWithinDocument", json!({ "frameId": main })),
                main
            ),
            Some(SettleEvent::SameDocument)
        );
        assert_eq!(
            classify_settle_event(
                &page_event(
                    "Page.navigatedWithinDocument",
                    json!({ "frameId": "CHILD" })
                ),
                main
            ),
            None
        );
        assert_eq!(
            classify_settle_event(&page_event("Page.domContentEventFired", json!({})), main),
            None
        );
    }

    #[test]
    fn logistic_paste_choice_is_centered_on_equal_cost() {
        assert_eq!(paste_probability(0, 30.0, 0.18), 0.0);
        assert!((paste_probability(30, 30.0, 0.18) - 0.5).abs() < f64::EPSILON);
        assert!(paste_probability(20, 30.0, 0.18) < 0.15);
        assert!(paste_probability(40, 30.0, 0.18) > 0.85);
        assert!(should_paste_text_for_draw(
            &"한".repeat(30),
            30.0,
            0.18,
            0.499
        ));
        assert!(!should_paste_text_for_draw(
            &"한".repeat(30),
            30.0,
            0.18,
            0.5
        ));
    }

    #[test]
    fn dropping_the_last_page_lifecycle_cancels_listeners() {
        let lifecycle = Arc::new(PageLifecycle {
            cancel: tokio_util::sync::CancellationToken::new(),
            target_id: "t1".into(),
            dialog_handled_targets: Arc::new(std::sync::Mutex::new(HashMap::new())),
            dialog_counted: Arc::new(AtomicBool::new(false)),
        });
        let cancel = lifecycle.cancel.clone();
        let second_page_handle = lifecycle.clone();
        drop(lifecycle);
        assert!(!cancel.is_cancelled());
        drop(second_page_handle);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn fitts_sampling_accounts_for_distance_width_and_cadence() {
        assert!(fitts_duration_ms(400.0, 20.0) > fitts_duration_ms(100.0, 20.0));
        assert!(fitts_duration_ms(400.0, 20.0) > fitts_duration_ms(400.0, 100.0));
        assert!(movement_step_count(420.0, 120.0) > movement_step_count(420.0, 60.0));
    }

    #[test]
    fn drag_binomial_probability_tracks_fitts_difficulty() {
        let easy = drag_step_probability(1.0);
        let typical = drag_step_probability(3.0);
        let hard = drag_step_probability(5.0);
        assert!(easy < typical);
        assert_eq!(typical, 0.5);
        assert!(hard > typical);
        assert!((4.0 + 8.0 * easy) < 6.0);
        assert!((4.0 + 8.0 * hard) > 10.0);
    }

    #[test]
    fn minimum_jerk_has_exact_endpoints_and_midpoint() {
        assert_eq!(minimum_jerk(0.0), 0.0);
        assert_eq!(minimum_jerk(0.5), 0.5);
        assert_eq!(minimum_jerk(1.0), 1.0);
    }

    #[test]
    fn modifier_events_carry_no_native_code_on_macos() {
        for vk in [16, 17, 18, 91] {
            let expected = if cfg!(target_os = "macos") { 0 } else { vk };
            assert_eq!(super::modifier_native_key_code(vk), expected);
        }
    }

    #[test]
    fn us_qwerty_mapping_covers_shifted_and_unshifted_keys() {
        assert_eq!(us_qwerty_key('a'), ("KeyA", 65));
        assert_eq!(us_qwerty_key('A'), ("KeyA", 65));
        assert_eq!(us_qwerty_key('1'), ("Digit1", 49));
        assert_eq!(us_qwerty_key('!'), ("Digit1", 49));
        assert_eq!(us_qwerty_key('?'), ("Slash", 191));
        assert_eq!(us_qwerty_key('한'), ("", 0));
    }

    #[test]
    fn type_ahead_key_gives_non_ascii_a_nonzero_vk_but_leaves_ascii_untouched() {
        // ASCII: passes through us_qwerty_key's real VK unchanged.
        assert_eq!(type_ahead_key('a'), ("KeyA", 65));
        // Non-Latin (Hangul, e.g. "생산성"'s first syllable): vk 0 -> VK_PROCESSKEY,
        // code stays "" (real IME-composed keys don't carry a physical code either).
        assert_eq!(type_ahead_key('생'), ("", 229));
        assert_eq!(type_ahead_key('한'), ("", 229));
    }

    #[test]
    fn key_combo_parser_maps_aliases_and_cdp_modifier_bits() {
        assert_eq!(
            parse_key_combo("Meta+c").unwrap(),
            Some(KeyCombo {
                modifiers: vec![KeyModifier::Meta],
                key: "c",
            })
        );
        assert_eq!(
            parse_key_combo("Control+Shift+v").unwrap(),
            Some(KeyCombo {
                modifiers: vec![KeyModifier::Control, KeyModifier::Shift],
                key: "v",
            })
        );
        assert_eq!(KeyModifier::Alt.mask(), 1);
        assert_eq!(KeyModifier::Control.mask(), 2);
        assert_eq!(KeyModifier::Meta.mask(), 4);
        assert_eq!(KeyModifier::Shift.mask(), 8);
        assert!(parse_key_combo("Enter").unwrap().is_none());
        assert!(parse_key_combo("Meta+").is_err());
        assert!(parse_key_combo("Hyper+c").is_err());
    }

    #[test]
    fn primary_clipboard_shortcuts_map_to_cdp_editor_commands() {
        #[cfg(target_os = "macos")]
        let primary = KeyModifier::Meta;
        #[cfg(not(target_os = "macos"))]
        let primary = KeyModifier::Control;

        assert_eq!(shortcut_command(&[primary], "a"), Some("SelectAll"));
        assert_eq!(shortcut_command(&[primary], "c"), Some("Copy"));
        assert_eq!(shortcut_command(&[primary], "v"), Some("Paste"));
        assert_eq!(shortcut_command(&[primary], "x"), Some("Cut"));
        assert_eq!(shortcut_command(&[primary], "q"), None);
        assert_eq!(shortcut_command(&[primary, KeyModifier::Shift], "v"), None);
    }

    #[test]
    fn activation_requires_visible_and_focused_document() {
        assert!(activation_verified("visible", true));
        assert!(!activation_verified("visible", false));
        assert!(!activation_verified("hidden", true));
    }

    #[test]
    fn ax_relatives_follow_ancestors_without_accepting_siblings() {
        let nodes = serde_json::json!([
            { "nodeId": "hit", "parentId": "target", "backendDOMNodeId": 21 },
            { "nodeId": "target", "parentId": "root", "backendDOMNodeId": 10 },
            { "nodeId": "sibling", "parentId": "target", "backendDOMNodeId": 99 },
            { "nodeId": "root", "backendDOMNodeId": 1 }
        ]);
        let nodes = nodes.as_array().unwrap();

        assert!(ax_hit_has_backend_ancestor(nodes, 21, 10));
        assert!(ax_hit_has_backend_ancestor(nodes, 21, 1));
        assert!(!ax_hit_has_backend_ancestor(nodes, 21, 99));
        assert!(!ax_hit_has_backend_ancestor(nodes, 21, 404));
    }

    #[test]
    fn frame_chain_splits_on_double_arrow_and_trims_whitespace() {
        assert_eq!(split_frame_chain("iframe.a"), vec!["iframe.a"]);
        assert_eq!(
            split_frame_chain("iframe.wrapper >> iframe.popup"),
            vec!["iframe.wrapper", "iframe.popup"]
        );
        assert_eq!(
            split_frame_chain("  iframe.a  >>iframe.b>>  iframe.c "),
            vec!["iframe.a", "iframe.b", "iframe.c"]
        );
    }

    #[test]
    fn frame_chain_ignores_empty_segments() {
        // Defensive: a stray leading/trailing/double ">>" shouldn't produce
        // empty selectors that would blow up `document.querySelector("")`.
        assert_eq!(split_frame_chain(">> iframe.a >>"), vec!["iframe.a"]);
        assert_eq!(split_frame_chain(""), Vec::<&str>::new());
    }

    #[test]
    fn frame_action_focus_selects_only_when_clear_is_requested() {
        let (append, args) = frame_action_call(&FrameAction::Focus { clear: false });
        assert!(append.contains("this.focus();"));
        assert_eq!(args, json!([{ "value": false }]));

        let (replace, args) = frame_action_call(&FrameAction::Focus { clear: true });
        assert!(replace.contains("this.focus();"));
        assert!(replace.contains("this.select()"));
        assert_eq!(args, json!([{ "value": true }]));
        assert!(!replace.contains("this.value="));
        assert!(!replace.contains("dispatchEvent"));
    }

    #[test]
    fn frame_action_read_html_returns_outer_html() {
        let (js, args) = frame_action_call(&FrameAction::Read(ReadMode::Html));
        assert!(js.contains("return this.outerHTML"));
        assert_eq!(args, json!([]));
    }

    #[test]
    fn frame_action_read_text_falls_back_to_text_content() {
        let (js, _) = frame_action_call(&FrameAction::Read(ReadMode::Text));
        assert!(js.contains("this.innerText"));
        assert!(js.contains("this.textContent"));
    }

    #[test]
    fn frame_actions_never_query_the_document() {
        // Type/read must act on the element resolved by the shadow-piercing
        // CDP DOM walk; a `querySelector` here could not see into shadow roots.
        for action in [
            FrameAction::Focus { clear: true },
            FrameAction::Focus { clear: false },
            FrameAction::Read(ReadMode::Html),
            FrameAction::Read(ReadMode::Text),
        ] {
            let (js, _) = frame_action_call(&action);
            assert!(!js.contains("querySelector"), "{js}");
            assert!(!js.contains("document"), "{js}");
        }
    }

    #[test]
    fn frame_element_js_uses_path_relative_to_current_context() {
        let js = build_frame_element_js(&["iframe.same-origin", "iframe.cross-origin"], 1);
        assert!(js.contains(r#"["iframe.same-origin","iframe.cross-origin"]"#));

        // After crossing the first origin boundary, callers pass only the
        // remaining chain. The generated query must not restart at the page's
        // original top-level selector.
        let js = build_frame_element_js(&["iframe.inner-wrapper", "iframe.payment"], 1);
        assert!(js.contains(r#"["iframe.inner-wrapper","iframe.payment"]"#));
        assert!(!js.contains("iframe.same-origin"));
    }

    #[test]
    fn piercing_query_roots_include_nested_shadow_roots_not_child_frames() {
        let tree = json!({
            "backendNodeId": 1,
            "children": [{
                "backendNodeId": 2,
                "shadowRoots": [{
                    "backendNodeId": 3,
                    "children": [{
                        "backendNodeId": 4,
                        "shadowRoots": [{"backendNodeId": 5}]
                    }]
                }],
                "contentDocument": {
                    "backendNodeId": 6,
                    "shadowRoots": [{"backendNodeId": 7}]
                }
            }]
        });
        let mut roots = Vec::new();
        collect_piercing_query_roots(&tree, true, &mut roots);
        assert_eq!(roots, vec![1, 3, 5]);
    }

    #[test]
    fn empty_or_whitespace_frame_selector_is_rejected() {
        assert!(require_frame_chain("").is_err());
        assert!(require_frame_chain("   ").is_err());
        assert!(require_frame_chain(">>").is_err());
        assert!(require_frame_chain(" >> >> ").is_err());
        assert_eq!(require_frame_chain("iframe.a").unwrap(), vec!["iframe.a"]);
    }

    #[test]
    fn resolve_frame_id_prefers_unique_name_over_url() {
        let frames = vec![
            ("f1", "main", "https://a.example/"),
            ("f2", "payment", "https://pay.example/checkout"),
        ];
        assert_eq!(resolve_frame_id(&frames, "payment", "").unwrap(), "f2");
        assert_eq!(
            resolve_frame_id(&frames, "", "https://pay.example/checkout").unwrap(),
            "f2"
        );
    }

    #[test]
    fn resolve_frame_id_rejects_ambiguous_name() {
        // Two sibling iframes with the same `name` — regression check for
        // the original bug where the first DFS hit silently won, risking
        // reading from / acting on the wrong origin.
        let frames = vec![
            ("f1", "ad-slot", "https://ads1.example/"),
            ("f2", "ad-slot", "https://ads2.example/"),
        ];
        let err = resolve_frame_id(&frames, "ad-slot", "")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_frame_id_rejects_ambiguous_url_substring() {
        let frames = vec![
            ("f1", "", "https://cdn.example/widget?id=1"),
            ("f2", "", "https://cdn.example/widget?id=2"),
        ];
        let err = resolve_frame_id(&frames, "", "cdn.example/widget")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_frame_id_exact_url_match_wins_over_multiple_substring_matches() {
        // Exact match should short-circuit before the looser substring pass
        // even when other frames would also substring-match.
        let frames = vec![
            ("f1", "", "https://cdn.example/widget"),
            ("f2", "", "https://cdn.example/widget/v2"),
        ];
        assert_eq!(
            resolve_frame_id(&frames, "", "https://cdn.example/widget").unwrap(),
            "f1"
        );
    }

    #[test]
    fn resolve_frame_id_errors_when_nothing_matches() {
        let frames = vec![("f1", "", "https://a.example/")];
        let err = resolve_frame_id(&frames, "nope", "https://b.example/")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found"), "unexpected error: {err}");
    }

    /// A page's console log must not grow without bound: a multi-hour crawl
    /// session that never closes its page used to accumulate every line
    /// forever (`recent()` only limited what callers saw, not what was
    /// stored). Pushing past `LOG_CAP` must evict the oldest lines instead
    /// of growing the backing `Vec` further.
    #[test]
    fn console_log_lines_are_capped_not_unbounded() {
        let mut lines: Vec<String> = Vec::new();
        for i in 0..(LOG_CAP + 500) {
            push_capped(&mut lines, format!("line-{i}"));
        }
        assert_eq!(lines.len(), LOG_CAP, "must not exceed the cap");
        // Oldest lines were evicted; the most recent one is still present.
        assert_eq!(lines.last().unwrap(), &format!("line-{}", LOG_CAP + 499));
        assert!(
            !lines.contains(&"line-0".to_string()),
            "oldest line should have been evicted"
        );
    }

    /// Same bound for the network log, plus: the `id -> index` map must
    /// stay in sync with `entries` after an eviction, or later
    /// `responseReceived`/`loadingFailed` events would silently corrupt an
    /// unrelated entry at the stale index instead of being (harmlessly)
    /// dropped.
    #[test]
    fn network_log_entries_are_capped_and_index_stays_consistent() {
        let mut st = NetState::default();
        for i in 0..(LOG_CAP + 500) {
            let entry = NetEntry {
                url: format!("https://example.test/{i}"),
                method: "GET".into(),
                resource_type: "fetch".into(),
                status: None,
                failed: false,
                status_text: None,
                mime_type: None,
                request_headers: Vec::new(),
                response_headers: Vec::new(),
                started_at: std::time::SystemTime::now(),
                finished_at: None,
            };
            push_net_entry(&mut st, &format!("req-{i}"), entry);
        }
        assert_eq!(st.entries.len(), LOG_CAP, "must not exceed the cap");

        // A request seen well before the last eviction must not resolve to
        // some other entry's slot.
        assert!(!st.index.contains_key("req-0"));

        // The most recently inserted request must resolve to the entry it
        // was actually inserted for.
        let last_id = format!("req-{}", LOG_CAP + 499);
        let idx = *st
            .index
            .get(&last_id)
            .expect("most recent id must be indexed");
        assert_eq!(
            st.entries[idx].url,
            format!("https://example.test/{}", LOG_CAP + 499)
        );
    }

    #[test]
    fn iso8601_formats_a_known_instant() {
        // 2024-01-02T03:04:05.678Z, verified independently (1704164645 is
        // 2024-01-02T03:04:05Z; UNIX_EPOCH-based so no local-timezone drift).
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1704164645678);
        assert_eq!(iso8601(t), "2024-01-02T03:04:05.678Z");
    }

    #[test]
    fn iso8601_formats_the_epoch() {
        assert_eq!(iso8601(std::time::UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
    }
}
