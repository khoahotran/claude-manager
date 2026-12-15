# M3 spec: agent status + phone notifications (MVP)

Goal: know at a glance which Claude Code sessions (Windows + WSL) are running, waiting for me, done or failed, and get a
push on an Android phone within 10 s when a session finishes or needs permission, even with the laptop locked (Win+L).

Decisions: built into claude-manager (not a new app); push channel ntfy.sh with a long random topic; hooks installed in
the global (user) Claude Code settings; phone control stays with Claude Code's built-in Remote Control (Tailscale +
mobile UI deferred). Payloads carry only project name + status + one short fixed-template line, never code or
transcripts. Reused code only from MIT/Apache-2.0/BSD repos (attribution in THIRD-PARTY.md; Apache keeps NOTICE).

Naming: `cm` = claude-manager (`cm-events.jsonl`, `CM_PANE_ID`).

## Hooks -> status
Verified present in Claude Code 2.1.347: `notification_type` (`permission_prompt`, `idle_prompt`,
`elicitation_dialog`, `auth_success`) and the `StopFailure` event.

| Hook | Status | Push |
|---|---|---|
| `SessionStart` | `idle` | no |
| `UserPromptSubmit` | `running` | no |
| `PostToolUse` | `running` (clears `waiting` after a permission was granted) | no |
| `Notification` `permission_prompt` / `elicitation_dialog` | `waiting` | yes |
| `Notification` `idle_prompt` | unchanged (fires ~60 s after Stop; must not re-push) | no |
| `Notification` other / missing type | unchanged | no |
| `Stop` | `done` | yes |
| `StopFailure` | `failed` | yes |
| `SubagentStop` | ignored | no |
| `SessionEnd` | `idle` | no |
| no hook data for a session | `unknown` | no |

## Spool
- One append-only file per source: `<claude dir>\cm-events.jsonl` (Windows `%USERPROFILE%\.claude\`, WSL `~/.claude/`).
- Line format: `<pane id or empty>\t<raw hook JSON>\n`.
- Hook commands must be trivial (hooks are synchronous):
  - WSL: `sh -c 'printf "%s\t" "$CM_PANE_ID"; tr -d "\n"; echo' >> ~/.claude/cm-events.jsonl` (no Node needed).
  - Windows: `"<path>\claude-manager.exe" hook` (native subcommand; appends the same line format to the Windows spool).
- claude-manager sets `CM_PANE_ID=<terminal id>` for every pane it starts (WSL via `WSLENV=CM_PANE_ID`), so a new
  session can be tied to its pane before its transcript file exists.
- The reader drops the `prompt` field and keeps only `session_id`, `cwd`, `hook_event_name`, `notification_type`,
  `transcript_path`, timestamp. Spool is rotated by claude-manager above 5 MB (rename to `.1`, keep one).

## Backend
- `src/status.rs`: tail both spools by byte offset (tolerate partial last line, rotation, missing file), stat every
  1 s (the generic watcher polls `\\wsl$` only every 15 s, too slow for the 10 s target), status state machine per
  `session_id` (+ pane id), timestamps of the last transition. Exposed as `Summary.agentStatus` (new field;
  `Summary.status` keeps meaning active/archived/trashed; `liveState` is unchanged; `unknown` without hook data),
  `TermInfo.agentStatus` via pane id (`GET /api/term`), `GET /api/status`
  (`{sessions:{<sessionId>:{status,since,cwd,source,paneId?}}, hooks:{<source>:{installed,lastEventMs}}}`); every
  transition bumps the `/api/changes` generation. Values: running / waiting / done / failed / idle / unknown.
  History found in a spool at startup is replayed without pushes.
- `src/notify.rs`: channel trait, ntfy implementation (`POST https://ntfy.sh/<topic>` with `Title`, `Tags`, `Priority`,
  `Click` headers; optional server URL + access token). Pushes only transitions to `waiting`, `done`, `failed`; at most
  one push per session per 30 s; fixed templates (en/vi by `ui.lang`): "<project>: done", "<project>: needs permission",
  "<project>: needs your answer", "<project>: failed". Project = last path component of cwd. Never forwards hook
  message text. Title header = the template line (RFC 2047 encoded when not ASCII), body = one fixed sentence; no
  `Click` header (there is no URL a phone could open). `POST /api/notify/test` body `{}` -> `{ok:true}` or
  `{ok:false,error}` (sent even when disabled).
- Settings (`/api/settings`): GET returns `notify: {enabled, channel:"ntfy", server:"https://ntfy.sh", topic, token,
  tokenSet, events:{done,waiting,failed}, desktop}`; topic generated randomly (32 chars, URL-safe) when empty; `token`
  is `"********"` when one is stored, else null (never the value). PUT `{notify:{...}}` is a patch: omitted keys
  unchanged, `topic:""` regenerates, `token` omitted or `"********"` keeps, `""` removes. Stored in
  `<app_dir>/notify.json`.
- Hook install: `GET /api/hooks/status` -> `{hooks:{<source>:{installed,lastEventMs,settingsPath,error?}}}`,
  `POST /api/hooks/install` / `POST /api/hooks/uninstall` body `{source}` -> `{ok,source,changed,installed,backup}`.
  Edits the source's `settings.json` hooks: timestamped backup first (`settings.json.cm-backup-<time>`, newest 10
  kept), adds/removes only entries marked as claude-manager's (command contains `cm-events.jsonl` or
  `claude-manager.exe hook`), never touches other hooks, keeps key order, atomic write.
- WSL hook command (one write per line; honours `CLAUDE_CONFIG_DIR`):
  `sh -c 'l=$(tr -d "\n"); printf "%s\t%s\n" "$CM_PANE_ID" "$l" >> "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/cm-events.jsonl" 2>/dev/null; exit 0'`.
- CLI: `claude-manager hook` reads hook JSON from stdin and appends to the Windows spool
  (`%CLAUDE_CONFIG_DIR%` or `%USERPROFILE%\.claude`), keeping only the fields the reader uses; exits 0 always and fast.
- New dependency: `ureq` (rustls) for the HTTPS POST.

## UI
- Status badge in the Sessions table and in each pane header (running / waiting / done / failed / idle / unknown).
- Desktop notification via the browser Notification API (when the tab is open, opt-in).
- Settings section "Notifications": enable, topic (show/copy, regenerate, QR or subscribe link `ntfy://ntfy.sh/<topic>`
  for the Android app), events, desktop toggle, "Send test", hook status per source with Install/Uninstall buttons.
- New Pane dialog: checkbox "Remote Control" adding `--remote-control` to the claude args.
- Help: short section on statuses, notifications and Remote Control.

## Tests
- Unit: spool tail (partial line, rotation, offsets), state machine (idle_prompt after Stop does not re-push,
  PostToolUse clears waiting, StopFailure -> failed, SubagentStop ignored), throttle, templates contain no free text,
  hook install idempotent and preserving other hooks, token masking.
- Integration: append fake events -> `/api/status` and `/api/changes`; mock ntfy HTTP server; latency < 3 s from append
  to POST (including a `\\wsl$`-style polled path).
- E2E (manual): WSL pane, prompt that runs `sleep 60` then answers; press Win+L; the phone receives "done" within 10 s.
  Repeat with a prompt that needs Bash permission -> "needs permission". Remove the hooks -> status `unknown`, app works.
  Debug log of every pushed payload, grep for code/file content.

## Risks / open
- Laptop must stay awake and claude-manager running (Win+L is fine; set sleep to Never when plugged in; autostart).
- WSL VM may stop when idle; WSL has no Node (not needed: the hook is `sh`; Node can be installed later if wanted).
- Global hooks run for every session, including the VS Code extension (intended).
- ntfy.sh topic is a secret by name; the company network may block ntfy.sh (fallback: self-host later).
- `PostToolUse` volume: spool rotation; consider coalescing.
- Token stored in plain text in `app_dir` (DPAPI later if needed).
