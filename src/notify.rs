//! M3 phone notifications: settings (`<app_dir>/notify.json`), fixed templates, throttle and the ntfy channel.
//!
//! Payloads carry only the project name (last component of the session's cwd), the status and one fixed line.
//! Hook message text is never forwarded: templates take nothing but the project name.
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::status::{Status, Transition};

pub const NOTIFY_FILE: &str = "notify.json";
/// Shown instead of a stored access token; sending it back keeps the stored token.
pub const TOKEN_MASK: &str = "********";
pub const THROTTLE_MS: u64 = 30_000;
const TOPIC_LEN: usize = 32;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushKind {
    Done,
    Permission,
    Answer,
    Failed,
    Test,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct NotifyEvents {
    #[serde(default = "yes")]
    pub done: bool,
    #[serde(default = "yes")]
    pub waiting: bool,
    #[serde(default = "yes")]
    pub failed: bool,
}
fn yes() -> bool {
    true
}
impl Default for NotifyEvents {
    fn default() -> Self {
        NotifyEvents { done: true, waiting: true, failed: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct NotifySettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_channel")]
    pub channel: String,
    #[serde(default = "d_server")]
    pub server: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default)]
    pub events: NotifyEvents,
    #[serde(default)]
    pub desktop: bool,
}
fn d_channel() -> String {
    "ntfy".into()
}
fn d_server() -> String {
    "https://ntfy.sh".into()
}
impl Default for NotifySettings {
    fn default() -> Self {
        NotifySettings {
            enabled: false,
            channel: d_channel(),
            server: d_server(),
            topic: String::new(),
            token: None,
            events: NotifyEvents::default(),
            desktop: false,
        }
    }
}

/// PUT /api/settings `notify` patch: omitted keys stay as they are. `topic: ""` generates a new topic;
/// `token`: omitted or the mask = keep, `""` = remove, anything else = replace.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyPatch {
    pub enabled: Option<bool>,
    pub channel: Option<String>,
    pub server: Option<String>,
    pub topic: Option<String>,
    pub token: Option<String>,
    pub events: Option<NotifyEvents>,
    pub desktop: Option<bool>,
}

pub fn random_topic() -> String {
    const CS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut r = rand::thread_rng();
    (0..TOPIC_LEN).map(|_| CS[r.gen_range(0..CS.len())] as char).collect()
}

fn valid_topic(t: &str) -> bool {
    (1..=64).contains(&t.len()) && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn valid_server(s: &str) -> bool {
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://"));
    s.len() <= 256
        && rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/'))
        && !s.chars().any(|c| c.is_control() || c.is_whitespace() || c == '?' || c == '#')
}

impl NotifySettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.channel != "ntfy" {
            return Err("notify.channel must be \"ntfy\"".into());
        }
        if !valid_server(&self.server) {
            return Err("notify.server must be an http(s) URL without query".into());
        }
        if !valid_topic(&self.topic) {
            return Err("notify.topic: 1..=64 chars of A-Z a-z 0-9 - _".into());
        }
        if let Some(t) = &self.token {
            if t.is_empty() || t.len() > 512 || !t.bytes().all(|c| c.is_ascii_graphic()) {
                return Err("notify.token is invalid".into());
            }
        }
        Ok(())
    }

    pub fn apply(&mut self, p: NotifyPatch) -> Result<(), String> {
        if let Some(v) = p.enabled {
            self.enabled = v;
        }
        if let Some(v) = p.channel {
            self.channel = v;
        }
        if let Some(v) = p.server {
            self.server = v.trim().trim_end_matches('/').to_string();
        }
        if let Some(v) = p.topic {
            self.topic = if v.trim().is_empty() { random_topic() } else { v.trim().to_string() };
        }
        match p.token.as_deref() {
            None | Some(TOKEN_MASK) => {}
            Some("") => self.token = None,
            Some(t) => self.token = Some(t.to_string()),
        }
        if let Some(v) = p.events {
            self.events = v;
        }
        if let Some(v) = p.desktop {
            self.desktop = v;
        }
        self.validate()
    }

    /// JSON for the UI: the token is never returned, only `"********"` when one is stored.
    pub fn masked(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["token"] = match self.token {
            Some(_) => TOKEN_MASK.into(),
            None => serde_json::Value::Null,
        };
        v["tokenSet"] = self.token.is_some().into();
        v
    }
}

/// Load `notify.json`; a missing topic is generated and persisted (so it stays stable).
pub fn load(app_dir: &Path) -> NotifySettings {
    let file = app_dir.join(NOTIFY_FILE);
    let mut s: NotifySettings =
        std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if !valid_topic(&s.topic) {
        s.topic = random_topic();
        let _ = save(app_dir, &s);
    }
    if s.validate().is_err() {
        let topic = s.topic.clone();
        s = NotifySettings { topic, ..Default::default() };
    }
    s
}

pub fn save(app_dir: &Path, s: &NotifySettings) -> std::io::Result<()> {
    crate::config::write_atomic(&app_dir.join(NOTIFY_FILE), &serde_json::to_vec_pretty(s).unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Payload {
    pub title: String,
    pub body: String,
    pub tags: &'static str,
    pub priority: u8,
}

/// Last path component of a cwd (`/` or `\`), without control chars, at most 48 chars.
pub fn project_of(cwd: Option<&str>) -> String {
    let base = cwd
        .unwrap_or("")
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect::<String>();
    if base.trim().is_empty() {
        "claude".into()
    } else {
        base
    }
}

/// The only texts ever pushed. `project` is the sole variable part.
pub fn template(kind: PushKind, project: &str, lang: &str) -> Payload {
    let vi = lang == "vi";
    let (status, body, tags, priority) = match (kind, vi) {
        (PushKind::Done, false) => ("done", "Claude Code finished.", "white_check_mark", 3),
        (PushKind::Done, true) => ("đã xong", "Claude Code đã chạy xong.", "white_check_mark", 3),
        (PushKind::Permission, false) => ("needs permission", "Claude Code is waiting for permission.", "lock", 4),
        (PushKind::Permission, true) => ("cần cấp quyền", "Claude Code đang chờ cấp quyền.", "lock", 4),
        (PushKind::Answer, false) => ("needs your answer", "Claude Code is waiting for your answer.", "question", 4),
        (PushKind::Answer, true) => ("cần bạn trả lời", "Claude Code đang chờ bạn trả lời.", "question", 4),
        (PushKind::Failed, false) => ("failed", "Claude Code stopped with an error.", "x", 4),
        (PushKind::Failed, true) => ("lỗi", "Claude Code dừng do lỗi.", "x", 4),
        (PushKind::Test, false) => ("test", "Test notification.", "bell", 3),
        (PushKind::Test, true) => ("thử", "Thông báo thử.", "bell", 3),
    };
    Payload { title: format!("{project}: {status}"), body: body.into(), tags, priority }
}

/// A push channel (ntfy today; others later).
pub trait Channel {
    fn send(&self, p: &Payload) -> Result<(), String>;
}

pub struct Ntfy {
    pub server: String,
    pub topic: String,
    pub token: Option<String>,
}

/// HTTP header values must be ASCII: non-ASCII titles use RFC 2047 (`=?UTF-8?B?..?=`), which ntfy decodes.
fn header_value(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    format!("=?UTF-8?B?{}?=", base64(s.as_bytes()))
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Channel for Ntfy {
    fn send(&self, p: &Payload) -> Result<(), String> {
        let url = format!("{}/{}", self.server.trim_end_matches('/'), self.topic);
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(SEND_TIMEOUT)).http_status_as_error(false).build().into();
        let mut req = agent
            .post(&url)
            .header("Title", header_value(&p.title))
            .header("Tags", p.tags)
            .header("Priority", p.priority.to_string());
        if let Some(t) = &self.token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        tracing::debug!(title = %p.title, body = %p.body, tags = p.tags, priority = p.priority, "push");
        let resp = req.send(p.body.as_bytes()).map_err(|e| format!("ntfy: {e}"))?;
        let code = resp.status().as_u16();
        if (200..300).contains(&code) {
            Ok(())
        } else if (code == 401 || code == 403) && self.token.is_some() {
            Err(format!(
                "ntfy answered HTTP {code}: the access token was rejected. Public ntfy.sh topics need no token; clear it in Settings."
            ))
        } else if code == 401 || code == 403 {
            Err(format!(
                "ntfy answered HTTP {code}: this topic is protected on the server; pick another topic or set a token."
            ))
        } else if code == 429 {
            Err("ntfy answered HTTP 429: rate limited, try again in a minute.".into())
        } else {
            Err(format!("ntfy answered HTTP {code}"))
        }
    }
}

fn channel_of(s: &NotifySettings) -> Ntfy {
    Ntfy { server: s.server.clone(), topic: s.topic.clone(), token: s.token.clone() }
}

fn lang(app_dir: &Path) -> String {
    crate::settings::load_ui(app_dir).lang
}

/// Throttle + settings gate in front of the channel.
#[derive(Default)]
pub struct Notifier {
    last: Mutex<HashMap<(String, String), u64>>,
}

impl Notifier {
    /// The payload to push for a transition, if any (enabled, event switched on, not throttled). Records the push.
    pub fn decide(&self, s: &NotifySettings, t: &Transition, lang: &str, now: u64) -> Option<Payload> {
        let kind = t.push?;
        let wanted = match t.to {
            Status::Done => s.events.done,
            Status::Waiting => s.events.waiting,
            Status::Failed => s.events.failed,
            _ => false,
        };
        if !s.enabled || !wanted {
            return None;
        }
        let key = (t.source.clone(), t.session_id.clone());
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.get(&key).is_some_and(|&ms| now.saturating_sub(ms) < THROTTLE_MS) {
            return None;
        }
        last.insert(key, now);
        if last.len() > 5000 {
            last.retain(|_, ms| now.saturating_sub(*ms) < THROTTLE_MS);
        }
        Some(template(kind, &project_of(t.cwd.as_deref()), lang))
    }

    /// Called by the status poller; the HTTP POST runs on its own thread so polling never waits for the network.
    pub fn on_transition(&self, app_dir: &Path, t: &Transition, now: u64) {
        if t.push.is_none() {
            return;
        }
        let s = load(app_dir);
        let Some(p) = self.decide(&s, t, &lang(app_dir), now) else { return };
        let ch = channel_of(&s);
        let _ = std::thread::Builder::new().name("cm-push".into()).spawn(move || {
            if let Err(e) = ch.send(&p) {
                tracing::warn!("push failed: {e}");
            }
        });
    }
}

/// POST /api/notify/test: one fixed test message, sent even when notifications are disabled.
pub fn send_test(app_dir: &Path) -> Result<(), String> {
    let s = load(app_dir);
    channel_of(&s).send(&template(PushKind::Test, "claude-manager", &lang(app_dir)))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read as _, Write as _};

    /// Minimal local HTTP server standing in for ntfy: records (request line + headers, body), answers 200.
    pub fn mock_ntfy() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
                let _ = tx.send((head, String::from_utf8_lossy(&body).into_owned()));
            }
        });
        (url, rx)
    }

    fn tr(to: Status, push: PushKind, sid: &str) -> Transition {
        Transition {
            source: "W".into(),
            session_id: sid.into(),
            to,
            push: Some(push),
            cwd: Some("/home/u/my-proj".into()),
        }
    }

    #[test]
    fn templates_are_fixed() {
        for lang in ["en", "vi"] {
            for k in [PushKind::Done, PushKind::Permission, PushKind::Answer, PushKind::Failed, PushKind::Test] {
                let p = template(k, "PROJ", lang);
                assert!(p.title.starts_with("PROJ: "));
                // the only variable part is the project: removing it leaves a known constant
                let again = template(k, "OTHER", lang);
                assert_eq!(p.title.replacen("PROJ", "", 1), again.title.replacen("OTHER", "", 1));
                assert_eq!(p.body, again.body);
                assert!(!p.body.contains("PROJ"));
            }
        }
        assert_eq!(template(PushKind::Done, "x", "en").title, "x: done");
        assert_eq!(template(PushKind::Permission, "x", "en").title, "x: needs permission");
        assert_eq!(template(PushKind::Answer, "x", "en").title, "x: needs your answer");
        assert_eq!(template(PushKind::Failed, "x", "en").title, "x: failed");
        assert_eq!(project_of(Some(r"C:\work\repo\")), "repo");
        assert_eq!(project_of(Some("/home/u/a\u{7}b")), "ab");
        assert_eq!(project_of(None), "claude");
    }

    #[test]
    fn throttle_and_gates() {
        let n = Notifier::default();
        let mut s = NotifySettings { topic: "t".into(), ..Default::default() };
        assert!(n.decide(&s, &tr(Status::Done, PushKind::Done, "a"), "en", 0).is_none(), "disabled");
        s.enabled = true;
        let p = n.decide(&s, &tr(Status::Done, PushKind::Done, "a"), "en", 1000).unwrap();
        assert_eq!(p.title, "my-proj: done");
        assert!(n.decide(&s, &tr(Status::Waiting, PushKind::Permission, "a"), "en", 20_000).is_none(), "30 s");
        assert!(n.decide(&s, &tr(Status::Waiting, PushKind::Permission, "b"), "en", 20_000).is_some(), "per session");
        assert!(n.decide(&s, &tr(Status::Failed, PushKind::Failed, "a"), "en", 31_001).is_some());
        s.events.done = false;
        assert!(n.decide(&s, &tr(Status::Done, PushKind::Done, "c"), "en", 0).is_none(), "event off");
    }

    #[test]
    fn token_masking_and_patch() {
        let mut s = NotifySettings { topic: random_topic(), ..Default::default() };
        assert_eq!(s.topic.len(), 32);
        assert!(s.validate().is_ok());
        s.apply(NotifyPatch { token: Some("tk_secret".into()), ..Default::default() }).unwrap();
        let m = s.masked();
        assert_eq!(m["token"], TOKEN_MASK);
        assert_eq!(m["tokenSet"], true);
        assert!(!m.to_string().contains("tk_secret"));
        // the mask sent back keeps the token; "" removes it
        s.apply(NotifyPatch { token: Some(TOKEN_MASK.into()), ..Default::default() }).unwrap();
        assert_eq!(s.token.as_deref(), Some("tk_secret"));
        let old = s.topic.clone();
        s.apply(NotifyPatch { topic: Some(String::new()), token: Some(String::new()), ..Default::default() }).unwrap();
        assert!(s.token.is_none() && s.topic != old && s.topic.len() == 32);
        assert_eq!(s.masked()["token"], serde_json::Value::Null);
        assert!(s.clone().apply(NotifyPatch { server: Some("ftp://x".into()), ..Default::default() }).is_err());
        assert!(s.clone().apply(NotifyPatch { topic: Some("a/b".into()), ..Default::default() }).is_err());
        assert!(s
            .clone()
            .apply(NotifyPatch { server: Some("http://127.0.0.1:9/".into()), ..Default::default() })
            .is_ok());
    }

    #[test]
    fn load_generates_and_persists_topic() {
        let d = std::env::temp_dir().join(format!("cm-notify-{}-{}", std::process::id(), crate::status::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        let a = load(&d);
        assert_eq!(a.topic.len(), 32);
        assert!(!a.enabled);
        assert_eq!(load(&d).topic, a.topic, "stable");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rfc2047_and_ntfy_post() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(header_value("abc"), "abc");
        assert!(header_value("đã").starts_with("=?UTF-8?B?"));
        let (url, rx) = mock_ntfy();
        let ch = Ntfy { server: url, topic: "topic_1".into(), token: Some("tk".into()) };
        ch.send(&template(PushKind::Done, "proj", "en")).unwrap();
        let (head, body) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("POST /topic_1 "), "{head}");
        let h = head.to_ascii_lowercase();
        assert!(h.contains("title: proj: done") && h.contains("tags: white_check_mark"));
        assert!(h.contains("priority: 3") && h.contains("authorization: bearer tk"));
        assert_eq!(body, "Claude Code finished.");
    }
}
