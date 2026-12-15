//! M3 hook install / uninstall in a source's `settings.json`, and the `claude-manager hook` CLI.
//!
//! Only entries whose command is claude-manager's (contains `cm-events.jsonl` or `claude-manager.exe hook`) are
//! added or removed; every other hook and setting is kept, in its original key order. A timestamped backup is
//! written before any change and the new file replaces the old one atomically.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::{Map, Value};

use crate::state::Source;
use crate::status::SPOOL;

/// Hook events claude-manager listens to (SubagentStop is ignored by the state machine, so not installed).
pub const EVENTS: [&str; 7] =
    ["SessionStart", "UserPromptSubmit", "PostToolUse", "Notification", "Stop", "StopFailure", "SessionEnd"];
const BACKUP_TAG: &str = ".cm-backup-";
const KEEP_BACKUPS: usize = 10;
/// Hook JSON on stdin above this is not a hook event we care about.
const MAX_STDIN: u64 = 64 * 1024 * 1024;

/// The whole line is built first and written with one printf, so concurrent hooks do not interleave inside a line.
/// `exit 0` keeps a missing directory from showing up as a hook error in Claude Code.
pub const SH_COMMAND: &str = r#"sh -c 'l=$(tr -d "\n"); printf "%s\t%s\n" "$CM_PANE_ID" "$l" >> "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/cm-events.jsonl" 2>/dev/null; exit 0'"#;

/// JSON value that keeps object key order. serde_json's `Value` sorts keys (the crate is built without
/// `preserve_order`, which would change other modules' output), and rewriting the user's settings.json in another
/// order would be a needless diff.
#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Num(serde_json::Number),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

static NULL: J = J::Null;

impl J {
    pub fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(m) => m.iter().find(|(x, _)| x == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Vec<J>> {
        match self {
            J::Arr(a) => Some(a),
            _ => None,
        }
    }
    fn obj(v: Vec<(&str, J)>) -> J {
        J::Obj(v.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

impl std::ops::Index<&str> for J {
    type Output = J;
    fn index(&self, k: &str) -> &J {
        self.get(k).unwrap_or(&NULL)
    }
}

impl std::ops::Index<usize> for J {
    type Output = J;
    fn index(&self, i: usize) -> &J {
        self.as_array().and_then(|a| a.get(i)).unwrap_or(&NULL)
    }
}

impl PartialEq<&str> for J {
    fn eq(&self, o: &&str) -> bool {
        self.as_str() == Some(*o)
    }
}

impl<'de> Deserialize<'de> for J {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<J, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = J;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E>(self) -> Result<J, E> {
                Ok(J::Null)
            }
            fn visit_bool<E>(self, b: bool) -> Result<J, E> {
                Ok(J::Bool(b))
            }
            fn visit_u64<E>(self, n: u64) -> Result<J, E> {
                Ok(J::Num(n.into()))
            }
            fn visit_i64<E>(self, n: i64) -> Result<J, E> {
                Ok(J::Num(n.into()))
            }
            fn visit_f64<E>(self, n: f64) -> Result<J, E> {
                Ok(serde_json::Number::from_f64(n).map(J::Num).unwrap_or(J::Null))
            }
            fn visit_str<E>(self, s: &str) -> Result<J, E> {
                Ok(J::Str(s.to_string()))
            }
            fn visit_string<E>(self, s: String) -> Result<J, E> {
                Ok(J::Str(s))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<J, A::Error> {
                let mut v = Vec::new();
                while let Some(x) = a.next_element()? {
                    v.push(x);
                }
                Ok(J::Arr(v))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<J, A::Error> {
                let mut m: Vec<(String, J)> = Vec::new();
                while let Some((k, v)) = a.next_entry::<String, J>()? {
                    // duplicate key: the last one wins, as in serde_json
                    match m.iter_mut().find(|(x, _)| *x == k) {
                        Some(e) => e.1 = v,
                        None => m.push((k, v)),
                    }
                }
                Ok(J::Obj(m))
            }
        }
        d.deserialize_any(V)
    }
}

impl Serialize for J {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            J::Null => s.serialize_unit(),
            J::Bool(b) => s.serialize_bool(*b),
            J::Num(n) => n.serialize(s),
            J::Str(x) => s.serialize_str(x),
            J::Arr(a) => {
                let mut q = s.serialize_seq(Some(a.len()))?;
                for x in a {
                    q.serialize_element(x)?;
                }
                q.end()
            }
            J::Obj(m) => {
                let mut q = s.serialize_map(Some(m.len()))?;
                for (k, v) in m {
                    q.serialize_entry(k, v)?;
                }
                q.end()
            }
        }
    }
}

/// `m[k]`, inserted at the end with `d()` when missing.
fn entry<'a>(m: &'a mut Vec<(String, J)>, k: &str, d: impl FnOnce() -> J) -> &'a mut J {
    let i = match m.iter().position(|(x, _)| x == k) {
        Some(i) => i,
        None => {
            m.push((k.to_string(), d()));
            m.len() - 1
        }
    };
    &mut m[i].1
}

/// Command for a source: `sh` for WSL (and any non-Windows host), the native subcommand on Windows.
pub fn command_for(src: &Source, exe: &Path) -> Result<String, String> {
    if src.distro.is_some() || !cfg!(windows) {
        return Ok(SH_COMMAND.to_string());
    }
    let p = exe.to_string_lossy();
    if p.is_empty() || p.chars().any(|c| c.is_control() || matches!(c, '"' | '$' | '`' | '%')) {
        return Err("the claude-manager path cannot be used in a hook command".into());
    }
    Ok(format!("\"{p}\" hook"))
}

pub fn is_ours(cmd: &str) -> bool {
    cmd.contains(SPOOL) || cmd.contains("claude-manager.exe hook") || cmd.contains("claude-manager.exe\" hook")
}

fn settings_path(src: &Source) -> PathBuf {
    src.dir.join("settings.json")
}

fn is_our_hook(h: &J) -> bool {
    h.get("command").and_then(J::as_str).is_some_and(is_ours)
}

/// Remove our hooks from one event's group list; groups left empty by that are dropped. True when changed.
fn strip_ours(groups: &mut Vec<J>) -> bool {
    let before = groups.len();
    let mut changed = false;
    groups.retain_mut(|g| {
        let J::Obj(m) = g else { return true };
        let Some((_, J::Arr(hs))) = m.iter_mut().find(|(k, _)| k == "hooks") else { return true };
        let n = hs.len();
        hs.retain(|h| !is_our_hook(h));
        changed |= hs.len() != n;
        !(hs.is_empty() && n > 0)
    });
    changed || groups.len() != before
}

fn our_group(cmd: &str) -> J {
    let hook = J::obj(vec![
        ("type", J::Str("command".into())),
        ("command", J::Str(cmd.into())),
        ("timeout", J::Num(10.into())),
    ]);
    J::obj(vec![("hooks", J::Arr(vec![hook]))])
}

fn our_hooks(groups: &[J]) -> impl Iterator<Item = &J> {
    groups.iter().flat_map(|g| g.get("hooks").and_then(J::as_array).into_iter().flatten()).filter(|h| is_our_hook(h))
}

/// Add our entry to every event (idempotent). True when the value changed.
pub fn install_value(settings: &mut J, cmd: &str) -> Result<bool, String> {
    let original = settings.clone();
    let J::Obj(root) = settings else { return Err("settings.json is not a JSON object".into()) };
    let J::Obj(hooks) = entry(root, "hooks", || J::Obj(vec![])) else {
        return Err("settings.json: \"hooks\" is not an object".into());
    };
    for ev in EVENTS {
        let J::Arr(groups) = entry(hooks, ev, || J::Arr(vec![])) else {
            return Err(format!("settings.json: hooks.{ev} is not an array"));
        };
        let ours: Vec<&J> = our_hooks(groups).collect();
        if ours.len() == 1 && ours[0]["command"] == cmd {
            continue;
        }
        strip_ours(groups);
        groups.push(our_group(cmd));
    }
    Ok(*settings != original)
}

/// Remove our entries from every event; events (and `hooks`) emptied by that are dropped. True when changed.
pub fn uninstall_value(settings: &mut J) -> Result<bool, String> {
    let J::Obj(root) = settings else { return Err("settings.json is not a JSON object".into()) };
    let Some(hi) = root.iter().position(|(k, _)| k == "hooks") else { return Ok(false) };
    let J::Obj(hooks) = &mut root[hi].1 else { return Ok(false) };
    let mut changed = false;
    for i in (0..hooks.len()).rev() {
        if let J::Arr(groups) = &mut hooks[i].1 {
            if strip_ours(groups) {
                changed = true;
                if groups.is_empty() {
                    hooks.remove(i);
                }
            }
        }
    }
    if changed && hooks.is_empty() {
        root.remove(hi);
    }
    Ok(changed)
}

/// Every listened event carries one of our hooks.
pub fn installed_value(settings: &J) -> bool {
    let Some(hooks) = settings.get("hooks") else { return false };
    EVENTS.iter().all(|ev| hooks.get(ev).and_then(J::as_array).is_some_and(|gs| our_hooks(gs).next().is_some()))
}

pub struct HookStatus {
    pub installed: bool,
    pub settings_path: String,
    pub error: Option<String>,
}

/// None when the file does not exist.
fn read_settings(path: &Path) -> Result<Option<J>, String> {
    match std::fs::read(path) {
        Ok(b) if b.iter().all(u8::is_ascii_whitespace) => Ok(Some(J::Obj(vec![]))),
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| format!("{} is not valid JSON ({e}); not touched", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

pub fn status(src: &Source) -> HookStatus {
    let path = settings_path(src);
    let (installed, error) = match read_settings(&path) {
        Ok(v) => (v.as_ref().is_some_and(installed_value), None),
        Err(e) => (false, Some(e)),
    };
    HookStatus { installed, settings_path: path.to_string_lossy().into_owned(), error }
}

pub struct Outcome {
    pub changed: bool,
    pub backup: Option<PathBuf>,
}

fn backup(path: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
    let b = path.with_file_name(format!("{name}{BACKUP_TAG}{stamp}"));
    std::fs::copy(path, &b).map_err(|e| format!("cannot back up {}: {e}", path.display()))?;
    // keep only the newest backups (names sort by time)
    if let Some(dir) = path.parent() {
        let prefix = format!("{name}{BACKUP_TAG}");
        let mut olds: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        olds.sort();
        let n = olds.len().saturating_sub(KEEP_BACKUPS);
        for o in &olds[..n] {
            let _ = std::fs::remove_file(o);
        }
    }
    Ok(b)
}

fn edit(src: &Source, f: impl FnOnce(&mut J) -> Result<bool, String>) -> Result<Outcome, String> {
    if !src.dir.is_dir() {
        return Err(format!("{} does not exist", src.dir.display()));
    }
    let path = settings_path(src);
    let existing = read_settings(&path)?;
    let mut v = existing.clone().unwrap_or(J::Obj(vec![]));
    if !f(&mut v)? {
        return Ok(Outcome { changed: false, backup: None });
    }
    let backup = match existing {
        Some(_) => Some(backup(&path)?),
        None => None,
    };
    let mut bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    crate::config::write_atomic(&path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(Outcome { changed: true, backup })
}

pub fn install(src: &Source, exe: &Path) -> Result<Outcome, String> {
    let cmd = command_for(src, exe)?;
    edit(src, |v| install_value(v, &cmd))
}

pub fn uninstall(src: &Source) -> Result<Outcome, String> {
    edit(src, uninstall_value)
}

// ---- `claude-manager hook` ----

fn spool_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".claude"))
}

/// The spool line for one hook JSON: only the fields the reader uses are kept, so tool output and prompts never
/// reach the spool from the Windows hook.
pub fn spool_line(pane: Option<&str>, raw: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let mut m = Map::new();
    for k in ["session_id", "cwd", "hook_event_name", "notification_type", "transcript_path"] {
        if let Some(x) = v.get(k).filter(|x| x.is_string()) {
            m.insert(k.to_string(), x.clone());
        }
    }
    m.get("session_id")?;
    m.get("hook_event_name")?;
    let pane = pane.filter(|p| p.len() <= 64 && p.bytes().all(|c| c.is_ascii_hexdigit())).unwrap_or("");
    Some(format!("{pane}\t{}\n", Value::Object(m)))
}

fn append_hook() -> Option<()> {
    let mut raw = Vec::new();
    std::io::stdin().take(MAX_STDIN).read_to_end(&mut raw).ok()?;
    let pane = std::env::var("CM_PANE_ID").ok();
    let line = spool_line(pane.as_deref(), &raw)?;
    let dir = spool_dir().filter(|d| d.is_dir())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(SPOOL)).ok()?;
    // one write per line: appends from concurrent hooks stay whole
    f.write_all(line.as_bytes()).ok()
}

/// `claude-manager hook`: append stdin's hook JSON to the spool. Never fails, never blocks Claude Code.
pub fn run_hook() -> ! {
    let _ = std::panic::catch_unwind(append_hook);
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(dir: &Path) -> Source {
        Source { name: "W".into(), dir: dir.to_path_buf(), distro: Some("U".into()), claude: None }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cm-hooks-{tag}-{}-{}", std::process::id(), crate::status::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn j(s: &str) -> J {
        serde_json::from_str(s).unwrap()
    }

    fn mixed() -> J {
        let ours = serde_json::to_string(SH_COMMAND).unwrap();
        j(&format!(
            r#"{{"hooks":{{"Stop":[{{"hooks":[{{"type":"command","command":"x.sh"}},{{"type":"command","command":{ours}}}]}}]}}}}"#
        ))
    }

    #[test]
    fn install_is_idempotent_and_keeps_other_hooks() {
        let others = r#"{
            "Stop": [{ "hooks": [{ "type": "command", "command": "notify-send hi" }] }],
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "guard.sh" }] }]
        }"#;
        let mut v = j(&format!(r#"{{ "model": "opus", "hooks": {others}, "zeta": {{ "b": 1, "a": 2.5 }} }}"#));
        assert!(install_value(&mut v, SH_COMMAND).unwrap());
        assert!(installed_value(&v));
        let once = v.clone();
        assert!(!install_value(&mut v, SH_COMMAND).unwrap(), "second install changes nothing");
        assert_eq!(v, once);
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "notify-send hi");
        assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard.sh");
        // the user's key order is kept, nested objects included
        let out = serde_json::to_string(&v).unwrap();
        assert!(out.starts_with(r#"{"model":"opus","hooks":{"Stop":"#), "{out}");
        assert!(out.ends_with(r#""zeta":{"b":1,"a":2.5}}"#), "{out}");
        assert!(out.contains(r#"{"matcher":"Bash","hooks":[{"type":"command","command":"guard.sh"}]}"#));
        // a moved exe replaces the old entry instead of adding a second one
        assert!(install_value(&mut v, "\"C:\\new\\claude-manager.exe\" hook").unwrap());
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert!(uninstall_value(&mut v).unwrap());
        assert!(!installed_value(&v));
        assert_eq!(v["hooks"], j(others));
        assert!(!uninstall_value(&mut v).unwrap());
        // a group mixing ours with a foreign hook keeps the foreign one
        let mut m = mixed();
        assert!(uninstall_value(&mut m).unwrap());
        assert_eq!(m["hooks"]["Stop"][0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(m["hooks"]["Stop"][0]["hooks"][0]["command"], "x.sh");
        let mut empty = j("{}");
        assert!(install_value(&mut empty, SH_COMMAND).unwrap());
        assert!(uninstall_value(&mut empty).unwrap());
        assert_eq!(empty, j("{}"));
        assert!(install_value(&mut j(r#"{ "hooks": [] }"#), SH_COMMAND).is_err());
        assert!(install_value(&mut j("[]"), SH_COMMAND).is_err());
    }

    #[test]
    fn file_install_backup_atomic() {
        let d = tmp("file");
        let s = src(&d);
        let p = d.join("settings.json");
        // no settings.json yet: created, no backup
        let o = install(&s, Path::new("/x/claude-manager")).unwrap();
        assert!(o.changed && o.backup.is_none());
        assert!(status(&s).installed);
        let o = install(&s, Path::new("/x/claude-manager")).unwrap();
        assert!(!o.changed && o.backup.is_none());
        let o = uninstall(&s).unwrap();
        let b = o.backup.unwrap();
        assert!(b.to_string_lossy().contains(".cm-backup-"));
        assert!(installed_value(&serde_json::from_slice(&std::fs::read(&b).unwrap()).unwrap()));
        assert!(!status(&s).installed);
        // invalid JSON is never overwritten
        std::fs::write(&p, "{ nope").unwrap();
        assert!(install(&s, Path::new("/x")).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ nope");
        assert!(status(&s).error.is_some());
        let leftovers =
            std::fs::read_dir(&d).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftovers);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn commands_and_spool_line() {
        let d = Path::new("/c");
        assert_eq!(command_for(&src(d), Path::new("/x")).unwrap(), SH_COMMAND);
        assert!(is_ours(SH_COMMAND));
        assert!(is_ours("\"C:\\tools\\claude-manager.exe\" hook"));
        assert!(!is_ours("other.exe hook"));
        if cfg!(windows) {
            let native = Source { distro: None, ..src(d) };
            let c = command_for(&native, Path::new(r"C:\t\claude-manager.exe")).unwrap();
            assert_eq!(c, r#""C:\t\claude-manager.exe" hook"#);
            assert!(is_ours(&c));
            assert!(command_for(&native, Path::new(r"C:\a$b\claude-manager.exe")).is_err());
        }
        let raw =
            br#"{"session_id":"s1","hook_event_name":"PostToolUse","cwd":"/p","tool_response":"SECRET","prompt":"P"}"#;
        let l = spool_line(Some("abcd"), raw).unwrap();
        assert!(l.starts_with("abcd\t{") && l.ends_with("}\n"));
        assert!(!l.contains("SECRET") && !l.contains("\"P\""));
        let (pane, ev) = crate::status::parse_line(l.trim_end().as_bytes()).unwrap();
        assert_eq!((pane.as_deref(), ev.session_id.as_str()), (Some("abcd"), "s1"));
        assert!(spool_line(Some("not hex!"), raw).unwrap().starts_with('\t'));
        assert!(spool_line(None, b"{}").is_none());
        assert!(spool_line(None, b"garbage").is_none());
    }
}
