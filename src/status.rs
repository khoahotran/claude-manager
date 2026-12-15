//! M3 agent status: tail the hook spools (`<claude dir>/cm-events.jsonl`, one per source), run the per-session
//! status state machine, bump the `/api/changes` generation on every transition and hand push-worthy transitions to
//! `notify`.
//!
//! - GET  /api/status -> `{sessions:{<sessionId>:{status,since,cwd,source,paneId?}}, hooks:{<source>:{installed,lastEventMs}}}`
//! - GET  /api/hooks/status -> `{hooks:{<source>:{installed,lastEventMs,settingsPath,error?}}}`
//! - POST /api/hooks/install | /api/hooks/uninstall `{source}` -> `{ok,source,changed,installed,backup?}`
//! - POST /api/notify/test `{}` -> `{ok:true}` or `{ok:false,error}`
//!
//! Spool line: `<pane id or empty>\t<raw hook JSON>\n`. Only `session_id`, `cwd`, `hook_event_name`,
//! `notification_type` and `transcript_path` are ever deserialized; `prompt` and tool payloads are never kept.
//! Spools are stat'ed every second because the generic watcher polls `\\wsl$` only every 15 s.
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::notify::{self, PushKind};
use crate::state::{AppState, Source};

pub const SPOOL: &str = "cm-events.jsonl";
pub const POLL_EVERY: Duration = Duration::from_secs(1);
/// The spool is renamed to `.1` above this size (one old file kept).
pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;
/// At most this much is read from one spool per tick (the rest is read on the next ticks).
const MAX_READ: u64 = 16 * 1024 * 1024;
/// A partial line longer than this is garbage (no writer produces it): dropped.
const MAX_LINE: usize = 32 * 1024 * 1024;
const MAX_SESSIONS: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Idle,
    Running,
    Waiting,
    Done,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::Running => "running",
            Status::Waiting => "waiting",
            Status::Done => "done",
            Status::Failed => "failed",
        }
    }
}

/// The only hook fields we ever look at (everything else in the JSON is skipped by serde).
#[derive(Debug, Clone, Deserialize)]
pub struct HookEvent {
    pub session_id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    pub hook_event_name: String,
    #[serde(default)]
    pub notification_type: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub transcript_path: Option<String>,
}

/// New status for an event, or None when the event leaves the status unchanged. Also says which push a resulting
/// transition would deserve.
pub fn next_status(ev: &HookEvent) -> Option<(Status, Option<PushKind>)> {
    match ev.hook_event_name.as_str() {
        "SessionStart" | "SessionEnd" => Some((Status::Idle, None)),
        "UserPromptSubmit" | "PostToolUse" => Some((Status::Running, None)),
        "Notification" => match ev.notification_type.as_deref() {
            Some("permission_prompt") => Some((Status::Waiting, Some(PushKind::Permission))),
            Some("elicitation_dialog") => Some((Status::Waiting, Some(PushKind::Answer))),
            // idle_prompt fires ~60 s after Stop: it must neither change the status nor push again
            _ => None,
        },
        "Stop" => Some((Status::Done, Some(PushKind::Done))),
        "StopFailure" => Some((Status::Failed, Some(PushKind::Failed))),
        _ => None, // SubagentStop and anything unknown
    }
}

#[derive(Clone, Debug)]
pub struct Sess {
    pub status: Status,
    pub since: u64,
    pub cwd: Option<String>,
    pub pane: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Transition {
    pub source: String,
    pub session_id: String,
    pub to: Status,
    pub push: Option<PushKind>,
    pub cwd: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// (source, session id) -> state
    sessions: HashMap<(String, String), Sess>,
    /// source -> ms of the last event read from its spool
    last_event: HashMap<String, u64>,
}

#[derive(Default)]
pub struct StatusStore {
    inner: Mutex<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn valid_pane(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

impl StatusStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Apply one event; Some(transition) when the session's status changed.
    pub fn apply(&self, source: &str, pane: Option<&str>, ev: &HookEvent, now: u64) -> Option<Transition> {
        if !valid_session_id(&ev.session_id) {
            return None;
        }
        let mut g = lock(&self.inner);
        g.last_event.insert(source.to_string(), now);
        let next = next_status(ev);
        let key = (source.to_string(), ev.session_id.clone());
        let cwd = ev.cwd.clone().filter(|c| !c.is_empty() && c.len() <= 4096 && !c.chars().any(char::is_control));
        let pane = pane.filter(|p| valid_pane(p)).map(str::to_string);
        let entry = g.sessions.get_mut(&key);
        let t = match (entry, next) {
            (Some(s), next) => {
                if cwd.is_some() {
                    s.cwd = cwd.clone();
                }
                if pane.is_some() {
                    s.pane = pane;
                }
                match next {
                    Some((to, push)) if to != s.status => {
                        s.status = to;
                        s.since = now;
                        Some(Transition {
                            source: key.0.clone(),
                            session_id: key.1.clone(),
                            to,
                            push,
                            cwd: s.cwd.clone(),
                        })
                    }
                    _ => None,
                }
            }
            (None, Some((to, push))) => {
                g.sessions.insert(key.clone(), Sess { status: to, since: now, cwd: cwd.clone(), pane });
                Some(Transition { source: key.0, session_id: key.1, to, push, cwd })
            }
            (None, None) => None,
        };
        if g.sessions.len() > MAX_SESSIONS {
            if let Some(k) = g.sessions.iter().min_by_key(|(_, s)| s.since).map(|(k, _)| k.clone()) {
                g.sessions.remove(&k);
            }
        }
        t
    }

    pub fn get(&self, source: &str, session_id: &str) -> Option<Sess> {
        lock(&self.inner).sessions.get(&(source.to_string(), session_id.to_string())).cloned()
    }

    /// Status name for a session row: the hook status, or "unknown" without hook data.
    pub fn name_of(&self, source: &str, session_id: &str) -> &'static str {
        self.get(source, session_id).map(|s| s.status.as_str()).unwrap_or("unknown")
    }

    /// Status of the newest session started in pane `pane`, "unknown" when none.
    pub fn pane_status(&self, pane: &str) -> &'static str {
        lock(&self.inner)
            .sessions
            .values()
            .filter(|s| s.pane.as_deref() == Some(pane))
            .max_by_key(|s| s.since)
            .map(|s| s.status.as_str())
            .unwrap_or("unknown")
    }

    pub fn last_event_ms(&self, source: &str) -> Option<u64> {
        lock(&self.inner).last_event.get(source).copied()
    }

    pub fn sessions_json(&self) -> serde_json::Value {
        let g = lock(&self.inner);
        let mut m = serde_json::Map::new();
        let mut v: Vec<_> = g.sessions.iter().collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.1.since));
        for ((source, sid), s) in v {
            let mut o = json!({ "status": s.status.as_str(), "since": s.since, "cwd": s.cwd, "source": source });
            if let Some(p) = &s.pane {
                o["paneId"] = json!(p);
            }
            m.insert(sid.clone(), o);
        }
        serde_json::Value::Object(m)
    }
}

/// Byte-offset tail of one append-only file. Tolerates a missing file, a partial last line and truncation/rotation.
#[derive(Default)]
pub struct Tailer {
    pub offset: u64,
    buf: Vec<u8>,
    /// first poll done (lines found then are history: replayed without pushes)
    primed: bool,
}

impl Tailer {
    /// Complete new lines (without the `\n`).
    pub fn poll(&mut self, path: &Path) -> Vec<Vec<u8>> {
        let len = match std::fs::metadata(path) {
            Ok(m) => m.len(),
            Err(_) => {
                // a file created later is read from its start
                self.offset = 0;
                self.buf.clear();
                return vec![];
            }
        };
        if len < self.offset {
            // truncated or replaced by a new file
            self.offset = 0;
            self.buf.clear();
        }
        if len == self.offset {
            return vec![];
        }
        let Ok(data) = read_range(path, self.offset, (len - self.offset).min(MAX_READ)) else { return vec![] };
        self.offset += data.len() as u64;
        self.split(data)
    }

    fn split(&mut self, data: Vec<u8>) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(&data);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(i) = self.buf[start..].iter().position(|&b| b == b'\n') {
            out.push(self.buf[start..start + i].to_vec());
            start += i + 1;
        }
        self.buf.drain(..start);
        if self.buf.len() > MAX_LINE {
            self.buf.clear();
        }
        out
    }

    /// Rename `path` to `path.1` once it is above ROTATE_BYTES and fully read; returns lines appended in between.
    pub fn maybe_rotate(&mut self, path: &Path, limit: u64) -> Vec<Vec<u8>> {
        if self.offset < limit || !self.buf.is_empty() {
            return vec![];
        }
        let old = rotated_path(path);
        let _ = std::fs::remove_file(&old);
        if std::fs::rename(path, &old).is_err() {
            return vec![];
        }
        // a writer may have appended between our last read and the rename: those bytes are now in `.1`
        let rest = std::fs::metadata(&old)
            .ok()
            .filter(|m| m.len() > self.offset)
            .and_then(|m| read_range(&old, self.offset, m.len() - self.offset).ok())
            .unwrap_or_default();
        self.offset = 0;
        let mut lines = self.split(rest);
        // a partial line left in `.1` is lost; never glue it to the new file's first line
        self.buf.clear();
        lines.retain(|l| !l.is_empty());
        lines
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

fn read_range(path: &Path, offset: u64, n: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::with_capacity(n as usize);
    f.take(n).read_to_end(&mut data)?;
    Ok(data)
}

/// `<pane>\t<json>` -> (pane, event). Lines that do not parse are skipped.
pub fn parse_line(line: &[u8]) -> Option<(Option<String>, HookEvent)> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let i = line.iter().position(|&b| b == b'\t')?;
    let pane = std::str::from_utf8(&line[..i]).ok().map(str::trim).filter(|p| valid_pane(p)).map(str::to_string);
    let ev: HookEvent = serde_json::from_slice(&line[i + 1..]).ok()?;
    Some((pane, ev))
}

pub fn spool_path(src: &Source) -> PathBuf {
    src.dir.join(SPOOL)
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Polls every source's spool; owns the tail offsets.
#[derive(Default)]
pub struct Engine {
    tailers: HashMap<PathBuf, (String, Tailer)>,
}

impl Engine {
    /// One poll of every spool. Returns the live transitions (replayed history at first sight is applied silently).
    pub fn tick(&mut self, store: &StatusStore, sources: &[Source], now: u64) -> (Vec<Transition>, bool) {
        let mut live = Vec::new();
        let mut changed = false;
        let paths: Vec<PathBuf> = sources.iter().map(spool_path).collect();
        self.tailers.retain(|p, _| paths.contains(p));
        for (src, path) in sources.iter().zip(paths) {
            let (name, t) = self.tailers.entry(path.clone()).or_insert_with(|| (src.name.clone(), Tailer::default()));
            if *name != src.name {
                *name = src.name.clone();
            }
            let replay = !t.primed;
            let mut lines = t.poll(&path);
            lines.extend(t.maybe_rotate(&path, ROTATE_BYTES));
            t.primed = true;
            for l in lines {
                let Some((pane, ev)) = parse_line(&l) else { continue };
                if let Some(tr) = store.apply(&src.name, pane.as_deref(), &ev, now) {
                    changed = true;
                    if !replay {
                        live.push(tr);
                    }
                }
            }
        }
        (live, changed)
    }
}

/// Start the 1 s spool poller (thread). Transitions bump `/api/changes` and may push a notification.
pub fn spawn(st: &AppState) {
    let st = st.clone();
    let r = std::thread::Builder::new().name("cm-status".into()).spawn(move || {
        let mut engine = Engine::default();
        let notifier = notify::Notifier::default();
        loop {
            let cfg = st.index.cfg();
            let (live, changed) = engine.tick(&st.status, &cfg.sources, now_ms());
            if changed {
                st.index.bump_changes();
            }
            for t in &live {
                notifier.on_transition(&st.app_dir, t, now_ms());
            }
            std::thread::sleep(POLL_EVERY);
        }
    });
    if let Err(e) = r {
        tracing::warn!("cannot start status poller: {e}");
    }
}

// ---- routes ----

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/status", get(status_h))
        .route("/api/hooks/status", get(hooks_status_h))
        .route("/api/hooks/install", post(hooks_install_h))
        .route("/api/hooks/uninstall", post(hooks_uninstall_h))
        .route("/api/notify/test", post(notify_test_h))
}

fn json_resp(code: StatusCode, v: serde_json::Value) -> Response {
    (
        code,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
        serde_json::to_vec(&v).unwrap_or_default(),
    )
        .into_response()
}

fn err(code: StatusCode, msg: &str) -> Response {
    json_resp(code, json!({ "error": msg }))
}

async fn blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

fn hooks_json(st: &AppState, detail: bool) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for src in &st.index.cfg().sources {
        let h = crate::hooks::status(src);
        let mut o = json!({ "installed": h.installed, "lastEventMs": st.status.last_event_ms(&src.name) });
        if detail {
            o["settingsPath"] = json!(h.settings_path);
            if let Some(e) = h.error {
                o["error"] = json!(e);
            }
        }
        m.insert(src.name.clone(), o);
    }
    serde_json::Value::Object(m)
}

async fn status_h(State(st): State<AppState>) -> Response {
    blocking(move || {
        json_resp(StatusCode::OK, json!({ "sessions": st.status.sessions_json(), "hooks": hooks_json(&st, false) }))
    })
    .await
}

async fn hooks_status_h(State(st): State<AppState>) -> Response {
    blocking(move || json_resp(StatusCode::OK, json!({ "hooks": hooks_json(&st, true) }))).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceReq {
    source: String,
}

fn hook_action(st: AppState, body: Bytes, install: bool) -> Response {
    if body.len() > 4096 {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
    }
    let r: SourceReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("invalid request: {e}")),
    };
    let Some(src) = st.index.cfg().sources.iter().find(|s| s.name == r.source).cloned() else {
        return err(StatusCode::BAD_REQUEST, "unknown source");
    };
    let res = if install {
        std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| crate::hooks::install(&src, &exe))
    } else {
        crate::hooks::uninstall(&src)
    };
    match res {
        Ok(o) => {
            st.index.bump_changes();
            json_resp(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "source": src.name,
                    "changed": o.changed,
                    "installed": crate::hooks::status(&src).installed,
                    "backup": o.backup.map(|p| p.to_string_lossy().into_owned()),
                }),
            )
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

async fn hooks_install_h(State(st): State<AppState>, body: Bytes) -> Response {
    blocking(move || hook_action(st, body, true)).await
}

async fn hooks_uninstall_h(State(st): State<AppState>, body: Bytes) -> Response {
    blocking(move || hook_action(st, body, false)).await
}

async fn notify_test_h(State(st): State<AppState>, body: Bytes) -> Response {
    if body.len() > 4096 {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
    }
    blocking(move || match notify::send_test(&st.app_dir) {
        Ok(()) => json_resp(StatusCode::OK, json!({ "ok": true })),
        Err(e) => json_resp(StatusCode::OK, json!({ "ok": false, "error": e })),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(name: &str, nt: Option<&str>) -> HookEvent {
        HookEvent {
            session_id: "s1".into(),
            cwd: Some("/home/u/proj".into()),
            hook_event_name: name.into(),
            notification_type: nt.map(str::to_string),
            transcript_path: None,
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cm-status-{tag}-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn append(p: &Path, s: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
    }

    #[test]
    fn state_machine() {
        let st = StatusStore::default();
        assert_eq!(st.name_of("W", "s1"), "unknown");
        assert_eq!(st.apply("W", None, &ev("SessionStart", None), 1).unwrap().to, Status::Idle);
        assert_eq!(st.apply("W", None, &ev("UserPromptSubmit", None), 2).unwrap().to, Status::Running);
        let t = st.apply("W", None, &ev("Notification", Some("permission_prompt")), 3).unwrap();
        assert_eq!((t.to, t.push), (Status::Waiting, Some(PushKind::Permission)));
        // permission granted -> the tool ran -> PostToolUse clears waiting
        assert_eq!(st.apply("W", None, &ev("PostToolUse", None), 4).unwrap().to, Status::Running);
        assert!(st.apply("W", None, &ev("SubagentStop", None), 5).is_none(), "SubagentStop ignored");
        assert_eq!(st.name_of("W", "s1"), "running");
        let t = st.apply("W", None, &ev("Stop", None), 6).unwrap();
        assert_eq!((t.to, t.push), (Status::Done, Some(PushKind::Done)));
        // idle_prompt ~60 s after Stop: no transition, so no second push
        assert!(st.apply("W", None, &ev("Notification", Some("idle_prompt")), 66).is_none());
        assert!(st.apply("W", None, &ev("Notification", None), 67).is_none());
        assert!(st.apply("W", None, &ev("Notification", Some("auth_success")), 68).is_none());
        assert_eq!(st.get("W", "s1").unwrap().since, 6);
        let t = st.apply("W", None, &ev("Notification", Some("elicitation_dialog")), 70).unwrap();
        assert_eq!(t.push, Some(PushKind::Answer));
        assert_eq!(st.apply("W", None, &ev("StopFailure", None), 71).unwrap().to, Status::Failed);
        assert_eq!(st.apply("W", None, &ev("SessionEnd", None), 72).unwrap().to, Status::Idle);
        // another source keeps its own sessions
        assert_eq!(st.name_of("X", "s1"), "unknown");
    }

    #[test]
    fn pane_and_json() {
        let st = StatusStore::default();
        let pane = "0123456789abcdef0123456789abcdef";
        st.apply("W", Some(pane), &ev("UserPromptSubmit", None), 1);
        assert_eq!(st.pane_status(pane), "running");
        assert_eq!(st.pane_status("ffff"), "unknown");
        // later events without a pane id keep the binding
        st.apply("W", None, &ev("Stop", None), 2);
        assert_eq!(st.pane_status(pane), "done");
        let j = st.sessions_json();
        assert_eq!(j["s1"]["status"], "done");
        assert_eq!(j["s1"]["paneId"], pane);
        assert_eq!(j["s1"]["source"], "W");
        assert_eq!(j["s1"]["since"], 2);
        assert!(st.apply("W", None, &HookEvent { session_id: "../x".into(), ..ev("Stop", None) }, 3).is_none());
    }

    #[test]
    fn parse_line_drops_prompt_and_bad_lines() {
        let (pane, e) = parse_line(
            br#"abc123	{"session_id":"s","hook_event_name":"UserPromptSubmit","prompt":"secret code","cwd":"/p"}"#,
        )
        .unwrap();
        assert_eq!(pane.as_deref(), Some("abc123"));
        assert_eq!(e.hook_event_name, "UserPromptSubmit");
        assert!(format!("{e:?}").find("secret").is_none());
        let (pane, _) = parse_line(b"\t{\"session_id\":\"s\",\"hook_event_name\":\"Stop\"}\r").unwrap();
        assert!(pane.is_none());
        assert!(parse_line(b"no tab").is_none());
        assert!(parse_line(b"\t{broken").is_none());
    }

    #[test]
    fn tail_partial_offsets_rotation() {
        let d = tmp("tail");
        let p = d.join(SPOOL);
        let mut t = Tailer::default();
        assert!(t.poll(&p).is_empty(), "missing file");
        append(&p, "a\nb");
        assert_eq!(t.poll(&p), vec![b"a".to_vec()]);
        assert_eq!(t.offset, 3);
        append(&p, "c\nd\n");
        assert_eq!(t.poll(&p), vec![b"bc".to_vec(), b"d".to_vec()], "partial line completed");
        assert!(t.poll(&p).is_empty(), "nothing new");
        // external truncation / replacement: read again from the start
        std::fs::write(&p, "e\n").unwrap();
        assert_eq!(t.poll(&p), vec![b"e".to_vec()]);
        // rotation above the limit keeps one old file and continues on the new one
        append(&p, "f\n");
        assert_eq!(t.poll(&p).len(), 1);
        assert!(t.maybe_rotate(&p, 1).is_empty());
        assert!(!p.exists() && rotated_path(&p).exists());
        assert!(t.poll(&p).is_empty());
        append(&p, "g\n");
        assert_eq!(t.poll(&p), vec![b"g".to_vec()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn engine_replays_history_silently_then_reports_live() {
        let d = tmp("engine");
        let src = Source { name: "W".into(), dir: d.clone(), distro: None, claude: None };
        let p = spool_path(&src);
        append(&p, "\t{\"session_id\":\"old\",\"hook_event_name\":\"Stop\",\"cwd\":\"/x/old\"}\n");
        let store = StatusStore::default();
        let mut e = Engine::default();
        let (live, changed) = e.tick(&store, std::slice::from_ref(&src), 1);
        assert!(live.is_empty() && changed, "history applied without pushes");
        assert_eq!(store.name_of("W", "old"), "done");
        append(&p, "\t{\"session_id\":\"new\",\"hook_event_name\":\"Stop\",\"cwd\":\"/x/new\"}\n");
        let (live, _) = e.tick(&store, std::slice::from_ref(&src), 2);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].push, Some(PushKind::Done));
        assert_eq!(store.last_event_ms("W"), Some(2));
        let _ = std::fs::remove_dir_all(&d);
    }

    mod http {
        use super::*;
        use axum::{body::Body, http::Request, middleware};
        use serde_json::Value;
        use tower::ServiceExt;

        const PORT: u16 = 41377;
        const TOK: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        async fn call(app: &Router, method: &str, uri: &str, body: Option<&str>, token: bool) -> (u16, Value) {
            let mut b = Request::builder().method(method).uri(uri).header("host", format!("127.0.0.1:{PORT}"));
            if token {
                b = b.header("x-cm-token", TOK);
            }
            if body.is_some() {
                b = b.header("content-type", "application/json");
            }
            let req = b.body(body.map(|s| Body::from(s.to_string())).unwrap_or_else(Body::empty)).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let code = resp.status().as_u16();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24).await.unwrap();
            (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn spool_to_status_changes_and_push() {
            let root = tmp("http");
            let claude = root.join(".claude");
            let app_dir = root.join("app");
            std::fs::create_dir_all(claude.join("projects/p")).unwrap();
            std::fs::create_dir_all(&app_dir).unwrap();
            std::fs::write(claude.join("projects/p/sess-1.jsonl"), "{\"type\":\"user\",\"cwd\":\"/w/proj\"}\n")
                .unwrap();
            // the poller primes on an empty spool, so everything appended below is live
            std::fs::write(claude.join(SPOOL), "").unwrap();
            let (server, rx) = crate::notify::tests::mock_ntfy();
            std::fs::write(
                app_dir.join(crate::notify::NOTIFY_FILE),
                serde_json::to_vec(&json!({ "enabled": true, "server": server, "topic": "t0p1c" })).unwrap(),
            )
            .unwrap();
            std::fs::write(app_dir.join("ui.json"), r#"{"lang":"en"}"#).unwrap();
            let cfg = Arc::new(crate::state::Config {
                sources: vec![Source { name: "Fake".into(), dir: claude.clone(), distro: None, claude: None }],
                port: PORT,
            });
            let st = AppState {
                cfg: cfg.clone(),
                token: Arc::new(TOK.to_string()),
                port: PORT,
                app_dir: app_dir.clone(),
                index: crate::index::Index::new(cfg.clone(), app_dir.clone()),
                terms: crate::term::TermManager::new(cfg),
                status: StatusStore::new(),
            };
            st.index.start_scan();
            while st.index.is_scanning() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            spawn(&st);
            let app = Router::new()
                .merge(router())
                .merge(crate::api::router())
                .merge(crate::settings::router())
                .layer(middleware::from_fn_with_state(st.clone(), crate::security::guard))
                .with_state(st.clone());

            assert_eq!(call(&app, "GET", "/api/status", None, false).await.0, 403, "cookie or token needed");
            assert_eq!(call(&app, "POST", "/api/hooks/install", Some(r#"{"source":"Fake"}"#), false).await.0, 403);
            let (code, s) = call(&app, "GET", "/api/sessions", None, true).await;
            assert_eq!(code, 200);
            assert_eq!(s["sessions"][0]["agentStatus"], "unknown");
            assert_eq!(s["sessions"][0]["status"], "active", "the archive status is untouched");

            // hooks install / status / uninstall on the fake .claude dir
            let (code, v) = call(&app, "POST", "/api/hooks/install", Some(r#"{"source":"Fake"}"#), true).await;
            assert_eq!((code, v["installed"].as_bool(), v["changed"].as_bool()), (200, Some(true), Some(true)), "{v}");
            let (_, v) = call(&app, "GET", "/api/hooks/status", None, true).await;
            assert_eq!(v["hooks"]["Fake"]["installed"], true);
            assert!(v["hooks"]["Fake"]["settingsPath"].as_str().unwrap().ends_with("settings.json"));
            let (code, _) = call(&app, "POST", "/api/hooks/install", Some(r#"{"source":"Nope"}"#), true).await;
            assert_eq!(code, 400);

            let (_, c0) = call(&app, "GET", "/api/changes", None, true).await;
            let t0 = std::time::Instant::now();
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).open(claude.join(SPOOL)).unwrap();
                let pane = "00112233445566778899aabbccddeeff";
                f.write_all(
                    format!(
                        "{pane}\t{{\"session_id\":\"sess-1\",\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"SECRET\",\"cwd\":\"/w/proj\"}}\n\t{{\"session_id\":\"sess-1\",\"hook_event_name\":\"Stop\",\"cwd\":\"/w/proj\"}}\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
            let (head, body) = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .expect("push reached the mock ntfy");
            // 1 s spool poll + POST; the bound is loose because the full suite runs tests in parallel on loaded CI
            // runners (the product target is 10 s; a typical run is well under 2 s).
            assert!(t0.elapsed() < Duration::from_secs(6), "append -> POST took {:?}", t0.elapsed());
            assert!(head.starts_with("POST /t0p1c "));
            assert!(head.to_ascii_lowercase().contains("title: proj: done"), "{head}");
            assert!(!head.contains("SECRET") && !body.contains("SECRET"));

            let (_, v) = call(&app, "GET", "/api/status", None, true).await;
            assert_eq!(v["sessions"]["sess-1"]["status"], "done", "{v}");
            assert_eq!(v["sessions"]["sess-1"]["source"], "Fake");
            assert_eq!(v["sessions"]["sess-1"]["cwd"], "/w/proj");
            assert_eq!(v["sessions"]["sess-1"]["paneId"], "00112233445566778899aabbccddeeff");
            assert_eq!(v["hooks"]["Fake"]["installed"], true);
            assert!(v["hooks"]["Fake"]["lastEventMs"].as_u64().is_some());
            let (_, c1) = call(&app, "GET", "/api/changes", None, true).await;
            assert!(c1["gen"].as_u64() > c0["gen"].as_u64());
            let (_, s) = call(&app, "GET", "/api/sessions", None, true).await;
            assert_eq!(s["sessions"][0]["agentStatus"], "done");

            // settings: notify present, token masked
            let put = r#"{"notify":{"token":"tk_live_secret"}}"#;
            let (code, v) = call(&app, "PUT", "/api/settings", Some(put), true).await;
            assert_eq!(code, 200, "{v}");
            assert_eq!(v["notify"]["token"], crate::notify::TOKEN_MASK);
            assert_eq!(v["notify"]["topic"], "t0p1c");
            assert!(!v.to_string().contains("tk_live_secret"));
            let (code, _) = call(&app, "PUT", "/api/settings", Some(r#"{"notify":{"topic":"a b"}}"#), true).await;
            assert_eq!(code, 400);

            let (code, v) = call(&app, "POST", "/api/hooks/uninstall", Some(r#"{"source":"Fake"}"#), true).await;
            assert_eq!((code, v["installed"].as_bool()), (200, Some(false)));
            assert!(v["backup"].as_str().is_some());
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
