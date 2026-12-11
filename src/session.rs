//! Session registry — durable handles for `pillbox run --detach`
//! runs that the user wants to reattach to later.
//!
//! ## Storage
//!
//! One TOML file per session at `<pillbox>/sessions/<id>.toml`. IDs are
//! 12 hex chars (48 bits of entropy via `rand`), short enough to type
//! and unique enough at per-pillbox scale.
//!
//! Sessions are NOT inherited (project ↔ global). Unlike remotes /
//! secrets / env bundles, a session is concrete runtime state tied to
//! the pillbox that started it — surfacing global sessions from inside
//! a project pillbox would mislead the user about which workspace is
//! mounted in the running sandbox.
//!
//! ## Substrate
//!
//! Each record stores the [`Substrate`] it runs on (a libkrun microVM or the
//! managed tier, with its handle) once, as a `[substrate]` table; the plane
//! builds its live session from that value ([`crate::sandbox::live_session`]).
//! Records written before the table existed migrate on read.
//!
//! ## Threat model
//!
//! Session records are stored under `~/.pillbox/.../sessions/<id>.toml`,
//! which is parented by the per-pillbox state dir (0700, uid-owned).
//! Co-tenants on the same machine cannot read or write them.
//!
//! The fields, by sensitivity:
//!   - `substrate`: the backend handle (a libkrun attach-socket path +
//!     VMM pid, or a managed Worker origin + execution session id). Not a
//!     secret; low-confidentiality config, not credential material.
//!   - `agent_id`, `started_at`, `label`:
//!     user-supplied or derived metadata.
//!
//! No credentials live in this file. The vault path stays where
//! credentials belong (encrypted by [`crate::vault`]).
//!
//! ## Written once
//!
//! A record holds only what is fixed at launch and is written once, by the
//! launch; nothing rewrites it, so there is no read-modify-write to race. What
//! changes during a run lives where its own lifecycle does:
//!
//!   - who is attached: the [`AttachLease`], an `flock` on
//!     `sessions/<id>/attach.lock` held by the attached process for as long
//!     as it is attached, holding its pid;
//!   - how the run ended and its result snapshot: the terminal lifecycle event
//!     (`session.completed` / `session.failed`), read back by
//!     [`crate::events::status::terminal_outcomes`].
//!
//! Records written while the record still carried `attached_pid` and
//! `result_snapshot` read the same: a stale `attached_pid` is ignored (no
//! lease is held), and a stored `result_snapshot` is still reported when no
//! terminal event names one.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::contract::RequestedRunProfile;
use crate::errors::PillboxError;
use crate::paths::ensure_mode_0700;
use crate::pillbox::Pillbox;
use crate::registry::{self as reg, IdRegistry, Registry};
use crate::sandbox::Substrate;

/// Subdirectory under a pillbox's state dir holding session records.
/// Mirrors `remotes/` and `secrets/` — one file per record, easy to
/// grep, easy to `rm -f` if something goes sideways. Module-private;
/// callers go through `list` / `read` / `write` / `delete`.
const SESSIONS_DIR: &str = "sessions";

/// The per-session state directory `<pillbox>/sessions/<id>/`, created 0700.
/// Owns the session-id level of the storage layout — the `<id>.toml` record
/// (written by the registry) is its sibling, and the durable event log
/// ([`crate::events::log`]) lives under here. Centralizing it here keeps the
/// session-storage layout in the module that owns the session concept, rather
/// than having callers reach into `sessions/` directly.
pub(crate) fn session_dir(pb: &Pillbox, id: &str) -> Result<PathBuf> {
    validate_storage_id(id, "session directory")?;
    let dir = pb.subdir(SESSIONS_DIR)?.join(id);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    ensure_mode_0700(&dir)?;
    Ok(dir)
}

/// Read-only path to a session's directory — no `mkdir`, no `chmod` (the
/// counterpart to [`session_dir`]). Read commands that fold a session's log
/// for status (`session list` / `diagnose`) use this so a `list` never writes.
pub(crate) fn session_dir_path(pb: &Pillbox, id: &str) -> PathBuf {
    pb.subdir_path(SESSIONS_DIR).join(id)
}

/// Read-only path to the sessions root `<pillbox>/sessions/` (no mkdir). The post-run `--memory`
/// capture scans it for the run's freshly-written log(s) — see [`crate::memory::capture_run`].
pub(crate) fn sessions_root_path(pb: &Pillbox) -> PathBuf {
    pb.subdir_path(SESSIONS_DIR)
}

/// Absolute path of a session's record file — exactly where [`write`] persists it
/// (`<pillbox>/sessions/<id>.toml`, the path the `SessionRegistry` composes). The
/// libkrun commit-guard watches this path: its existence is the "launch committed"
/// signal that keeps a detached VMM from self-destructing. Pinned to `write`'s
/// real path by a test (`record_path_matches_write`).
pub(crate) fn record_path(pb: &Pillbox, id: &str) -> PathBuf {
    sessions_root_path(pb).join(format!("{id}.toml"))
}

/// Registry plumbing for sessions. No-inheritance — a session is
/// concrete runtime state tied to the pillbox that started it, so we
/// implement [`Registry`] but not `InheritedRegistry`.
struct SessionRegistry;
impl Registry for SessionRegistry {
    type Record = Session;
    const SUBDIR: &'static str = SESSIONS_DIR;
    fn read_action() -> &'static str {
        "session read"
    }
    fn filename(name: &str) -> String {
        format!("{name}.toml")
    }
    fn parse(raw: &str, source: &Path) -> Result<Self::Record> {
        let record = decode(raw).map_err(|e| {
            PillboxError::config("session read", format!("{}: {e}", source.display()))
        })?;
        validate_storage_id(&record.id, "session read")?;
        let expected = source.file_stem().and_then(|name| name.to_str());
        if expected != Some(record.id.as_str()) {
            return Err(PillboxError::config(
                "session read",
                format!(
                    "record id `{}` does not match filename `{}`",
                    record.id,
                    source.display()
                ),
            )
            .into());
        }
        Ok(record)
    }
}
impl IdRegistry for SessionRegistry {
    const ENTITY: &'static str = "session";
    fn record_id(record: &Session) -> &str {
        &record.id
    }
}

/// Parse a session record, migrating a pre-substrate one (see
/// [`crate::sandbox::substrate::migrate_legacy`]).
fn decode(raw: &str) -> std::result::Result<Session, toml::de::Error> {
    let mut table: toml::Table = toml::from_str(raw)?;
    crate::sandbox::substrate::migrate_legacy(&mut table, "sandbox_id");
    toml::Value::Table(table).try_into()
}

/// On-disk shape. Forward-compatible: serde will ignore unknown fields
/// so a future binary writing extra metadata (e.g. a "last seen"
/// timestamp) doesn't break older readers.
// No `Eq`: `ServerSession.temperature` is an `f64` (PartialEq only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Session {
    /// Short hex id — 12 chars. Used as the registry filename and as
    /// the `pillbox session attach <id>` argument.
    pub(crate) id: String,
    /// Optional human label (`pillbox run --detach --label foo`).
    /// Surfaced in `session list` next to the id.
    #[serde(default)]
    pub(crate) label: Option<String>,
    /// PTY process id inside the backend (0 when the pty-host is reached by
    /// socket path, not pid).
    #[serde(default)]
    pub(crate) pty_pid: i64,
    /// Agent that's running inside (`claude` | `codex` | …).
    pub(crate) agent_id: String,
    /// RFC3339 timestamp from `time::OffsetDateTime::now_utc()`.
    pub(crate) started_at: String,
    /// Workspace snapshot the session forked from. Captured at session
    /// create time (the latest snapshot in the pillbox's rustic repo).
    /// `None` if the workspace had no snapshots yet — first run against
    /// an empty repo. Used by `session diff` (PR 1b) to compute what
    /// the agent changed relative to its starting point.
    #[serde(default)]
    pub(crate) base_snapshot: Option<String>,
    /// The result snapshot a record written before the result moved to the
    /// terminal lifecycle event carries. Read, never written: see
    /// [`Session::result_snapshot`].
    #[serde(default, rename = "result_snapshot", skip_serializing)]
    pub(crate) legacy_result_snapshot: Option<String>,
    /// Absolute RFC3339 timestamp after which `pillbox session prune`
    /// will tear this session down. Set by `pillbox run --ttl
    /// DURATION` at spawn time so per-session retention intent is
    /// captured at creation (different sessions can have different
    /// TTLs — failed experiments 1h, prod runs 7d, etc.). `None`
    /// means no TTL: the session lives until explicit `session rm`.
    /// Pillbox does NOT auto-prune on every invocation; `session
    /// prune` is the explicit one-shot the user/orchestrator
    /// schedules.
    #[serde(default)]
    pub(crate) expires_at: Option<String>,
    /// The agent's guest working directory (`/workspace/<name>`) — the project
    /// key its transcript is written under. Lets `session subscribe` locate and
    /// tail a live session's transcript into the durable log while it serves
    /// (so a driven detached session is also readable). Empty for records that
    /// predate the field.
    #[serde(default)]
    pub(crate) guest_cwd: String,
    /// What this session runs on, with the handle that finds it again — the one
    /// stored answer to "which substrate runs this". The first table field.
    ///
    /// No scalar field may follow this table: TOML would parse it into
    /// `[substrate]`. New scalar fields go above; new table/struct fields go below.
    pub(crate) substrate: Substrate,
    /// Server-integration (opencode) state — `Some` iff the agent is a `Server`
    /// integration, `None` for PTY agents (claude/codex). Grouped so a PTY record
    /// can't carry a half-populated `(agent_session_id, model)` tail.
    #[serde(default)]
    pub(crate) server: Option<ServerSession>,
    /// Harness-neutral request persisted before execution. Kept separate from
    /// `ServerSession`, which is agent-native transport state, so Pi and future
    /// structured non-server adapters can share the same evidence contract.
    #[serde(default)]
    pub(crate) requested_execution: Option<RequestedRunProfile>,
}

/// The agent-native state a `Server`-integration agent (opencode) needs to be
/// driven/read over its HTTP API — both fields are always set together.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ServerSession {
    /// The agent-native session id its HTTP API uses (`ses_…`), distinct from
    /// this record's pillbox id. `session send` (→ the agent's prompt route) and
    /// the event bridge target it.
    pub(crate) agent_session_id: String,
    /// The `providerID/modelID` the session was created with (resolved from
    /// `--model` or a default at run time).
    pub(crate) model: String,
    /// Sampling temperature (`--temperature`), bound into the server's config at
    /// start (OpenCode 2 has no per-prompt temperature); kept as a record of the
    /// run. `None` → the model/provider default. `Some(0.0)` = greedy decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f64>,
}

impl Session {
    /// Mint a new 12-hex-char id. 48 bits is plenty at per-pillbox
    /// scale; collisions across a user's lifetime of sessions are
    /// astronomically unlikely.
    pub(crate) fn new_id() -> String {
        reg::new_id()
    }

    // `stub_from_id` removed — `emit_session_event` now takes
    // `Option<&Session>` directly. Sandbox-side callers pass `None`;
    // host-side callers pass the record. Empty-strings-as-stub-flag
    // was a typed-state smell.
    /// Fixed-shape test fixture — same `Session` every call so tests
    /// across modules (`session`, `events`, future consumers) agree
    /// on the field values they're asserting against. Override fields
    /// after construction for test-specific shapes:
    ///
    /// ```ignore
    /// let mut s = Session::test_fixture();
    /// s.substrate = Substrate::Libkrun(Some(handle));
    /// ```
    ///
    /// Kept `#[cfg(test)]` to keep the production binary slim.
    #[cfg(test)]
    pub(crate) fn test_fixture() -> Self {
        Self {
            id: "abc123def456".to_string(),
            label: Some("test".to_string()),
            pty_pid: 0,
            agent_id: "claude".to_string(),
            started_at: "2026-05-23T13:37:00Z".to_string(),
            base_snapshot: None,
            legacy_result_snapshot: None,
            expires_at: None,
            guest_cwd: String::new(),
            substrate: Substrate::Libkrun(None),
            server: None,
            requested_execution: None,
        }
    }

    /// The run's result snapshot: the one its terminal lifecycle event names,
    /// else the one a pre-move record stored.
    // A result snapshot is recorded by the terminal event, never by rewriting the record.
    pub(crate) fn result_snapshot(
        &self,
        terminal: Option<&crate::events::status::Terminal>,
    ) -> Option<String> {
        terminal
            .and_then(|t| t.result_snapshot().map(str::to_string))
            .or_else(|| self.legacy_result_snapshot.clone())
    }

    /// Stable JSON shape used by `session list` (as an array element),
    /// `session info` and the `run --json` start envelope. Keep this method
    /// (not raw serde derive) as the single point of truth for the on-wire
    /// field set so `--json` output stays stable as the on-disk struct
    /// evolves. `label` is omitted when `None` to match the existing
    /// `remote info` convention; `attached_pid` and `result_snapshot` are
    /// always present (null when unset) so consumers can branch on them. They
    /// are not on the record: the caller reads them from the attach lease and
    /// the terminal event ([`RunFacts`]).
    pub(crate) fn to_json_value(&self, facts: &RunFacts) -> serde_json::Value {
        let mut o = serde_json::Map::new();
        o.insert("id".into(), self.id.clone().into());
        if let Some(label) = &self.label {
            o.insert("label".into(), label.clone().into());
        }
        o.insert("backend".into(), self.substrate.label().into());
        // `placement` tells a consumer whether the session runs locally or on the
        // managed tier. Always present so an orchestrator can branch on it: null
        // for a retired record, which runs nowhere.
        o.insert("placement".into(), self.substrate.placement().into());
        o.insert("sandbox_id".into(), self.substrate.handle_text().into());
        o.insert("pty_pid".into(), self.pty_pid.into());
        o.insert("agent_id".into(), self.agent_id.clone().into());
        o.insert("started_at".into(), self.started_at.clone().into());
        o.insert("attached_pid".into(), facts.attached_pid.into());
        o.insert(
            "base_snapshot".into(),
            self.base_snapshot
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
        o.insert(
            "result_snapshot".into(),
            facts.result_snapshot.clone().into(),
        );
        o.insert(
            "expires_at".into(),
            self.expires_at
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
        if self.server.is_some() || self.requested_execution.is_some() {
            let requested = self
                .requested_execution
                .as_ref()
                .map(|profile| serde_json::to_value(profile).expect("requested profile serializes"))
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "status": "unavailable",
                        "reason": "legacy_record",
                    })
                });
            o.insert(
                "execution".into(),
                serde_json::json!({
                    "requested": requested,
                    "served_model": {
                        "status": "unavailable",
                        "reason": "not_reported",
                        "source": { "session_id": self.id },
                    },
                    "effective_limits": {
                        "status": "unavailable",
                        "reason": "not_reported",
                        "source": { "session_id": self.id },
                    },
                }),
            );
        }
        serde_json::Value::Object(o)
    }
}

/// Session `session`'s result snapshot, read from the lifecycle sink. For
/// many sessions, fold [`crate::events::status::terminal_outcomes`] once and
/// call [`Session::result_snapshot`] instead.
pub(crate) fn result_snapshot_of(pb: &Pillbox, session: &Session) -> Result<Option<String>> {
    let terminal = crate::events::status::terminal_outcomes(pb)?;
    Ok(session.result_snapshot(terminal.get(&session.id)))
}

/// What a session's JSON reports beside its record: who is attached (the
/// [`AttachLease`]) and the result snapshot (the terminal event).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct RunFacts {
    pub(crate) attached_pid: Option<i64>,
    pub(crate) result_snapshot: Option<String>,
}

impl RunFacts {
    /// Read both for `session` from where they live.
    pub(crate) fn read(
        pb: &Pillbox,
        session: &Session,
        terminal: Option<&crate::events::status::Terminal>,
    ) -> Self {
        Self {
            attached_pid: attached_pid(pb, &session.id),
            result_snapshot: session.result_snapshot(terminal),
        }
    }
}

/// The `pillbox run --json` start envelope — the one pinned
/// `{version:1, session:{…}}` shape for every backend and lifecycle (libkrun
/// detach, server-mode bring-up, structured and managed runs).
/// Backends return the [`Session`]; only the CLI renders it, through this, so
/// the schema can't drift between backends.
pub(crate) fn started_json(session: &Session, facts: &RunFacts) -> String {
    crate::paths::json_v1(vec![("session", session.to_json_value(facts))])
}

/// Persist a session record, once, at launch.
pub(crate) fn write(pb: &Pillbox, session: &Session) -> Result<()> {
    validate_storage_id(&session.id, "session write")?;
    let body = toml::to_string(session)
        .map_err(|e| PillboxError::config("session write", e.to_string()))?;
    reg::write_record::<SessionRegistry>(pb, &session.id, body.as_bytes())
}

/// Read by exact id. Returns `Ok(None)` for missing records (callers
/// usually want `resolve` instead, which accepts prefixes).
pub(crate) fn read(pb: &Pillbox, id: &str) -> Result<Option<Session>> {
    validate_storage_id(id, "session read")?;
    let record = SessionRegistry::read_one(pb, id)?;
    if let Some(record) = &record {
        if record.id != id {
            return Err(PillboxError::config(
                "session read",
                format!(
                    "record id `{}` does not match filename id `{id}`",
                    record.id
                ),
            )
            .into());
        }
    }
    Ok(record)
}

fn validate_storage_id(id: &str, action: &'static str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(PillboxError::config(action, format!("invalid session id `{id}`")).into());
    }
    Ok(())
}

/// Resolve a user-typed id that may be a unique prefix (>=4 chars).
/// Mirrors `pillbox snapshot show HANDLE` ergonomics. Returns the full
/// session record; the caller can use `session.id` for any further
/// writes back to the registry.
pub(crate) fn resolve(pb: &Pillbox, id_or_prefix: &str) -> Result<Session> {
    reg::resolve_id::<SessionRegistry>(pb, id_or_prefix)
}

/// Resolve an id-or-prefix to a session that has a durable event log, scanning
/// the per-session log dirs (`sessions/<id>/log.jsonl`) rather than the `.toml`
/// registry: a foreground run writes a log but no record, so [`resolve`] can't
/// find it. Errors on no match or an ambiguous prefix. Min prefix length 4
/// (matches the registry) so a typo can't silently latch onto a session.
pub(crate) fn resolve_logged(pb: &Pillbox, id_or_prefix: &str) -> Result<String> {
    const MIN_PREFIX: usize = 4;
    if id_or_prefix.len() < MIN_PREFIX {
        return Err(PillboxError::usage(
            "session subscribe",
            format!("`{id_or_prefix}` is too short — use at least {MIN_PREFIX} characters"),
        )
        .into());
    }
    let dir = pb.subdir_path(SESSIONS_DIR);
    let mut matches: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with(id_or_prefix) && entry.path().join("log.jsonl").is_file() {
                matches.push(name);
            }
        }
    }
    match matches.len() {
        1 => Ok(matches.pop().unwrap()),
        0 => Err(PillboxError::runtime(
            "session subscribe",
            format!("no session with a durable log matches `{id_or_prefix}`"),
        )
        .with_next(format!("ls {}", dir.display()))
        .into()),
        n => Err(PillboxError::runtime(
            "session subscribe",
            format!("`{id_or_prefix}` is ambiguous — {n} sessions match"),
        )
        .into()),
    }
}

/// All sessions in the current pillbox, sorted by `started_at` (oldest
/// first so `session list` is stable across re-runs).
pub(crate) fn list(pb: &Pillbox) -> Result<Vec<Session>> {
    let mut out = reg::list_all::<SessionRegistry>(pb)?;
    out.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    Ok(out)
}

/// Idempotent — `Ok(())` whether the record was present or not. The
/// caller is expected to have already torn down the backend resources
/// (sandbox kill, etc.) before scrubbing the record.
pub(crate) fn delete(pb: &Pillbox, id: &str) -> Result<()> {
    SessionRegistry::delete(pb, id).map(|_| ())
}

/// The session's turns: the invocations under `sessions/<id>/invocations/`,
/// one per turn of a server agent, in the one run lifecycle text and
/// repository execution use.
pub(crate) fn invocations(pb: &Pillbox, id: &str) -> Result<crate::invocation::InvocationStore> {
    crate::invocation::InvocationStore::new(&session_dir(pb, id)?.join("invocations"))
}

/// The file whose `flock` is a session's attach lease.
const ATTACH_LOCK: &str = "attach.lock";

/// The one process attached to a session's terminal. Held as an exclusive
/// `flock` on `sessions/<id>/attach.lock` for as long as the value lives; the
/// file holds the holder's pid. The kernel drops the lock when the holder
/// exits, so a lease cannot outlive its process and two attaches cannot both
/// hold it.
#[derive(Debug)]
pub(crate) struct AttachLease {
    _file: fs::File,
}

/// Take the attach lease for session `id` for this process.
pub(crate) fn attach_lease(pb: &Pillbox, id: &str) -> Result<AttachLease> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    let path = session_dir(pb, id)?.join(ATTACH_LOCK);
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            let holder = fs::read_to_string(&path).unwrap_or_default();
            return Err(PillboxError::runtime(
                "session attach",
                format!("session `{id}` is already attached (pid {})", holder.trim()),
            )
            .with_next(format!("pillbox session detach {id}"))
            .into());
        }
        return Err(error).with_context(|| format!("lock {}", path.display()));
    }
    file.set_len(0)
        .and_then(|()| write!(file, "{}", std::process::id()))
        .and_then(|()| file.flush())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(AttachLease { _file: file })
}

/// The pid holding session `id`'s attach lease, or `None` when nobody is
/// attached. Read-only: never creates the session directory.
pub(crate) fn attached_pid(pb: &Pillbox, id: &str) -> Option<i64> {
    use std::os::fd::AsRawFd as _;
    let path = session_dir_path(pb, id).join(ATTACH_LOCK);
    let file = fs::File::open(&path).ok()?;
    // A shared lock is granted only when no attach holds the exclusive one.
    // SAFETY: flock on a descriptor this function owns; dropping it unlocks.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return None;
    }
    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock {
        return None;
    }
    fs::read_to_string(&path).ok()?.trim().parse().ok()
}

/// Pid file a session's detached §0 producer (`pillbox __session-tailer`) writes in
/// the session dir, so teardown can SIGTERM it and live readers can tell a producer
/// is keeping the log fresh (and skip their own drain: the single-producer invariant).
pub(crate) const TAILER_PID_FILE: &str = ".tailer.pid";

/// The pid of a session's detached §0 producer, if its pid file is present, parseable, and positive.
/// THE one reader of the `.tailer.pid` contract — `detached_tailer_alive` (signal-0 probe) and
/// a substrate's teardown (SIGTERM) both go through it, so the format lives in one place.
pub(crate) fn tailer_pid(session_dir: &Path) -> Option<i32> {
    let pid = fs::read_to_string(session_dir.join(TAILER_PID_FILE))
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()?;
    (pid > 0).then_some(pid)
}

/// Is a detached §0 producer currently alive for this session? Pid file + a signal-0 liveness probe.
/// Readers (`subscribe`/`ingest`) use it to DEFER their own drain — only one writer may append to the
/// log or events double.
pub(crate) fn detached_tailer_alive(pb: &Pillbox, s: &Session) -> bool {
    tailer_pid(&session_dir_path(pb, &s.id)).is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
}

/// Parse a `--ttl` duration like `30m`, `24h`, `7d`. Returns the
/// number of seconds. Rejects empty / negative / >365d / malformed
/// inputs. Hand-rolled because pillbox doesn't depend on
/// `humantime` and the surface is tiny.
pub(crate) fn parse_ttl_seconds(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(PillboxError::usage("--ttl", "empty duration").into());
    }
    let (num_part, unit) =
        trimmed.split_at(trimmed.find(|c: char| c.is_alphabetic()).ok_or_else(|| {
            PillboxError::usage(
                "--ttl",
                format!("missing unit in `{s}` (use `30m`, `24h`, `7d`)"),
            )
        })?);
    // Strict-digit guard: `u64::from_str` accepts a leading `+`
    // (so `+30m` would silently parse as 30) and would obviously
    // accept other non-decimal noise if we ever switched parsers.
    // Reject anything that isn't a non-empty run of ASCII digits
    // up front so the contract is "digits + unit", not "whatever
    // FromStr happens to accept this week".
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            PillboxError::usage("--ttl", format!("invalid number `{num_part}` in `{s}`")).into(),
        );
    }
    let n: u64 = num_part.parse().map_err(|_| {
        PillboxError::usage("--ttl", format!("invalid number `{num_part}` in `{s}`"))
    })?;
    if n == 0 {
        return Err(PillboxError::usage("--ttl", "duration must be > 0").into());
    }
    let secs_per_unit = match unit {
        "s" => 1u64,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 60 * 60 * 24,
        other => {
            return Err(PillboxError::usage(
                "--ttl",
                format!("unsupported unit `{other}` (use `s`, `m`, `h`, or `d`)"),
            )
            .into())
        }
    };
    let total = n.checked_mul(secs_per_unit).ok_or_else(|| {
        PillboxError::usage("--ttl", format!("`{s}` overflows duration arithmetic"))
    })?;
    // 365 days cap — sessions are runtime artifacts, not archival.
    // A higher cap would still work but anything past a year is
    // almost certainly a typo.
    let one_year = 60 * 60 * 24 * 365;
    if total > one_year {
        return Err(PillboxError::usage(
            "--ttl",
            format!("`{s}` exceeds 365d cap; use `session rm` for permanent records"),
        )
        .into());
    }
    Ok(total)
}

/// Compute an RFC3339 `expires_at` timestamp from a TTL in seconds,
/// based on the current wall clock. Separated from
/// [`parse_ttl_seconds`] so tests can hold time constant.
pub(crate) fn expires_at_from_ttl(ttl_seconds: u64) -> String {
    let expires = time::OffsetDateTime::now_utc() + time::Duration::seconds(ttl_seconds as i64);
    format_rfc3339(expires)
}

/// Classification of a session's `expires_at` field, computed against
/// the current wall clock. Exhaustive so callers can dispatch by match
/// rather than juggling two boolean predicates (`is_expired` +
/// `is_valid_expires_at`) that each re-parse the same string and
/// each forget the malformed case differently.
///
/// `'a` borrows the malformed string from the source record so the
/// warning emitter can surface the exact value without an alloc.
#[derive(Debug)]
pub(crate) enum ExpiryStatus<'a> {
    /// `expires_at` is absent. Session has no TTL; never expires.
    NotSet,
    /// `expires_at` parsed and is in the future (or equal-to-now,
    /// which we treat as "not yet" to avoid racing the wall clock).
    Active,
    /// `expires_at` parsed and is in the past. `session prune` will
    /// drop this record.
    Expired,
    /// `expires_at` is present but not parseable as RFC3339. Surfaced
    /// as a warning by `session prune`; the record is left in place
    /// so a corrupt timestamp doesn't silently drop user data.
    Malformed(&'a str),
}

impl Session {
    /// Single-pass classification of `expires_at` against the current
    /// wall clock. Used by `session prune` to dispatch all three
    /// terminal cases (warn / drop / leave alone) without re-parsing
    /// or scanning twice.
    pub(crate) fn expiry_status(&self) -> ExpiryStatus<'_> {
        use time::format_description::well_known::Rfc3339;
        let Some(exp) = &self.expires_at else {
            return ExpiryStatus::NotSet;
        };
        match time::OffsetDateTime::parse(exp, &Rfc3339) {
            Err(_) => ExpiryStatus::Malformed(exp),
            Ok(when) if when < time::OffsetDateTime::now_utc() => ExpiryStatus::Expired,
            Ok(_) => ExpiryStatus::Active,
        }
    }

    /// How pillbox drives/reads this session's agent — the dispatch axis for
    /// `send`/`subscribe`/`watch`. Derived from the agent registry (not a
    /// stored field: the integration is a property of the agent id, so storing
    /// it would duplicate derivable state and risk drift). An unknown agent id
    /// (registry change after the record was written) falls back to `Pty`, the
    /// conservative default — server-mode dispatch then fails loud at the
    /// transport rather than mis-driving a PTY as an HTTP server.
    pub(crate) fn integration(&self) -> crate::agents::Integration {
        crate::agents::lookup("session", &self.agent_id)
            .map(|spec| spec.integration)
            .unwrap_or(crate::agents::Integration::Pty)
    }
}

/// RFC3339 timestamp for the `started_at` field. Pulled into a function
/// so tests can stub it (today they just take whatever wall clock
/// gives them).
pub(crate) fn now_rfc3339() -> String {
    format_rfc3339(time::OffsetDateTime::now_utc())
}

/// Format an [`OffsetDateTime`] as RFC3339. Centralised so
/// `now_rfc3339`, `expires_at_from_ttl`, and any future timestamp
/// writers share one fallback policy on the (effectively
/// unreachable) format error.
fn format_rfc3339(dt: time::OffsetDateTime) -> String {
    use time::format_description::well_known::Rfc3339;
    dt.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pillbox;
    use crate::test_util::with_isolated_home;
    use std::fs;

    fn make() -> Session {
        // Per-call overrides (id, started_at) on top of the
        // shared `Session::test_fixture()`. Keeps the ambiguous-prefix /
        // list-ordering tests deterministic where the fixture's stable
        // fields wouldn't fit.
        let mut s = Session::test_fixture();
        s.id = Session::new_id();
        s.label = None;
        s.pty_pid = 42;
        s.started_at = now_rfc3339();
        s
    }

    #[test]
    fn new_id_is_12_hex_chars() {
        let id = Session::new_id();
        assert_eq!(id.len(), 12);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn storage_ids_reject_path_components() {
        for id in ["", ".", "..", "../escape", "a/b", "a\\b"] {
            assert!(validate_storage_id(id, "test").is_err(), "accepted {id:?}");
        }
        for id in ["abc123def456", "sess-drive", "session_1"] {
            assert!(validate_storage_id(id, "test").is_ok(), "rejected {id:?}");
        }
    }

    /// A pre-substrate record with `backend = "{backend}"`, `sandbox_id = '{handle}'`.
    fn legacy(backend: &str, handle: &str, extra: &str) -> String {
        format!(
            "id = \"abc123def456\"\nbackend = \"{backend}\"\nsandbox_id = '{handle}'\n\
             pty_pid = 0\nagent_id = \"claude\"\nstarted_at = \"2026-05-23T13:37:00Z\"\n{extra}"
        )
    }

    #[test]
    fn a_legacy_session_record_of_each_kind_loads_with_its_substrate_and_output_keys() {
        let lk = r#"{"sock":"/tmp/x.sock","pid":1,"creds":"/tmp/c","workspace":"/tmp/w","spec":"/tmp/s.json"}"#;
        let mg =
            r#"{"endpoint":"https://w.example.workers.dev","execution_session_id":"abc123def456"}"#;
        for (backend, handle, extra, placement) in [
            ("docker", "0123456789abcdef", "", None),
            ("libkrun", lk, "", Some("local")),
            ("libkrun", "", "", Some("local")),
            ("managed", mg, "placement = \"managed\"\n", Some("managed")),
            ("e2b", "sb-1", "placement = \"local\"\n", None),
        ] {
            let s = decode(&legacy(backend, handle, extra)).expect("a legacy record parses");
            assert_eq!(
                s.substrate.kind().is_some(),
                placement.is_some(),
                "{backend}"
            );
            let json = s.to_json_value(&RunFacts::default());
            assert_eq!(json["backend"], backend, "{backend}");
            assert_eq!(json["placement"], serde_json::json!(placement), "{backend}");
            assert_eq!(json["sandbox_id"], handle, "{backend}");
            assert_eq!(s.requested_execution, None);
            assert!(json.get("execution").is_none());
            // The next write stores the new shape, which reads back the same.
            let rewritten = toml::to_string(&s).unwrap();
            assert!(!rewritten.contains("sandbox_id"), "{rewritten}");
            assert!(!rewritten.contains("placement"), "{rewritten}");
            assert_eq!(decode(&rewritten).unwrap(), s, "{rewritten}");
        }
    }

    #[test]
    fn a_legacy_record_missing_its_backend_still_fails_to_read() {
        let raw = "id = \"abc123def456\"\nagent_id = \"claude\"\nstarted_at = \"x\"\n";
        assert!(decode(raw).is_err());
    }

    #[test]
    fn model_profile_contract_legacy_server_record_is_explicitly_unavailable() {
        let legacy = r#"
            id = "abc123def456"
            backend = "libkrun"
            sandbox_id = "handle"
            agent_id = "opencode"
            started_at = "2026-05-23T13:37:00Z"

            [server]
            agent_session_id = "ses_native"
            model = "openai/gpt-5.6-luna"
        "#;
        let session = decode(legacy).expect("legacy server record parses");
        assert_eq!(session.requested_execution, None);
        assert_eq!(
            session.to_json_value(&RunFacts::default())["execution"]["requested"],
            serde_json::json!({
                "status": "unavailable",
                "reason": "legacy_record"
            })
        );
    }

    #[test]
    fn the_substrate_table_precedes_the_server_table_and_round_trips() {
        let mut s = Session::test_fixture();
        s.substrate = Substrate::Managed(crate::sandbox::managed::ManagedHandle {
            extra: Default::default(),
            endpoint: "https://w.example.workers.dev".into(),
            execution_session_id: s.id.clone(),
        });
        s.server = Some(ServerSession {
            agent_session_id: "ses_native".into(),
            model: "openai/gpt-5.6-luna".into(),
            temperature: None,
        });
        let toml = toml::to_string(&s).unwrap();
        let (substrate, server) = (
            toml.find("[substrate]").expect("a substrate table"),
            toml.find("[server]").expect("a server table"),
        );
        assert!(substrate < server, "{toml}");
        assert!(toml.contains(r#"kind = "managed""#), "{toml}");
        assert_eq!(decode(&toml).unwrap(), s);
    }

    #[test]
    fn server_session_json_exposes_requested_execution_profile() {
        let mut s = Session::test_fixture();
        s.agent_id = "opencode".into();
        s.server = Some(ServerSession {
            agent_session_id: "ses_native".into(),
            model: "openai/gpt-5.6-luna".into(),
            temperature: Some(0.2),
        });
        s.requested_execution = Some(
            RequestedRunProfile::parse(
                "openai/gpt-5.6-luna",
                Some("luna".into()),
                Some(crate::contract::ReasoningEffort::High),
            )
            .unwrap(),
        );

        let execution = &s.to_json_value(&RunFacts::default())["execution"];
        assert_eq!(
            execution["requested"],
            serde_json::json!({
                "provider": "openai",
                "model": "gpt-5.6-luna",
                "profile": "luna",
                "reasoningEffort": "high"
            })
        );
        assert_eq!(
            execution["served_model"],
            serde_json::json!({
                "status": "unavailable",
                "reason": "not_reported",
                "source": { "session_id": "abc123def456" }
            })
        );
        assert!(execution.get("agent_session_id").is_none());
    }

    #[test]
    fn write_and_read_round_trip() {
        with_isolated_home("session-rt", || {
            let g = pillbox::global();
            let s = make();
            write(&g, &s).unwrap();
            let back = read(&g, &s.id).unwrap().expect("present");
            assert_eq!(back.id, s.id);
            assert_eq!(back.substrate, s.substrate);
            assert_eq!(back.pty_pid, 42);
        });
    }

    #[test]
    fn record_path_matches_write() {
        // The libkrun commit-guard self-destructs a detached VMM unless this exact
        // path exists — so it MUST be where `write` actually persists the record. A
        // drift here would make every launch look "abandoned" and kill itself.
        with_isolated_home("session-record-path", || {
            let g = pillbox::global();
            let s = make();
            let expected = record_path(&g, &s.id);
            assert!(!expected.exists(), "record must not exist before write");
            write(&g, &s).unwrap();
            assert!(
                expected.exists(),
                "record_path() must point at the file write() creates: {}",
                expected.display()
            );
        });
    }

    #[test]
    fn list_is_stable_by_started_at() {
        with_isolated_home("session-list", || {
            let g = pillbox::global();
            let mut a = make();
            a.started_at = "2026-01-01T00:00:00Z".into();
            let mut b = make();
            b.started_at = "2026-02-01T00:00:00Z".into();
            write(&g, &b).unwrap(); // write newer first
            write(&g, &a).unwrap();
            let all = list(&g).unwrap();
            assert_eq!(all.len(), 2);
            assert_eq!(all[0].started_at, "2026-01-01T00:00:00Z");
            assert_eq!(all[1].started_at, "2026-02-01T00:00:00Z");
        });
    }

    #[test]
    fn resolve_accepts_prefix() {
        with_isolated_home("session-resolve", || {
            let g = pillbox::global();
            let s = make();
            write(&g, &s).unwrap();
            let prefix = &s.id[..6];
            let found = resolve(&g, prefix).unwrap();
            assert_eq!(found.id, s.id);
        });
    }

    #[test]
    fn resolve_rejects_short_prefix() {
        with_isolated_home("session-short", || {
            let g = pillbox::global();
            let s = make();
            write(&g, &s).unwrap();
            let err = resolve(&g, "abc").unwrap_err().to_string();
            assert!(err.contains("too short"), "got: {err}");
        });
    }

    #[test]
    fn resolve_rejects_ambiguous_prefix() {
        with_isolated_home("session-ambig", || {
            let g = pillbox::global();
            // Mint two ids that collide on a known prefix to make the test
            // deterministic.
            let mut a = make();
            a.id = "abcdef000001".into();
            let mut b = make();
            b.id = "abcdef000002".into();
            write(&g, &a).unwrap();
            write(&g, &b).unwrap();
            let err = resolve(&g, "abcdef").unwrap_err().to_string();
            assert!(err.contains("matches 2"), "got: {err}");
            // Both candidate ids should be listed so the user can pick
            // one without re-running `session list`.
            assert!(err.contains("abcdef000001"), "got: {err}");
            assert!(err.contains("abcdef000002"), "got: {err}");
        });
    }

    #[test]
    fn the_attach_lease_has_one_holder_and_ends_with_it() {
        with_isolated_home("session-attach", || {
            let g = pillbox::global();
            let s = make();
            write(&g, &s).unwrap();
            let written = fs::read(record_path(&g, &s.id)).unwrap();
            assert_eq!(attached_pid(&g, &s.id), None);

            let lease = attach_lease(&g, &s.id).unwrap();
            assert_eq!(attached_pid(&g, &s.id), Some(i64::from(std::process::id())));
            let second = attach_lease(&g, &s.id).unwrap_err().to_string();
            assert!(second.contains("already attached"), "{second}");

            drop(lease);
            assert_eq!(attached_pid(&g, &s.id), None);
            assert!(attach_lease(&g, &s.id).is_ok());
            // Attaching never rewrites the record.
            assert_eq!(fs::read(record_path(&g, &s.id)).unwrap(), written);
        });
    }

    #[test]
    fn a_record_with_the_moved_fields_reads_and_never_writes_them_back() {
        let raw = "id = \"abc123def456\"\npty_pid = 0\nagent_id = \"claude\"\n\
                   started_at = \"2026-05-23T13:37:00Z\"\nattached_pid = 999\n\
                   result_snapshot = \"snap-old\"\n[substrate]\nkind = \"libkrun\"\n";
        let s = decode(raw).expect("a record with the moved fields parses");
        assert_eq!(s.result_snapshot(None).as_deref(), Some("snap-old"));
        let newer = crate::events::status::Terminal::Done {
            exit_code: Some(0),
            at: None,
            result_snapshot: Some("snap-new".into()),
        };
        assert_eq!(s.result_snapshot(Some(&newer)).as_deref(), Some("snap-new"));
        let rewritten = toml::to_string(&s).unwrap();
        assert!(!rewritten.contains("attached_pid"), "{rewritten}");
        assert!(!rewritten.contains("result_snapshot"), "{rewritten}");
    }

    #[test]
    fn delete_is_idempotent() {
        with_isolated_home("session-del", || {
            let g = pillbox::global();
            let s = make();
            write(&g, &s).unwrap();
            delete(&g, &s.id).unwrap();
            assert!(read(&g, &s.id).unwrap().is_none());
            delete(&g, &s.id).unwrap();
        });
    }

    #[test]
    fn parse_ttl_accepts_supported_units() {
        assert_eq!(parse_ttl_seconds("30s").unwrap(), 30);
        assert_eq!(parse_ttl_seconds("5m").unwrap(), 300);
        assert_eq!(parse_ttl_seconds("2h").unwrap(), 7200);
        assert_eq!(parse_ttl_seconds("7d").unwrap(), 604_800);
    }

    #[test]
    fn parse_ttl_trims_whitespace() {
        assert_eq!(parse_ttl_seconds("  24h  ").unwrap(), 86_400);
    }

    #[test]
    fn parse_ttl_rejects_zero() {
        let err = parse_ttl_seconds("0h").unwrap_err().to_string();
        assert!(err.contains("> 0"), "got: {err}");
    }

    #[test]
    fn parse_ttl_rejects_missing_unit() {
        let err = parse_ttl_seconds("42").unwrap_err().to_string();
        assert!(err.contains("missing unit"), "got: {err}");
    }

    #[test]
    fn parse_ttl_rejects_unknown_unit() {
        let err = parse_ttl_seconds("5y").unwrap_err().to_string();
        assert!(err.contains("unsupported unit"), "got: {err}");
    }

    #[test]
    fn parse_ttl_rejects_over_one_year() {
        let err = parse_ttl_seconds("400d").unwrap_err().to_string();
        assert!(err.contains("365d cap"), "got: {err}");
    }

    #[test]
    fn parse_ttl_rejects_empty() {
        assert!(parse_ttl_seconds("").is_err());
        assert!(parse_ttl_seconds("   ").is_err());
    }

    #[test]
    fn parse_ttl_rejects_signed_numbers() {
        // Defense against `u64::from_str` accepting a leading `+`
        // (and to make a future negative-shaped input fail loudly).
        let err = parse_ttl_seconds("+30m").unwrap_err().to_string();
        assert!(err.contains("invalid number"), "got: {err}");
        let err = parse_ttl_seconds("-5m").unwrap_err().to_string();
        assert!(err.contains("invalid number"), "got: {err}");
    }

    #[test]
    fn expiry_status_covers_all_four_cases() {
        let mut s = Session::test_fixture();
        s.expires_at = None;
        assert!(matches!(s.expiry_status(), ExpiryStatus::NotSet));
        s.expires_at = Some("2000-01-01T00:00:00Z".into());
        assert!(matches!(s.expiry_status(), ExpiryStatus::Expired));
        s.expires_at = Some("2099-01-01T00:00:00Z".into());
        assert!(matches!(s.expiry_status(), ExpiryStatus::Active));
        s.expires_at = Some("not a timestamp".into());
        match s.expiry_status() {
            ExpiryStatus::Malformed(v) => assert_eq!(v, "not a timestamp"),
            other => panic!("expected Malformed, got {other:?}"),
        }
        // RFC3339 requires the full date-time form.
        s.expires_at = Some("2099-01-01".into());
        assert!(matches!(s.expiry_status(), ExpiryStatus::Malformed(_)));
    }

    #[test]
    fn expires_at_from_ttl_is_rfc3339_in_the_future() {
        use time::format_description::well_known::Rfc3339;
        let before = time::OffsetDateTime::now_utc();
        let exp = expires_at_from_ttl(3600);
        let parsed = time::OffsetDateTime::parse(&exp, &Rfc3339).unwrap();
        assert!(parsed > before);
        assert!(parsed - before <= time::Duration::seconds(3601));
    }
}
