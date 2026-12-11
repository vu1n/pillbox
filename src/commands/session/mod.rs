//! `pillbox session …` handlers — list/info/attach/detach/rm/pull/
//! prune + the `started`/`done` event emitters used by the sandbox-
//! side wrapper. main.rs's `Command::Session { action }` arm calls
//! into [`dispatch`]; everything else here is private to the module.
//!
//! Lives in `commands/` (not the registry-storage `session.rs`) so
//! the CLI surface stays decoupled from the on-disk record format.
// Every load-bearing journey works zero-config locally; collectors are opt-in.
// Optimization and swarm memory live outside pillbox; this ships primitives, not the loop.

use anyhow::{Context, Result};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::io::AsRawFd as _;

use crate::agents::Integration;
use crate::cli::{DoneStatus, SessionAction};
use crate::errors::PillboxError;
use crate::pillbox::Pillbox;
use crate::{events, sandbox, session};

pub(crate) mod grader;
pub(crate) mod stream;

pub(crate) const TAILER_CURSOR_FILE: &str = ".tailer-cursor.json";
const TAILER_LOCK_FILE: &str = ".tailer.lock";

struct DetachedProducerLock {
    _file: std::fs::File,
}

impl DetachedProducerLock {
    fn check_held(session_dir: &std::path::Path) -> Result<()> {
        let path = session_dir.join(TAILER_LOCK_FILE);
        let file = std::fs::File::open(&path)
            .with_context(|| format!("open detached producer lock {}", path.display()))?;
        // A dead child may remain a zombie (signal-0 still succeeds), but its
        // kernel-owned flock is released. Never trust the PID stamp alone.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            anyhow::bail!("detached transcript producer released its ownership lock");
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(());
        }
        Err(error).with_context(|| format!("probe detached producer lock {}", path.display()))
    }

    fn try_acquire(session_dir: &std::path::Path) -> Result<Self> {
        let path = session_dir.join(TAILER_LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open detached producer lock {}", path.display()))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!("another detached transcript producer already owns this session");
            }
            return Err(error).with_context(|| format!("lock {}", path.display()));
        }
        Ok(Self { _file: file })
    }
}

/// The detached §0 PRODUCER for a reparented session. Re-exec'd as a bare subprocess at
/// bring-up (`pillbox __session-tailer <dir> <capture> <source> <sid>`), it tails
/// the guest's persistent capture file → maps → appends to the durable log
/// until SIGTERM on teardown or the nested producer terminates. This keeps the log
/// continuously live for a reparented agent the CLI doesn't supervise, so EVERY consumer — `list`/
/// `diagnose`/`subscribe` and the webhook/OTLP exporters — reads fresh data with
/// no explicit drain. Takes paths (not a `Pillbox`) since the child has no cwd
/// context. Sole producer: `subscribe`/`ingest` defer while it's alive.
pub(crate) fn serve_detached_tailer(
    session_dir: std::path::PathBuf,
    capture: std::path::PathBuf,
    source: crate::agents::DetachedTranscriptSource,
    sid: String,
) -> Result<()> {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    // The flock is the ownership primitive; the pid file is only liveness and
    // teardown metadata. Keeping the guard in scope prevents replacement races.
    let _producer_lock = DetachedProducerLock::try_acquire(&session_dir)?;
    // Claim sole-producer: our pid lets teardown stop us and signals readers a
    // producer is live (so they don't double-drain into the log).
    let _ = std::fs::write(
        session_dir.join(session::TAILER_PID_FILE),
        std::process::id().to_string(),
    );
    let mut log = events::log::SessionLog::open_at(session_dir.clone())?;
    match source {
        crate::agents::DetachedTranscriptSource::Discover(harness) => {
            // The rollout path does not exist until the PTY agent starts. The
            // typed source explicitly selects discovery; the capture path's
            // current filesystem type carries no orchestration semantics.
            let tailer = events::transcripts::TailerHandle::spawn_detached(
                log,
                &capture,
                harness.agent_id(),
                "",
                &sid,
                session_dir.join(TAILER_CURSOR_FILE),
            )
            .ok_or_else(|| anyhow::anyhow!("detached transcript tailer is unavailable"))?;
            wait_for_discover_tailer(tailer)?;
        }
        crate::agents::DetachedTranscriptSource::ServerCapture(format) => {
            // `stop` is never set in-process — the producer runs until the
            // process is SIGTERM'd by `kill_session`. FollowReader blocks
            // waiting for appends and resumes when the agent writes.
            let stop = Arc::new(AtomicBool::new(false));
            let reader = events::opencode::FollowReader::new(capture, Arc::clone(&stop));
            events::drain_server_capture(format, reader, &sid, &mut log, &stop)?;
        }
    }
    Ok(())
}

/// Couple the detached process lifetime to the file producer it advertises via
/// `.tailer.pid`. A normal producer stays joined until teardown; any terminal
/// result returns to `main`, which exits the process and makes signal-0 health
/// truthful so readers can start the normal replacement tailer.
fn wait_for_discover_tailer(tailer: events::transcripts::TailerHandle) -> Result<()> {
    tailer
        .wait()
        .context("detached transcript discovery producer terminated")
}

pub(crate) fn dispatch(resolved: &Pillbox, action: SessionAction) -> Result<()> {
    match action {
        SessionAction::List { json } => session_list(resolved, json),
        SessionAction::Info { id, json } => session_info(resolved, &id, json),
        SessionAction::Diagnose { id, json } => session_diagnose(resolved, &id, json),
        SessionAction::Cost { id, json } => session_cost(resolved, &id, json),
        SessionAction::Attach { id } => session_attach(resolved, &id),
        SessionAction::Detach { id } => session_detach(resolved, &id),
        SessionAction::Rm { id } => session_rm(resolved, &id),
        SessionAction::Send {
            id,
            text,
            invocation_id,
            timeout,
        } => session_send(resolved, &id, &text, invocation_id.as_deref(), timeout),
        SessionAction::Annotate { id, text, anchor } => {
            session_annotate(resolved, &id, &text, anchor.as_deref())
        }
        SessionAction::Subscribe { id, from, bind } => {
            stream::session_subscribe(resolved, &id, from, bind.as_deref())
        }
        SessionAction::Watch { id, from } => stream::session_watch(resolved, &id, from),
        SessionAction::Events { follow, json } => events::dispatch_events(resolved, follow, json),
        SessionAction::Done {
            id,
            status,
            reason,
            exit_code,
            trace_path,
            result_snapshot,
        } => session_done(
            resolved,
            &id,
            status,
            reason,
            exit_code,
            trace_path,
            result_snapshot,
        ),
        SessionAction::Pull { id, to } => session_pull(resolved, &id, to.as_deref()),
        SessionAction::Score {
            id,
            cmd,
            rubric,
            snapshot,
            workspace,
            in_sandbox,
            grader_egress,
            drop_privileges,
            json,
        } => session_score(
            resolved,
            &id,
            &ScoreRequest {
                cmd: cmd.as_deref(),
                rubric: rubric.as_deref(),
                snapshot: snapshot.as_deref(),
                workspace: workspace.as_deref(),
                in_sandbox,
                grader_egress: &grader_egress,
                drop_privileges,
            },
            json,
        ),
        SessionAction::Ingest { id, json } => session_ingest(resolved, &id, json),
        SessionAction::Log {
            id,
            r#type,
            last,
            from,
        } => session_log(resolved, &id, &r#type, last, from.unwrap_or(0)),
        SessionAction::WaitIdle { id, timeout, from } => {
            stream::session_wait_idle(resolved, &id, timeout, from)
        }
        SessionAction::Guard {
            id,
            max_repeats,
            max_tokens,
            kill,
        } => stream::session_guard(resolved, &id, max_repeats, max_tokens, kill),
        SessionAction::Prune { dry_run } => session_prune(resolved, dry_run),
        SessionAction::Transcript {
            file,
            session_id,
            agent,
            follow,
        } => session_transcript(&file, &session_id, agent, follow),
        SessionAction::Artifact { action } => session_artifact(resolved, action),
    }
}

fn session_cost(resolved: &Pillbox, id: &str, json: bool) -> Result<()> {
    let session = session::resolve(resolved, id)?;
    let log = crate::events::log::SessionLog::open(resolved, &session.id)?;
    let events = log.read_from(0)?;
    let summary = crate::cost::RunCostEnvelope::from_events(&events);
    if json {
        println!("{}", serde_json::to_string(&summary)?);
        return Ok(());
    }

    println!("session: {}", session.id);
    println!("status: {}", summary.status);
    println!("{}", format_session_tokens(&events, &summary));
    match summary.known_cost_usd {
        Some(cost) => println!("provider-reported cost: ${cost:.6}"),
        None => println!("provider-reported cost: unavailable"),
    }
    if summary.infrastructure.is_none() {
        println!("infrastructure usage: unavailable for this local log");
    }
    println!("estimated total cost: unavailable (no versioned rate card)");
    Ok(())
}

fn format_session_tokens(
    events: &[crate::contract::Event],
    summary: &crate::cost::RunCostEnvelope,
) -> String {
    // The legacy cost envelope uses integer defaults; consult native evidence
    // before presenting those defaults as measured zero. Managed envelopes
    // carry their own aggregate and need not include separate Usage events.
    let observed = summary.infrastructure.is_some()
        || events.iter().any(|event| match &event.payload {
            crate::contract::Payload::Usage(usage) => [
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_input_tokens,
                usage.cache_creation_input_tokens,
            ]
            .iter()
            .any(Option::is_some),
            _ => false,
        });
    if !observed {
        return "tokens: unavailable (no token counts recorded)".into();
    }
    format!(
        "tokens: input={} output={} cache_read={} cache_create={}",
        summary.model.input_tokens,
        summary.model.output_tokens,
        summary.model.cache_read_input_tokens,
        summary.model.cache_creation_input_tokens,
    )
}

fn session_transcript(
    file: &std::path::Path,
    session_id: &str,
    agent: Option<crate::cli::TranscriptAgent>,
    follow: bool,
) -> Result<()> {
    use crate::cli::TranscriptAgent;
    let harness = match agent {
        Some(TranscriptAgent::Claude) => events::transcripts::Harness::Claude,
        Some(TranscriptAgent::Codex) => events::transcripts::Harness::Codex,
        None => events::transcripts::Harness::from_path(file),
    };
    if follow {
        // Manual drain (`session transcript`) synthesizes chat spans too,
        // so Workshop's Overview renders — there's no MITM here to do it.
        let mut tailer = events::transcripts::Tailer::new(
            file.to_path_buf(),
            // FILE is an operator CLI argument, not a guest-discovered path: opened as named.
            events::transcripts::TranscriptSource::Operator,
            session_id.into(),
            harness,
            true,
            None, // manual drain to OTLP; not a live run's durable spine
        );
        eprintln!(
            "pillbox: tailing {} → session_id={session_id} (harness={harness:?}); Ctrl-C to stop",
            file.display(),
        );
        let total = tailer.follow()?;
        eprintln!("pillbox: emitted {total} transcript event(s) before exit");
    } else {
        let count = events::transcripts::drain_file_as(file, session_id, harness)?;
        eprintln!(
            "pillbox: drained {count} transcript event(s) from {} → session_id={session_id} \
             (harness={harness:?})",
            file.display(),
        );
    }
    Ok(())
}

/// `Session::to_json_value` with the derived `status` merged on top — `status`
/// isn't a stored field, so this is the single shape `list`/`info`/`diagnose`
/// all emit (and `diagnose` then layers its extra fields).
fn session_json_with_status(
    s: &session::Session,
    facts: &session::RunFacts,
    status: events::status::SessionStatus,
    served_model: Option<
        &events::status::SourcedEvidence<crate::contract::ServedRunProfileEvidence>,
    >,
    effective_limits: Option<
        &events::status::SourcedEvidence<crate::contract::EffectiveRuntimeLimitsEvidence>,
    >,
) -> serde_json::Value {
    let mut v = s.to_json_value(facts);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("status".into(), status.label().into());
        if let Some(execution) = obj.get_mut("execution").and_then(|v| v.as_object_mut()) {
            if let Some(served) = served_model {
                execution.insert(
                    "served_model".into(),
                    sourced_runtime_evidence_json(s, &served.evidence, served.seq),
                );
            }
            if let Some(limits) = effective_limits {
                execution.insert(
                    "effective_limits".into(),
                    sourced_runtime_evidence_json(s, &limits.evidence, limits.seq),
                );
            }
        }
    }
    v
}

fn sourced_runtime_evidence_json<T: serde::Serialize>(
    session: &session::Session,
    evidence: &T,
    seq: u64,
) -> serde_json::Value {
    let mut value = serde_json::to_value(evidence).expect("runtime evidence serializes");
    value
        .as_object_mut()
        .expect("runtime evidence is an object")
        .insert(
            "source".into(),
            serde_json::json!({ "session_id": session.id, "seq": seq }),
        );
    value
}

fn session_list(resolved: &Pillbox, json: bool) -> Result<()> {
    let entries = session::list(resolved)?;
    // One pass over the shared lifecycle sink for every session's terminal
    // outcome, then derive each status from that + its per-session log.
    let terminal = events::status::terminal_outcomes(resolved)?;
    if json {
        // Single source of truth for the on-wire shape lives on
        // `Session::to_json_value` so list + info stay in lockstep; the
        // derived `status` is merged on top (it's not a stored field).
        let arr: Vec<serde_json::Value> = entries
            .iter()
            .map(|s| {
                let terminal = terminal.get(&s.id);
                let d = events::status::summarize(resolved, s, terminal)?;
                let mut v = session_json_with_status(
                    s,
                    &session::RunFacts::read(resolved, s, terminal),
                    d.status,
                    d.served_model.as_ref(),
                    d.effective_limits.as_ref(),
                );
                insert_conditions(&mut v, s, &d, terminal);
                Ok(v)
            })
            .collect::<Result<_>>()?;
        println!(
            "{}",
            crate::paths::json_v1(vec![
                ("pillbox", resolved.display_name().into()),
                ("sessions", serde_json::Value::Array(arr))
            ])
        );
        return Ok(());
    }
    if entries.is_empty() {
        println!("(no sessions in `{}`)", resolved.display_name());
        println!();
        println!("Start one with: pillbox run --detach");
        return Ok(());
    }
    println!(
        "Sessions in `{}` (id        status       attached?  agent    started_at):",
        resolved.display_name()
    );
    for s in &entries {
        let status = events::status::derive(resolved, s, terminal.get(&s.id))?;
        let attached = match session::attached_pid(resolved, &s.id) {
            Some(_) => "active  ",
            None => "detached",
        };
        let label = s
            .label
            .as_deref()
            .map(|l| format!(" [{l}]"))
            .unwrap_or_default();
        println!(
            "  {}  {:<11}  {attached}  {:<7}  {}{label}",
            s.id,
            status.label(),
            s.agent_id,
            s.started_at
        );
    }
    Ok(())
}

fn session_info(resolved: &Pillbox, id: &str, json: bool) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    let terminal = events::status::terminal_outcomes(resolved)?;
    let d = events::status::summarize(resolved, &s, terminal.get(&s.id))?;
    let status = d.status;
    if json {
        let mut v = session_json_with_status(
            &s,
            &session::RunFacts::read(resolved, &s, terminal.get(&s.id)),
            status,
            d.served_model.as_ref(),
            d.effective_limits.as_ref(),
        );
        insert_conditions(&mut v, &s, &d, terminal.get(&s.id));
        // Expose the host path of the result-workspace when the backend has one
        // (libkrun: the agent's CoW clone) — so graders/orchestrators read it
        // from this surface instead of parsing the session record. A backend with
        // no recoverable host workspace reports it unsupported → omit the field.
        let workspace = workspace_of(&s)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        if let (Some(obj), Some(ws)) = (v.as_object_mut(), workspace) {
            obj.insert("workspace".into(), ws.into());
        }
        println!("{}", crate::paths::json_v1(vec![("session", v)]));
        return Ok(());
    }
    println!("Session: {}", s.id);
    println!("  status:       {}", status.label());
    if let Some(label) = &s.label {
        println!("  label:        {label}");
    }
    println!("  substrate:    {}", s.substrate);
    println!("  pty_pid:      {}", s.pty_pid);
    println!("  agent:        {}", s.agent_id);
    println!("  started_at:   {}", s.started_at);
    println!(
        "  attached_pid: {}",
        match session::attached_pid(resolved, &s.id) {
            Some(p) => p.to_string(),
            None => "(detached)".to_string(),
        }
    );
    Ok(())
}

/// Host path of `session`'s result workspace (libkrun: the agent's CoW clone) —
/// what `session info --json` reports as `session.workspace`. Errors when the
/// session's backend can't be reached from this build or keeps no host
/// workspace; `session info` omits the field then.
pub(crate) fn workspace_of(session: &session::Session) -> Result<std::path::PathBuf> {
    sandbox::live_session(session)?.workspace_path()
}

/// `pillbox session diagnose ID` — the "what happened / why is it stuck"
/// companion to `session info` (which just dumps the record). Folds the
/// derived status, the terminal failure detail, and an activity summary from
/// the durable log into one readout.
fn session_diagnose(resolved: &Pillbox, id: &str, json: bool) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    let terminals = events::status::terminal_outcomes(resolved)?;
    let terminal = terminals.get(&s.id);
    // One fold (shared with `list`/`info`): status + activity counts.
    let d = events::status::summarize(resolved, &s, terminal)?;

    let (fail_reason, exit_code) = match terminal {
        Some(events::status::Terminal::Failed {
            reason, exit_code, ..
        }) => (Some(reason.as_str()), *exit_code),
        Some(events::status::Terminal::Done { exit_code, .. }) => (None, *exit_code),
        None => (None, None),
    };
    let conditions = events::status::conditions(&s, &d, terminal);

    let facts = session::RunFacts::read(resolved, &s, terminal);
    if json {
        let mut v = session_json_with_status(
            &s,
            &facts,
            d.status,
            d.served_model.as_ref(),
            d.effective_limits.as_ref(),
        );
        insert_conditions(&mut v, &s, &d, terminal);
        if let Some(obj) = v.as_object_mut() {
            obj.insert("log_seq".into(), d.log_seq.into());
            obj.insert("assistant_turns".into(), d.assistant_turns.into());
            obj.insert("tool_calls".into(), d.tool_calls.into());
            if !d.last_at.is_empty() {
                obj.insert("last_event_at".into(), d.last_at.clone().into());
            }
            if let Some(r) = fail_reason {
                obj.insert("failure_reason".into(), r.into());
            }
            if let Some(c) = exit_code {
                obj.insert("exit_code".into(), c.into());
            }
        }
        println!("{}", crate::paths::json_v1(vec![("session", v)]));
        return Ok(());
    }

    println!("Session {} — {}", s.id, d.status.label());
    if let Some(r) = fail_reason {
        let suffix = exit_code
            .map(|c| format!(" (exit {c})"))
            .unwrap_or_default();
        println!("  failure:      {r}{suffix}");
    } else if let Some(c) = exit_code {
        println!("  exit_code:    {c}");
    }
    if d.status == events::status::SessionStatus::NeedsInput {
        println!(
            "  awaiting:     input — the agent ended its turn; drive it with `pillbox session send {} …`",
            s.id
        );
    }
    println!("  agent:        {}", s.agent_id);
    println!("  backend:      {}", s.substrate.label());
    println!("  started_at:   {}", s.started_at);
    println!(
        "  attached:     {}",
        match facts.attached_pid {
            Some(p) => format!("yes (pid {p})"),
            None => "no (detached)".to_string(),
        }
    );
    if let Some(e) = &s.expires_at {
        println!("  expires_at:   {e}");
    }
    println!(
        "  result_snap:  {}",
        facts
            .result_snapshot
            .as_deref()
            .unwrap_or("(none — not finished, or no result pushed)")
    );
    println!("Activity (durable log):");
    if d.log_seq == 0 {
        println!("  (no host-visible log — a remote session streams its transcript sandbox-side)");
    } else {
        println!(
            "  {} assistant turn(s), {} tool call(s), {} event(s)",
            d.assistant_turns, d.tool_calls, d.log_seq
        );
        if !d.last_at.is_empty() {
            println!("  last event at {}", d.last_at);
        }
    }
    // The condition table: one line per typed fact, so "what is this session
    // waiting on" is read off a column rather than inferred from the prose.
    println!("Conditions:");
    for c in &conditions {
        println!(
            "  {:<16} {:<6} {:<15} {}{}",
            c.r#type,
            c.status,
            c.reason,
            c.message,
            c.last_transition_time
                .as_deref()
                .map(|t| format!("  (since {t})"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// Merge `conditions[]` into a session's `--json` object. One helper so
/// `list`/`info`/`diagnose` emit the identical shape.
fn insert_conditions(
    v: &mut serde_json::Value,
    s: &session::Session,
    d: &events::status::Diagnosis,
    terminal: Option<&events::status::Terminal>,
) {
    if let Some(obj) = v.as_object_mut() {
        let conditions = events::status::conditions(s, d, terminal);
        obj.insert(
            "conditions".into(),
            serde_json::to_value(conditions).unwrap_or(serde_json::Value::Array(Vec::new())),
        );
    }
}

fn session_attach(resolved: &Pillbox, id: &str) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    // Server-integration agents (opencode) have no PTY to attach — they're
    // driven/read over HTTP. Point at the right verbs instead of pumping
    // garbage frames over the HTTP transport.
    if s.integration() == Integration::Server {
        return Err(PillboxError::usage(
            "session attach",
            format!("`{}` is a server-mode session (no PTY)", s.agent_id),
        )
        .with_next(format!(
            "pillbox session watch {id}   # read it    ·   pillbox session send {id} \"…\"   # drive it"
        ))
        .into());
    }
    sandbox::live_session(&s)?.attach(resolved)
}

fn session_detach(resolved: &Pillbox, id: &str) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    // Only the holder of the attach lease is signalled: a held lease means a
    // live process, so a stale or recycled pid is never a target.
    let Some(pid) = session::attached_pid(resolved, &s.id) else {
        println!("(session `{}` is already detached)", s.id);
        return Ok(());
    };
    // SIGTERM the attached pillbox process. Its attach pump installs a SIGTERM
    // handler (detach_enabled) that resolves the session as `Detached`; exiting
    // releases the lease. The lock file's content is user-writable, so a pid
    // that cannot be another pillbox (init, a process group, ourselves) or is
    // out of range is refused rather than signalled.
    let self_pid = i64::from(std::process::id());
    if pid <= 1 || pid == self_pid {
        return Err(PillboxError::runtime(
            "session detach",
            format!(
                "refusing to signal pid {pid} (reserved / self): the attach lease of \
                 session `{}` names a pid no attached pillbox can have",
                s.id
            ),
        )
        .into());
    }
    let target = libc::pid_t::try_from(pid)
        .map_err(|_| PillboxError::runtime("session detach", format!("pid {pid} out of range")))?;
    // SAFETY: SIGTERM to the pid holding this session's attach lease.
    if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(PillboxError::runtime(
                "session detach",
                format!("signal attached pid {pid}: {err}"),
            )
            .into());
        }
    }
    println!("pillbox: ✓ session `{}` detach signalled.", s.id);
    Ok(())
}

pub(crate) fn removed_line(s: &session::Session) -> String {
    if s.substrate.kind() == Some(crate::sandbox::SubstrateKind::Managed) {
        format!("pillbox: ✓ managed session `{}` record removed.", s.id)
    } else {
        format!("pillbox: ✓ session `{}` removed.", s.id)
    }
}

/// Print [`removed_line`] for `s` on stdout.
pub(crate) fn print_removed(s: &session::Session) {
    println!("{}", removed_line(s));
}

fn session_rm(resolved: &Pillbox, id: &str) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    // The plane tears the session down; a retired record's kill drops only the
    // record and says on stderr what it left behind.
    sandbox::live_session(&s)?.kill(resolved)?;
    print_removed(&s);
    Ok(())
}

fn session_send(
    resolved: &Pillbox,
    id: &str,
    text: &str,
    invocation_id: Option<&str>,
    timeout: Option<u64>,
) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    // A PTY agent's input from the CLI is keystrokes (a key, a partial line), not a turn.
    if s.integration() != Integration::Server {
        if invocation_id.is_some() || timeout.is_some() {
            return Err(PillboxError::usage(
                "session send",
                format!(
                    "session `{}` runs a PTY agent: `session send` writes its keystrokes \
                     as-is, not as a turn, so it takes no --invocation-id or --timeout",
                    s.id
                ),
            )
            .into());
        }
        let sent = send(resolved, &s.id, text)?;
        eprintln!(
            "pillbox: sent {} byte(s) to session `{}`",
            text.len(),
            sent.session_id
        );
        return Ok(());
    }
    let turn = turn(
        resolved,
        &s.id,
        text,
        invocation_id,
        timeout.map(std::time::Duration::from_secs),
    )?;
    let status = serde_json::to_value(turn.record.status)?;
    let status = status.as_str().unwrap_or("unknown");
    if turn.reused {
        eprintln!(
            "pillbox: turn `{}` of session `{}` was already sent: {status} (not sent again)",
            turn.record.invocation_id, s.id
        );
    } else {
        eprintln!(
            "pillbox: turn `{}` of session `{}`: {status}",
            turn.record.invocation_id, s.id
        );
    }
    if turn.record.status != crate::invocation::Status::Completed {
        return Err(PillboxError::runtime(
            "session send",
            format!(
                "turn `{}` ended {status}: {}",
                turn.record.invocation_id, turn.record.detail
            ),
        )
        .with_next(format!(
            "pillbox session send {} {text:?} --invocation-id {}  # reads the same record, never re-prompts",
            s.id, turn.record.invocation_id
        ))
        .into());
    }
    Ok(())
}

/// One turn of a session: the invocation that sends `text` and ends when the
/// agent goes idle, finishes or fails.
#[derive(Debug)]
pub(crate) struct Turn {
    /// The invocation's record, terminal unless this process lost it.
    pub(crate) record: crate::invocation::Record,
    /// The invocation id was already claimed with this text: its record was
    /// read back and nothing was sent.
    pub(crate) reused: bool,
}

/// Drive one turn of session `id` as an invocation in the session's sequence
/// (`sessions/<id>/invocations/`). `text` is delivered exactly as [`send`]
/// delivers it; the turn ends at the §0 event that ends the agent's work.
/// This process owns the invocation from claim until the turn ends; re-driving the same
/// `invocation_id` with the same text reads its record back and never prompts
/// the agent twice, and a different text under that id is refused.
pub(crate) fn turn(
    resolved: &Pillbox,
    id: &str,
    text: &str,
    invocation_id: Option<&str>,
    timeout: Option<std::time::Duration>,
) -> Result<Turn> {
    turn_via(resolved, id, text, invocation_id, timeout, |s, bytes| {
        sandbox::live_session(s)?.send(resolved, bytes)
    })
}

/// [`turn`] with the delivery step passed in (tests deliver without a VM).
fn turn_via(
    resolved: &Pillbox,
    id: &str,
    text: &str,
    invocation_id: Option<&str>,
    timeout: Option<std::time::Duration>,
    deliver: impl FnOnce(&session::Session, &[u8]) -> Result<()>,
) -> Result<Turn> {
    use crate::invocation::{Claim, Status};
    let s = session::resolve(resolved, id)?;
    let store = session::invocations(resolved, &s.id)?;
    let invocation_id = invocation_id
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::now_v7().simple().to_string());
    let request = serde_json::json!({ "session": s.id, "input": text }).to_string();
    let mut owned = match store.claim(&invocation_id, &request)? {
        Claim::Owned(owned) => owned,
        Claim::Reused(record) => {
            return Ok(Turn {
                record,
                reused: true,
            })
        }
        Claim::Conflict { .. } => {
            return Err(PillboxError::usage(
                "session send",
                format!(
                    "turn `{invocation_id}` of session `{}` was sent with a different input",
                    s.id
                ),
            )
            .into())
        }
    };
    owned.running(serde_json::Value::Null)?;
    // The turn's events are those after the log tail taken before delivery: a delivery
    // (managed) may append the whole turn, its end included, before it returns.
    let boundary = crate::events::log::SessionLog::open(resolved, &s.id)?.last_seq();
    // A turn's end is the §0 event that ends it; delivering it is not the end.
    let (status, detail) = match send_via(resolved, &s.id, text, deliver) {
        Err(error) => (
            Status::Failed,
            serde_json::json!({ "reason": "not_delivered", "error": format!("{error:#}") }),
        ),
        Ok(_) => match stream::wait_idle(resolved, &s.id, timeout, Some(boundary + 1)) {
            Ok(end) => {
                let (status, reason) = match end.kind {
                    stream::TurnEndKind::Idle => (Status::Completed, "awaiting_input"),
                    stream::TurnEndKind::Stalled => (Status::Failed, "agent_error"),
                    stream::TurnEndKind::Finished => (Status::Completed, "run_finished"),
                    stream::TurnEndKind::Failed => (Status::Failed, "run_failed"),
                };
                (
                    status,
                    serde_json::json!({ "reason": reason, "seq": end.seq }),
                )
            }
            // Delivered but never seen to end: the agent may still be working.
            Err(error) => (
                Status::Interrupted,
                serde_json::json!({ "reason": "end_not_observed", "error": format!("{error:#}") }),
            ),
        },
    };
    owned.finish(status, detail)?;
    Ok(Turn {
        record: owned.record().clone(),
        reused: false,
    })
}

/// Where a [`send`] delivered its input.
#[derive(Debug)]
pub(crate) struct Sent {
    /// The full id the given id/prefix resolved to.
    pub(crate) session_id: String,
}

/// Drive a running session with `text` and record it on the §0 log as an
/// attributed `Input` — `session send` without its banner.
pub(crate) fn send(resolved: &Pillbox, id: &str, text: &str) -> Result<Sent> {
    send_via(resolved, id, text, |s, bytes| {
        sandbox::live_session(s)?.send(resolved, bytes)
    })
}

/// [`send`] with the delivery step passed in (tests deliver without a VM).
fn send_via(
    resolved: &Pillbox,
    id: &str,
    text: &str,
    deliver: impl FnOnce(&session::Session, &[u8]) -> Result<()>,
) -> Result<Sent> {
    // Drive targets a RUNNING session (a pty-host to write to), so resolve
    // against the session registry — not `resolve_logged` (the read side's
    // foreground log dirs).
    let s = session::resolve(resolved, id)?;
    // Drive through the one polymorphic `send`: each backend delivers the input the
    // way its agent expects — a structured prompt over the agent's HTTP API (or the
    // managed `/input`) for a server agent (opencode/codex-serve), raw keystrokes
    // for a PTY agent. The command layer no longer branches on integration or
    // backend; a backend that can't drive rejects with the standard unsupported
    // shape.
    deliver(&s, text.as_bytes())?;
    let target = if s.integration() == Integration::Server {
        crate::contract::InputTarget::Agent
    } else {
        crate::contract::InputTarget::Pty
    };
    // Every delivered input is recorded on the §0 log as an attributed `Input`.
    record_input(resolved, &s.id, text, target);
    Ok(Sent { session_id: s.id })
}

/// Record `session send` as a durable, attributed §0 [`Input`](crate::contract::Input)
/// event (actor = the local human driver) so the log shows who drove + replays the
/// steer. Best-effort + loud: the steer already succeeded, so a §0 logging failure
/// is a warning, not a command failure.
///
/// This opens a fresh [`SessionLog`] and may write concurrently with a transcript
/// tailer. [`SessionLog::append`] serializes those writers with its file lock and
/// re-reads the durable maximum sequence under that lock.
fn record_input(
    resolved: &Pillbox,
    session_id: &str,
    text: &str,
    target: crate::contract::InputTarget,
) {
    use crate::contract::{Actor, Event, Input, Payload};
    let ev = Event::session(
        session_id,
        Payload::Input(Input {
            text: text.to_string(),
            target,
        }),
    )
    .with_actor(Actor::human(local_user()));
    match crate::events::log::SessionLog::open(resolved, session_id) {
        Ok(mut log) => {
            if let Err(e) = log.append(&[ev]) {
                eprintln!("pillbox: warning: couldn't record input on the §0 log: {e:#}");
            }
        }
        Err(e) => eprintln!("pillbox: warning: couldn't open the §0 log to record input: {e:#}"),
    }
}

/// Record an attributed §0 [`Annotation`](crate::contract::Annotation) — the async,
/// keyboard-free "chime in" that does NOT drive the agent (unlike `session send`).
/// Stamped `human(<os user>)`; an orchestrator may later inject it as agent context.
/// Hard-errors on append failure: recording the annotation IS this command's job
/// (vs `record_input`, a side-effect of an already-succeeded send). Shares
/// `record_input`'s single-writer seq caveat (a second `SessionLog` opener) —
/// fine locally; the managed/multiplayer path sequences through the resident DO.
fn session_annotate(resolved: &Pillbox, id: &str, text: &str, anchor: Option<&str>) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    let ev = crate::contract::Event::session(
        &s.id,
        crate::contract::Payload::Annotation(crate::contract::Annotation {
            text: text.to_string(),
            anchor: anchor.unwrap_or_default().to_string(),
        }),
    )
    .with_actor(crate::contract::Actor::human(local_user()));
    crate::events::log::SessionLog::open(resolved, &s.id)?.append(&[ev])?;
    eprintln!("pillbox: annotated session `{}`", s.id);
    Ok(())
}

/// The local human identity for §0 actor attribution — the OS user, else `local`.
fn local_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "local".into())
}

fn session_pull(resolved: &Pillbox, id: &str, to: Option<&std::path::Path>) -> Result<()> {
    let session = session::resolve(resolved, id)?;
    let target = match to {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|e| PillboxError::runtime("session pull", format!("resolve cwd: {e}")))?
            .join(format!("session-{}", session.id)),
    };
    let result = session::result_snapshot_of(resolved, &session)?;
    match rehydrate_result(
        &session,
        result.as_deref(),
        resolved,
        &target,
        "session pull",
    )? {
        RehydrateSource::Snapshot(handle) => println!(
            "pillbox: ✓ restored session `{}` (snapshot `{}`) into {}",
            session.id,
            handle.short(),
            target.display()
        ),
        RehydrateSource::LiveClone => println!(
            "pillbox: ✓ restored session `{}` (live workspace) into {}",
            session.id,
            target.display()
        ),
    }
    Ok(())
}

/// Which source [`rehydrate_result`] recovered a session's result tree from.
pub(crate) enum RehydrateSource {
    /// The agent's `result_snapshot` from the rustic repo (canonical; survives
    /// `session rm`). Carries the handle that was restored.
    Snapshot(crate::workspace::SnapshotHandle),
    /// The live backend workspace clone (a libkrun headless session that nothing
    /// snapshots). Only available while the session is alive.
    LiveClone,
}

/// Rehydrate a finished session's result tree into `target` (created if
/// missing), then report which source it came from. No stdout — callers format
/// their own banner. The shared core behind `session pull` (one session) and
/// `collect` (a batch). `action` is the user-facing command label stamped into
/// any error (so a `collect` failure reports "collect failed", not "session
/// pull failed").
///
/// Two recovery sources, in priority order:
///   1. `result_snapshot` — the agent pushed its result tree into the rustic
///      repo, and the run's terminal event names it (`session done
///      --result-snapshot`, or a managed run's finish). Snapshot-backed,
///      survives `session rm`. The canonical path.
///   2. The live backend workspace clone — a libkrun server/detached session
///      runs headless against a CoW clone that nothing ever snapshots (no
///      in-sandbox wrapper calls `session done` for it), so its edits would be
///      stranded on disk until teardown scrubs the clone. While the session is
///      alive (it lives until `session rm`) copy them out directly. No rustic
///      push — this works for the global pillbox too (which owns no repo).
pub(crate) fn rehydrate_result(
    session: &session::Session,
    result_snapshot: Option<&str>,
    resolved: &Pillbox,
    target: &std::path::Path,
    action: &'static str,
) -> Result<RehydrateSource> {
    use crate::workspace::{SnapshotHandle, WorkspaceBackend};
    if let Some(handle_str) = result_snapshot {
        let backend = resolved.workspace()?;
        std::fs::create_dir_all(target)
            .map_err(|e| PillboxError::runtime(action, format!("create {target:?}: {e}")))?;
        let handle = SnapshotHandle::new(handle_str.to_string());
        backend.pull(target, Some(&handle))?;
        return Ok(RehydrateSource::Snapshot(handle));
    }

    if let Some(clone) = live_workspace_clone(session) {
        std::fs::create_dir_all(target)
            .map_err(|e| PillboxError::runtime(action, format!("create {target:?}: {e}")))?;
        copy_dir_into(&clone, target).map_err(|e| {
            PillboxError::runtime(
                action,
                format!("copy live workspace {}: {e}", clone.display()),
            )
        })?;
        return Ok(RehydrateSource::LiveClone);
    }

    Err(PillboxError::runtime(
        action,
        format!(
            "session `{}` has no result to pull — no result_snapshot and no \
             live workspace clone (the agent hasn't finished, or the session \
             was already torn down)",
            session.id
        ),
    )
    .with_next(format!("pillbox session info {}", session.id))
    .into())
}

/// The on-disk path of a session's live backend workspace clone, if the backend
/// keeps one (libkrun: the CoW clone the guest mounts and the agent edits). Only
/// returned when the directory still exists — a torn-down session's clone is
/// gone. `None` for backends without a host-visible result tree.
pub(crate) fn live_workspace_clone(session: &session::Session) -> Option<std::path::PathBuf> {
    let path = sandbox::live_session(session)
        .ok()
        .and_then(|ls| ls.workspace_path().ok())?;
    path.is_dir().then_some(path)
}

/// Recursively copy the contents of `src` into the existing directory `dst`
/// (entries land at `dst/<name>`, not under a `src`-named subdir). Symlinks are
/// recreated as links; everything else is byte-copied. Backs `session pull`'s
/// live-clone fallback — the clone is already secret-scrubbed at creation
/// (`cow_clone_and_scrub`), so there's nothing to re-filter here.
fn copy_dir_into(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let link_target = std::fs::read_link(&from)?;
            // Replace any existing entry so a re-pull into the same dir is idempotent.
            let _ = std::fs::remove_file(&to);
            std::os::unix::fs::symlink(link_target, &to)?;
        } else if ft.is_dir() {
            std::fs::create_dir_all(&to)?;
            copy_dir_into(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Drain a session's durable raw §0 capture into its `log.jsonl`, post-hoc and
/// idempotent — the "§0 drain" for headless/batch runs (the optimization loop)
/// where no live `watch`/`subscribe` filled the log. The reparented guest
/// outlives `run`, so a host-side live tailer can't persist for it; but the
/// guest's `/event` capture file does, so we read it to EOF after the turn and
/// the full trajectory lands in the canonical log. Idempotent via a `.ingested`
/// marker: a second call is a no-op (re-draining would duplicate, since the log
/// stamps fresh seqs). Run BEFORE `session score` so trajectory events precede
/// the `scored` event in seq order.
fn session_ingest(resolved: &Pillbox, id: &str, json: bool) -> Result<()> {
    let session = session::resolve(resolved, id)?;
    let marker = session::session_dir(resolved, &session.id)?.join(".ingested");
    if marker.exists() {
        if json {
            println!(
                r#"{{"version":1,"session":"{}","ingested":0,"status":"already-ingested"}}"#,
                session.id
            );
        } else {
            println!("pillbox: session `{}` already ingested (no-op)", session.id);
        }
        return Ok(());
    }

    // Post-hoc drain through the plane. Only a backend with a headless capture file
    // supports it (libkrun server agents); others reject — they drain live through
    // `session subscribe`/`watch`. The impl also defers to a live detached §0
    // producer (returns 0 rather than double-writing the log).
    let n = sandbox::live_session(&session)?.ingest(resolved)?;
    // The §0 log is now drained — if this was a `--memory` server run, capture it into kypp + record
    // briefed-claim usage (the brief the bring-up stashed). No-op otherwise. Before the marker so a
    // failed capture can retry on a re-ingest; the marker then makes the whole step run once.
    if let Ok(dir) = session::session_dir(resolved, &session.id) {
        crate::memory::capture_session(&dir, &session.id);
    }
    std::fs::write(&marker, b"").map_err(|e| {
        PillboxError::runtime("session ingest", format!("write ingest marker: {e}"))
    })?;
    if json {
        println!(
            r#"{{"version":1,"session":"{}","ingested":{n},"status":"ok"}}"#,
            session.id
        );
    } else {
        println!(
            "pillbox: ✓ drained {n} §0 event(s) into session `{}` log",
            session.id
        );
    }
    Ok(())
}

/// Read a session's durable §0 log (`log.jsonl`), filtered by payload `--type`
/// and/or trimmed to the `--last` match, as JSONL on stdout — the structured §0
/// read that replaces opening the on-disk log by hand. Filtering is on the
/// serialized payload `type` tag (not a 25-arm enum match that would drift from
/// `Payload`); a missing log reads as empty (see [`SessionLog::read_from`]).
fn session_log(
    resolved: &Pillbox,
    id: &str,
    types: &[String],
    last: bool,
    from: u64,
) -> Result<()> {
    use std::io::Write;

    let matched = select_log_events(log_events(resolved, id, types, from)?, last)?;

    // One writer, one flush — a large trajectory dump shouldn't pay a syscall
    // per line. BrokenPipe (downstream `head`/`grep -q` closed early) is a clean
    // exit, not an error.
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for v in &matched {
        if let Err(e) = writeln!(out, "{v}") {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(PillboxError::runtime("session log", format!("write: {e}")).into());
        }
    }
    out.flush().ok();
    Ok(())
}

/// A session's durable §0 events from seq `from` on, kept when their payload
/// `type` tag is in `types` (empty keeps all) — `session log` without the JSONL
/// rendering. A missing log reads as empty (see [`SessionLog::read_from`]).
///
/// [`SessionLog::read_from`]: crate::events::log::SessionLog::read_from
fn log_events(
    resolved: &Pillbox,
    id: &str,
    types: &[String],
    from: u64,
) -> Result<Vec<crate::contract::Event>> {
    let session = session::resolve(resolved, id)?;
    let log = crate::events::log::SessionLog::open(resolved, &session.id)?;
    filter_events_by_type(log.read_from(from)?, types)
}

/// Keep the events whose serialized payload `type` tag is in `types` (empty =
/// keep all). Pure (no I/O) so the `--type` semantics are unit-testable.
fn filter_events_by_type(
    events: Vec<crate::contract::Event>,
    types: &[String],
) -> Result<Vec<crate::contract::Event>> {
    if types.is_empty() {
        return Ok(events);
    }
    let want: std::collections::HashSet<&str> = types.iter().map(String::as_str).collect();
    let mut matched = Vec::new();
    for ev in events {
        let payload = serde_json::to_value(&ev.payload)
            .map_err(|e| PillboxError::runtime("session log", format!("serialize event: {e}")))?;
        // Match on the serialized payload `type` tag. A foreign/forward payload
        // lands as `Payload::Unknown`, which re-serializes as `{"type":"unknown"}`
        // — so `--type unknown` deliberately selects it; a missing tag (shouldn't
        // happen) is unmatchable.
        if payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| want.contains(t))
        {
            matched.push(ev);
        }
    }
    Ok(matched)
}

/// Render events as `session log` prints them: one JSON value per event,
/// trimmed to the last one when `last`.
fn select_log_events(
    mut events: Vec<crate::contract::Event>,
    last: bool,
) -> Result<Vec<serde_json::Value>> {
    if last && events.len() > 1 {
        events.drain(..events.len() - 1);
    }
    events
        .iter()
        .map(|ev| {
            serde_json::to_value(ev).map_err(|e| {
                PillboxError::runtime("session log", format!("serialize event: {e}")).into()
            })
        })
        .collect()
}

/// `session artifact …` — write/read a structured artifact + its blob.
fn session_artifact(resolved: &Pillbox, action: crate::cli::ArtifactAction) -> Result<()> {
    use crate::cli::ArtifactAction;
    match action {
        ArtifactAction::Put {
            id,
            kind,
            summary,
            content_type,
            class,
            worker,
            file,
            json,
        } => session_artifact_put(
            resolved,
            &id,
            &kind,
            summary.as_deref(),
            content_type.as_deref(),
            class,
            worker.as_deref(),
            file.as_deref(),
            json,
        ),
        ArtifactAction::Get { id, r#ref } => session_artifact_get(resolved, &id, &r#ref),
    }
}

/// Store an artifact body (from `--file` or stdin) in the session's content-
/// addressed blob store and append an `artifact` §0 event referencing it — the
/// host-side hook a grader / judge / explorer uses to attach output without
/// inlining it into the transcript. The blob is content-addressed (idempotent),
/// the log line stays small (a typed ref), and the body is fetched back with
/// `session artifact get --ref`. Stamped `service:artifact` (the generic CLI
/// producer); an in-process producer like dispatch stamps its own actor.
#[allow(clippy::too_many_arguments)] // a CLI leaf handler — args mirror parsed flags 1:1
fn session_artifact_put(
    resolved: &Pillbox,
    id: &str,
    kind: &str,
    summary: Option<&str>,
    content_type: Option<&str>,
    class: crate::cli::ArtifactClassArg,
    worker: Option<&str>,
    file: Option<&std::path::Path>,
    json: bool,
) -> Result<()> {
    use std::io::Read;

    if kind.trim().is_empty() {
        return Err(PillboxError::usage("session artifact put", "--kind must not be empty").into());
    }
    let session = session::resolve(resolved, id)?;

    // Body from --file, else stdin (the pipe shape: `… | pillbox session artifact put`).
    let body = match file {
        Some(p) => std::fs::read(p).map_err(|e| {
            PillboxError::runtime("session artifact put", format!("read {}: {e}", p.display()))
        })?,
        None => {
            let mut buf = Vec::new();
            std::io::stdin().read_to_end(&mut buf).map_err(|e| {
                PillboxError::runtime("session artifact put", format!("read stdin: {e}"))
            })?;
            buf
        }
    };

    let store = crate::events::blob::BlobStore::open(resolved, &session.id)?;
    let blob_ref = store.put(&body)?;
    let artifact = crate::contract::Artifact {
        kind: kind.to_string(),
        summary: summary.unwrap_or_default().to_string(),
        content_type: content_type.unwrap_or_default().to_string(),
        class: match class {
            crate::cli::ArtifactClassArg::Content => crate::contract::ArtifactClass::Content,
            crate::cli::ArtifactClassArg::Signal => crate::contract::ArtifactClass::Signal,
        },
        blob_ref: blob_ref.clone(),
        bytes: body.len() as u64,
        worker_id: worker.unwrap_or_default().to_string(),
    };

    let mut log = crate::events::log::SessionLog::open(resolved, &session.id)?;
    let seq = log.append(&[crate::contract::Event::session(
        &session.id,
        crate::contract::Payload::Artifact(artifact.clone()),
    )
    .with_actor(crate::contract::Actor::service("artifact"))])?;

    if json {
        println!("{}", artifact_ref_json(&session.id, &artifact, seq));
    } else {
        println!(
            "pillbox: ✓ artifact `{}` ({} bytes) → seq {seq}  ref {}",
            artifact.kind, artifact.bytes, artifact.blob_ref
        );
    }
    Ok(())
}

/// Read an artifact body by blob ref and write it to stdout — the lazy
/// dereference of a `blobRef` seen in `session log --type artifact`. Resolves
/// the session record (consistent with `score`/`log`), validates the ref is a
/// bare sha256 handle (the traversal guard lives in `BlobStore`), then streams
/// the bytes; a broken downstream pipe is a clean exit.
fn session_artifact_get(resolved: &Pillbox, id: &str, blob_ref: &str) -> Result<()> {
    use std::io::Write;

    let session = session::resolve(resolved, id)?;
    let store = crate::events::blob::BlobStore::open(resolved, &session.id)?;
    let body = store.get(blob_ref)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match out.write_all(&body).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(PillboxError::runtime("session artifact get", format!("write: {e}")).into()),
    }
}

/// The `artifact put --json` reference envelope — the artifact event body plus
/// a `{version, session, seq}` wrapper, so a caller (the eval loop, an
/// orchestrator) reads the ref directly without scraping the §0 log. serde-built
/// from the `Artifact` itself so the `--json` surface can't drift from the
/// logged event (and `skip_serializing_if` rules carry through).
fn artifact_ref_json(
    session_id: &str,
    artifact: &crate::contract::Artifact,
    seq: u64,
) -> serde_json::Value {
    let mut v = serde_json::to_value(artifact).unwrap_or(serde_json::Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("version".into(), serde_json::json!(1));
        obj.insert("session".into(), serde_json::json!(session_id));
        obj.insert("seq".into(), serde_json::json!(seq));
    }
    v
}

/// Run `exec_cmd` over `dir` in a one-shot grader microVM: the same runner
/// rootfs and toolchain the agent had, offline unless `egress` names hosts, no
/// credentials. Returns the exit code and raw console output; the start marker
/// is still in it (see [`grader::grader_output_after_start`]).
fn run_sandbox_grader(
    resolved: &Pillbox,
    dir: &std::path::Path,
    exec_cmd: &str,
    egress: &[String],
    drop_privileges: bool,
) -> Result<(i32, String)> {
    let (prelude, command) = grader::sandbox_launch(exec_cmd, drop_privileges);
    let exec = sandbox::OneShotExec {
        workspace: dir,
        // The cwd graders have always run in.
        guest_dir: "/grade",
        prelude,
        command,
        egress_allow: egress,
        timeout: grade_timeout(),
    };
    match sandbox::SubstrateKind::Libkrun
        .backend()?
        .run_once(resolved, &exec)?
    {
        sandbox::OneShotOutcome::Exited { code, output } => Ok((code, output)),
        sandbox::OneShotOutcome::TimedOut => anyhow::bail!(
            "the grader ran past its {}s deadline and was stopped (set PILLBOX_GRADE_TIMEOUT to change it)",
            exec.timeout.as_secs()
        ),
        sandbox::OneShotOutcome::OutputOverflow { cap_bytes } => anyhow::bail!(
            "the grader printed more than {} MiB and was not scored",
            cap_bytes >> 20
        ),
    }
}

/// How long one grader VM may run. Worker code runs inside the grade (tests,
/// build scripts), so a hang must cost the worker its grade, not stall the whole
/// dispatch. Override with `PILLBOX_GRADE_TIMEOUT` (seconds).
fn grade_timeout() -> std::time::Duration {
    const DEFAULT_GRADE_TIMEOUT_SECS: u64 = 1800;
    let secs = std::env::var("PILLBOX_GRADE_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_GRADE_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs)
}

/// Externally grade a session's result and record it as a verifiable `scored`
/// §0 event — the reward channel the optimization loops gate on. Runs the grader
/// (via `sh -c`) with cwd = the graded workspace: `workspace` if given, else a
/// rehydrated snapshot (`snapshot`, or the session's `result_snapshot`). The
/// grader's **exit status** is the verifiable pass/fail (NOT the agent's
/// `session done` self-report); its combined output is the feedback gradient.
/// `--cmd` is one command; `--rubric FILE` is N named criteria → per-criterion
/// verdicts + a fractional score. `--in-sandbox` runs it in a one-shot microVM.
///
/// Run a compiled grader script on the host in `dir` → `(exit code, combined
/// raw output)`. The host path of `session score`, and [`grade_dir`].
fn run_host_grader(dir: &std::path::Path, exec_cmd: &str) -> Result<(i32, String)> {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(exec_cmd)
        .current_dir(dir)
        .output()
        .map_err(|e| PillboxError::runtime("session score", format!("run grader: {e}")))?;
    Ok((
        out.status.code().unwrap_or(-1),
        grader::combine_streams(&out.stdout, &out.stderr),
    ))
}

/// Grade a plain directory with a `--cmd` xor `--rubric` grader on the host,
/// with no session and no §0 record — the same verdict `session score` would
/// produce for that dir. `dispatch --baseline-check` uses it to grade the
/// trusted bookmark before any worker exists; worker grades run in the
/// microVM instead (a worker's tree is the untrusted one).
pub(crate) fn grade_dir(
    dir: &std::path::Path,
    cmd: Option<&str>,
    rubric: Option<&std::path::Path>,
) -> Result<crate::contract::Scored> {
    let spec = grader::GraderSpec::resolve(cmd, rubric)?;
    let (code, raw) = run_host_grader(dir, &spec.exec_command())?;
    let result = grader::grade_result(&spec, code, raw);
    Ok(crate::contract::Scored {
        grader: spec.label(),
        passed: result.passed,
        score: result.score,
        feedback: result.feedback,
        criteria: result.criteria,
    })
}

fn session_score(resolved: &Pillbox, id: &str, request: &ScoreRequest, json: bool) -> Result<()> {
    let ScoreOutcome {
        session_id,
        scored,
        seq,
    } = score(resolved, id, request)?;
    if json {
        println!("{}", score_verdict_json(&session_id, &scored, seq));
    } else {
        let mark = if scored.passed { "✓" } else { "✗" };
        println!(
            "pillbox: {mark} session `{}` scored {:.2} ({})",
            session_id,
            scored.score,
            if scored.passed { "passed" } else { "failed" }
        );
        println!("  grader: {}", scored.grader);
        // List each criterion for a rubric grade — the at-a-glance "which failed".
        for c in &scored.criteria {
            println!("  {} {}", if c.passed { "✓" } else { "✗" }, c.name);
        }
    }
    Ok(())
}

/// What to grade and how — the `session score` flags as one value.
// No Default: every caller states `in_sandbox`, so host grading is never an omission.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScoreRequest<'a> {
    /// One grader command (exclusive with `rubric`).
    pub(crate) cmd: Option<&'a str>,
    /// A rubric file of named criteria (exclusive with `cmd`).
    pub(crate) rubric: Option<&'a std::path::Path>,
    /// Snapshot to grade; defaults to the session's `result_snapshot`.
    pub(crate) snapshot: Option<&'a str>,
    /// A directory to grade instead of any snapshot.
    pub(crate) workspace: Option<&'a std::path::Path>,
    /// Grade in a one-shot grader microVM instead of on the host.
    pub(crate) in_sandbox: bool,
    /// Hosts the grader microVM may reach (`in_sandbox` only).
    pub(crate) grader_egress: &'a [String],
    /// Run the grader as the unprivileged user (`in_sandbox` only).
    pub(crate) drop_privileges: bool,
}

/// A recorded grade: the verdict and where it landed on the §0 log.
#[derive(Debug)]
pub(crate) struct ScoreOutcome {
    /// The full id the given id/prefix resolved to.
    pub(crate) session_id: String,
    pub(crate) scored: crate::contract::Scored,
    /// The log seq of the appended `Scored` event.
    pub(crate) seq: u64,
}

/// Grade a session's result and record the verdict on its §0 log as a
/// `service(grader)` `Scored` event — `session score` without the rendering.
pub(crate) fn score(resolved: &Pillbox, id: &str, request: &ScoreRequest) -> Result<ScoreOutcome> {
    use crate::workspace::{SnapshotHandle, WorkspaceBackend};
    let ScoreRequest {
        cmd,
        rubric,
        snapshot,
        workspace,
        in_sandbox,
        grader_egress,
        drop_privileges,
    } = *request;

    // Egress is a property of the in-sandbox grader-VM's network fence; on the
    // host grader there's nothing to fence (it already has the host's network).
    if !grader_egress.is_empty() && !in_sandbox {
        return Err(PillboxError::usage(
            "session score",
            "--grader-egress only applies to --in-sandbox (the host grader uses the host network)",
        )
        .into());
    }
    if drop_privileges && !in_sandbox {
        return Err(PillboxError::usage(
            "session score",
            "--drop-privileges only applies to --in-sandbox (the host grader is the host user)",
        )
        .into());
    }

    // Resolve the grader (one --cmd, or a --rubric file parsed + compiled to one
    // script) — the marker protocol + scoring policy lives in `grader`.
    let spec = grader::GraderSpec::resolve(cmd, rubric)?;
    let exec_cmd = spec.exec_command();
    let session = session::resolve(resolved, id)?;

    // Resolve the dir to grade. --workspace wins; else rehydrate a snapshot into
    // a tempdir that must outlive the grader, so keep it bound until fn end.
    let mut _grade_tmp: Option<tempfile::TempDir> = None;
    let grade_dir: std::path::PathBuf = if let Some(ws) = workspace {
        ws.to_path_buf()
    } else {
        let handle_str = match snapshot {
            Some(snapshot) => Some(snapshot.to_string()),
            None => session::result_snapshot_of(resolved, &session)?,
        }
        .ok_or_else(|| {
            PillboxError::usage(
                "session score",
                format!("session `{}` has no result_snapshot to grade", session.id),
            )
            .with_next(format!(
                "pillbox session score {} --cmd \"…\" --workspace DIR",
                session.id
            ))
        })?;
        let tmp = tempfile::tempdir()
            .map_err(|e| PillboxError::runtime("session score", format!("temp dir: {e}")))?;
        resolved
            .workspace()?
            .pull(tmp.path(), Some(&SnapshotHandle::new(handle_str)))?;
        let p = tmp.path().to_path_buf();
        _grade_tmp = Some(tmp);
        p
    };

    // The grader's exit status IS the verifiable grade — we run it + record what
    // it reports, never the agent's claim. Keep the output RAW (uncapped): a
    // rubric's frame markers are interspersed, so capping here (tail-only) could
    // drop early criteria. `--in-sandbox` runs it in a one-shot microVM.
    let (code, raw) = if in_sandbox {
        let (code, raw) = run_sandbox_grader(
            resolved,
            &grade_dir,
            &exec_cmd,
            grader_egress,
            drop_privileges,
        )?;
        (code, grader::grader_output_after_start(code, &raw)?)
    } else {
        run_host_grader(&grade_dir, &exec_cmd)?
    };
    // In the microVM a missing grader tool is the runner image's gap, not the
    // worker's: error out so it never reads as a failed grade.
    if in_sandbox {
        grader::refuse_missing_tool(&spec, code, &raw)?;
    }

    // Score the (exit, output) into a verdict — binary for --cmd, fractional +
    // per-criterion for --rubric (the policy lives in `grader`).
    let result = grader::grade_result(&spec, code, raw);
    let scored = crate::contract::Scored {
        grader: spec.label(),
        passed: result.passed,
        score: result.score,
        feedback: result.feedback,
        criteria: result.criteria,
    };

    // Record on the durable §0 log — the source of truth the meta-harness reads.
    let mut log = crate::events::log::SessionLog::open(resolved, &session.id)?;
    // The grade is an external verifier's verdict, not the agent's — stamp `service`.
    let seq = log.append(&[crate::contract::Event::session(
        &session.id,
        crate::contract::Payload::Scored(scored.clone()),
    )
    .with_actor(crate::contract::Actor::service("grader"))])?;
    Ok(ScoreOutcome {
        session_id: session.id,
        scored,
        seq,
    })
}

/// The `score --json` verdict — the structured result a caller reads instead of
/// scraping stdout or the §0 log. The verdict body IS the `Scored` event —
/// serialize it once (so the `--json` surface and the §0 log event can't diverge,
/// and `Scored`'s `skip_serializing_if` rules carry through, e.g. empty `criteria`
/// omitted), then add the `version`/`session`/`seq` envelope. serde-built (not a
/// format string), so arbitrary `feedback` is escaped correctly. `seq` is the
/// appended event's log seq, for a §0 follow-up.
fn score_verdict_json(
    session_id: &str,
    scored: &crate::contract::Scored,
    seq: u64,
) -> serde_json::Value {
    let mut v = serde_json::to_value(scored).unwrap_or(serde_json::Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("version".into(), serde_json::json!(1));
        obj.insert("session".into(), serde_json::json!(session_id));
        obj.insert("seq".into(), serde_json::json!(seq));
    }
    v
}

fn session_prune(resolved: &Pillbox, dry_run: bool) -> Result<()> {
    // Single-pass classification: `Session::expiry_status` parses
    // `expires_at` once and returns a typed enum. We collect the
    // expired records and warn on malformed in the same loop — no
    // double scan, no two-predicate drift, no duplicate RFC3339
    // parse per session. Malformed records are left in place
    // (corrupt timestamp shouldn't silently drop user data).
    let mut expired: Vec<session::Session> = Vec::new();
    for s in session::list(resolved)? {
        match s.expiry_status() {
            session::ExpiryStatus::Malformed(value) => {
                eprintln!(
                    "pillbox: warning: session `{}` has malformed expires_at \
                     `{value}`; leaving in place (fix the record manually).",
                    s.id
                );
            }
            session::ExpiryStatus::Expired => expired.push(s),
            session::ExpiryStatus::Active | session::ExpiryStatus::NotSet => {}
        }
    }
    if expired.is_empty() {
        println!("pillbox: no sessions past their TTL — nothing to prune.");
        return Ok(());
    }
    if dry_run {
        println!(
            "pillbox: would prune {} session(s) (--dry-run):",
            expired.len()
        );
        for s in &expired {
            let exp = s.expires_at.as_deref().unwrap_or("(none)");
            println!(
                "  {}  expires_at={exp}  backend={}",
                s.id,
                s.substrate.label()
            );
        }
        return Ok(());
    }
    // Drive `session rm` per record. Each call kills the sandbox and
    // deletes the local record. Errors are logged but don't abort the
    // loop — a single bad record shouldn't prevent pruning the rest.
    let mut pruned = 0usize;
    let mut failed = 0usize;
    for s in &expired {
        match session_rm(resolved, &s.id) {
            Ok(()) => pruned += 1,
            Err(e) => {
                eprintln!("pillbox: prune {}: {e}", s.id);
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("pillbox: pruned {pruned}, {failed} failed (see above)");
    } else {
        println!("pillbox: ✓ pruned {pruned} session(s).");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn session_done(
    resolved: &Pillbox,
    id: &str,
    status: DoneStatus,
    reason: Option<String>,
    exit_code: Option<i32>,
    trace_path: Option<String>,
    result_snapshot: Option<String>,
) -> Result<()> {
    // Defense-in-depth on the id arg. `Session::new_id` produces 12
    // ascii-hex chars; the registry-resolve path enforces this via
    // length checks + filename lookup. The sandbox-side stub path
    // (no registry record) skips that gate, so the id flows straight
    // into the event payload and gets printed to stdout. Reject
    // anything that isn't ascii-alphanumeric (or `-` for forward-compat
    // with longer ids) and bound the length so a hostile orchestrator
    // can't make us emit a multi-megabyte "id" field.
    validate_session_id(id)?;
    // Two paths sharing a CLI surface:
    //   - host-side: registry has the record. The terminal line in the
    //     host's lifecycle sink carries `--result-snapshot`, which is
    //     where `session pull <id>` finds it.
    //   - sandbox-side: no record locally (the host owns it). The event
    //     fires with the snapshot in the payload, and an orchestrator's
    //     webhook listener can call `session done` on the host to record
    //     it there.
    //
    // `Option<Session>` carries the host-vs-sandbox distinction
    // through the event-emit boundary cleanly — no empty-string
    // stub-detection hack, no "is this real?" probes downstream.
    let record = session::read(resolved, id)?;
    let event = match status {
        DoneStatus::Ok => events::EventType::SessionCompleted {
            exit_code,
            trace_path,
            result_snapshot,
        },
        DoneStatus::Failed => events::EventType::SessionFailed {
            reason: reason.unwrap_or_else(|| "agent failed".to_string()),
            exit_code,
            trace_path,
            result_snapshot,
        },
    };
    // The terminal event is the run's outcome and result snapshot; the record is never rewritten.
    events::record_session_end(resolved, event, id, record.as_ref())?;
    let label = match status {
        DoneStatus::Ok => "completed",
        DoneStatus::Failed => "failed",
    };
    println!("pillbox: ✓ session `{id}` marked {label}");
    Ok(())
}

/// Validate a session id passed on the command line. Accepts the
/// 12-hex-char form `Session::new_id` mints today, and tolerates up
/// to 64 chars of `[A-Za-z0-9-]` for forward compatibility with
/// longer ids. Anything outside that bucket is a usage error.
///
/// Public to the crate so `pillbox run --parent <id>` can apply the
/// same shape check at its CLI boundary before stashing the value in
/// `PILLBOX_PARENT_SESSION_ID`.
pub(crate) fn validate_session_id(id: &str) -> Result<()> {
    const MAX_LEN: usize = 64;
    if id.is_empty() {
        return Err(PillboxError::usage("session", "session id is empty").into());
    }
    if id.len() > MAX_LEN {
        return Err(PillboxError::usage(
            "session",
            format!("session id is {} chars, max {MAX_LEN}", id.len()),
        )
        .into());
    }
    if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(PillboxError::usage(
            "session",
            format!("session id `{id}` contains characters outside [A-Za-z0-9-]"),
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_line_says_only_the_record_went_for_a_managed_session() {
        use crate::sandbox::Substrate;
        let mut s = session::Session::test_fixture();
        let managed = Substrate::Managed(crate::sandbox::managed::ManagedHandle {
            extra: Default::default(),
            endpoint: "https://w.example.workers.dev".into(),
            execution_session_id: s.id.clone(),
        });
        for (substrate, line) in [
            (
                managed,
                "pillbox: ✓ managed session `abc123def456` record removed.",
            ),
            (
                Substrate::Libkrun(None),
                "pillbox: ✓ session `abc123def456` removed.",
            ),
            (
                Substrate::from_legacy("docker", "0123"),
                "pillbox: ✓ session `abc123def456` removed.",
            ),
        ] {
            s.substrate = substrate;
            assert_eq!(removed_line(&s), line, "{:?}", s.substrate);
        }
    }

    #[test]
    fn session_tokens_distinguish_missing_from_measured_zero() {
        use crate::contract::{Event, Payload, Usage, UsageSource};
        use crate::cost::RunCostEnvelope;

        assert_eq!(
            format_session_tokens(&[], &RunCostEnvelope::from_events(&[])),
            "tokens: unavailable (no token counts recorded)"
        );
        let mut usage = Usage {
            message_id: "usage:1".into(),
            input_tokens: None,
            output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cost_usd: None,
            source: UsageSource::Native,
        };
        let missing = [Event::session("cost-test", Payload::Usage(usage.clone()))];
        assert_eq!(
            format_session_tokens(&missing, &RunCostEnvelope::from_events(&missing)),
            "tokens: unavailable (no token counts recorded)"
        );
        usage.input_tokens = Some(0);
        usage.output_tokens = Some(0);
        usage.cache_read_input_tokens = Some(0);
        usage.cache_creation_input_tokens = Some(0);
        let measured = [Event::session("cost-test", Payload::Usage(usage))];
        assert_eq!(
            format_session_tokens(&measured, &RunCostEnvelope::from_events(&measured)),
            "tokens: input=0 output=0 cache_read=0 cache_create=0"
        );
    }

    #[test]
    fn detached_producer_lock_is_scoped_per_session() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        let held = DetachedProducerLock::try_acquire(first_dir.path()).unwrap();

        let error = DetachedProducerLock::try_acquire(first_dir.path())
            .err()
            .expect("a second producer must not acquire the same session lock");
        assert!(error
            .to_string()
            .contains("another detached transcript producer"));
        DetachedProducerLock::try_acquire(second_dir.path())
            .expect("another session has an independent producer lock");

        drop(held);
        // Parallel tests can fork while the lock is held. CLOEXEC releases an
        // inherited descriptor at exec, so allow that transient owner to finish.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match DetachedProducerLock::try_acquire(first_dir.path()) {
                Ok(_) => break,
                Err(error) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "dropping the producer must release its session lock: {error:#}"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn discover_watcher_failure_exits_process_and_allows_replacement() {
        const CHILD_ENV: &str = "PILLBOX_TEST_TRANSCRIPT_PRODUCER_FAILURE_CHILD";
        const CHILD_EXIT: i32 = 73;

        if std::env::var_os(CHILD_ENV).is_some() {
            let tailer = events::transcripts::TailerHandle::finished_for_test(Err(
                anyhow::anyhow!("synthetic transcript watcher failure"),
            ));
            let error = wait_for_discover_tailer(tailer)
                .expect_err("synthetic watcher termination must fail the producer");
            eprintln!("{error:#}");
            std::process::exit(CHILD_EXIT);
        }

        crate::test_util::with_isolated_home("session-transcript-health", || {
            let resolved = crate::pillbox::global();
            let session = session::Session::test_fixture();
            session::write(&resolved, &session).unwrap();
            let session_dir = session::session_dir(&resolved, &session.id).unwrap();

            let current_test = std::env::current_exe().unwrap();
            let test_name =
                "commands::session::tests::discover_watcher_failure_exits_process_and_allows_replacement";
            let child = std::process::Command::new(current_test)
                .args(["--exact", test_name, "--nocapture"])
                .env(CHILD_ENV, "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id() as i32;
            std::fs::write(session_dir.join(session::TAILER_PID_FILE), pid.to_string()).unwrap();

            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(CHILD_EXIT), "stderr: {stderr}");
            assert!(
                stderr.contains("detached transcript discovery producer terminated")
                    && stderr.contains("synthetic transcript watcher failure"),
                "terminal error must retain lifecycle and watcher context: {stderr}"
            );

            // The stale pid stamp remains, but the exited subprocess must not be
            // treated as the sole producer. The normal live-reader path is now
            // eligible to start its replacement tailer.
            assert_eq!(session::tailer_pid(&session_dir), Some(pid));
            assert!(!session::detached_tailer_alive(&resolved, &session));
        });
    }

    #[test]
    fn model_profile_contract_session_json_projects_sourced_runtime_evidence() {
        let mut s = session::Session::test_fixture();
        s.agent_id = "opencode".into();
        s.server = Some(session::ServerSession {
            agent_session_id: "ses_native".into(),
            model: "openai/gpt-5.6-luna".into(),
            temperature: None,
        });
        s.requested_execution = Some(
            crate::contract::RequestedRunProfile::parse(
                "openai/gpt-5.6-luna",
                Some("luna".into()),
                Some(crate::contract::ReasoningEffort::Medium),
            )
            .unwrap(),
        );
        let served = events::status::SourcedEvidence {
            evidence: crate::contract::ServedRunProfileEvidence::Reported {
                profile: crate::contract::ServedRunProfile {
                    provider: Some("openai".into()),
                    model: "gpt-5.6-luna".into(),
                    profile: Some("luna".into()),
                    reasoning_profile: Some("medium".into()),
                },
            },
            seq: 18,
        };
        let limits = events::status::SourcedEvidence {
            evidence: crate::contract::EffectiveRuntimeLimitsEvidence::Reported {
                limits: crate::contract::EffectiveRuntimeLimits {
                    context_window_tokens: Some(200_000),
                    max_output_tokens: Some(32_000),
                    supported_reasoning_profiles: vec!["medium".into(), "high".into()],
                },
            },
            seq: 20,
        };

        let v = session_json_with_status(
            &s,
            &session::RunFacts::default(),
            events::status::SessionStatus::NeedsInput,
            Some(&served),
            Some(&limits),
        );
        assert_eq!(
            v["execution"]["effective_limits"],
            serde_json::json!({
                "status": "reported",
                "contextWindowTokens": 200000,
                "maxOutputTokens": 32000,
                "supportedReasoningProfiles": ["medium", "high"],
                "source": { "session_id": "abc123def456", "seq": 20 }
            })
        );
        assert_eq!(
            v["execution"]["served_model"],
            serde_json::json!({
                "status": "reported",
                "provider": "openai",
                "model": "gpt-5.6-luna",
                "profile": "luna",
                "reasoningProfile": "medium",
                "source": { "session_id": "abc123def456", "seq": 18 }
            })
        );
    }

    #[test]
    fn validate_session_id_accepts_minted_form() {
        // `Session::new_id` produces 12 hex chars.
        validate_session_id("abcdef012345").unwrap();
    }

    #[test]
    fn copy_dir_into_recreates_tree_files_and_symlinks() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // file at root, nested file, and a symlink to the root file.
        std::fs::write(src.path().join("a.txt"), b"alpha").unwrap();
        std::fs::create_dir(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"bravo").unwrap();
        std::os::unix::fs::symlink("a.txt", src.path().join("link")).unwrap();

        copy_dir_into(src.path(), dst.path()).unwrap();

        // Contents land directly under dst (not under a src-named subdir).
        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"alpha");
        assert_eq!(
            std::fs::read(dst.path().join("sub/b.txt")).unwrap(),
            b"bravo"
        );
        // The symlink is recreated as a link (not dereferenced into a copy).
        let meta = std::fs::symlink_metadata(dst.path().join("link")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(dst.path().join("link")).unwrap(),
            std::path::Path::new("a.txt")
        );
    }

    #[test]
    fn copy_dir_into_is_idempotent_on_rerun() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), b"v1").unwrap();
        std::os::unix::fs::symlink("a.txt", src.path().join("link")).unwrap();

        copy_dir_into(src.path(), dst.path()).unwrap();
        // A second pull into the same dir must overwrite cleanly, not error on the
        // pre-existing symlink (the live-clone fallback re-pull case).
        std::fs::write(src.path().join("a.txt"), b"v2").unwrap();
        copy_dir_into(src.path(), dst.path()).unwrap();

        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"v2");
        assert!(std::fs::symlink_metadata(dst.path().join("link"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn send_records_what_it_delivered_on_the_session_log() {
        crate::test_util::with_isolated_home("session-send-records", || {
            let pb = crate::pillbox::global();
            for (agent, target) in [
                ("opencode", crate::contract::InputTarget::Agent),
                ("claude", crate::contract::InputTarget::Pty),
            ] {
                let mut s = session::Session::test_fixture();
                s.id = format!("send{agent}");
                s.agent_id = agent.into();
                session::write(&pb, &s).unwrap();
                let mut delivered = Vec::new();
                let sent = send_via(&pb, &s.id, "fix it", |to, bytes| {
                    delivered.push((to.id.clone(), bytes.to_vec()));
                    Ok(())
                })
                .unwrap();
                assert_eq!(delivered, [(s.id.clone(), b"fix it".to_vec())]);
                assert_eq!(sent.session_id, s.id);
                let events = crate::events::log::SessionLog::open(&pb, &s.id)
                    .unwrap()
                    .read_from(0)
                    .unwrap();
                assert_eq!(events.len(), 1, "{agent}");
                assert!(
                    matches!(&events[0].payload, crate::contract::Payload::Input(i)
                        if i.text == "fix it" && i.target == target),
                    "{agent}: {:?}",
                    events[0].payload
                );
            }
        });
    }

    /// A session whose backend is unreachable, so a wait reads the existing log
    /// with no tailer and no VM.
    fn turn_fixture(pb: &Pillbox, id: &str) -> session::Session {
        let mut s = session::Session::test_fixture();
        s.id = id.into();
        s.substrate = crate::sandbox::Substrate::from_legacy("e2b", "sb-1");
        session::write(pb, &s).unwrap();
        s
    }

    /// Append the agent's idle signal once the turn's input is on the log.
    fn go_idle_after_input(pb: &Pillbox, id: &str) -> std::thread::JoinHandle<()> {
        use crate::contract::{AttentionReason, AttentionRequired, Event, Payload};
        let (pb, id) = (pb.clone(), id.to_string());
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut log = crate::events::log::SessionLog::open(&pb, &id).unwrap();
            while !log
                .read_from(0)
                .unwrap()
                .iter()
                .any(|ev| matches!(ev.payload, Payload::Input(_)))
            {
                assert!(std::time::Instant::now() < deadline, "input never logged");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            log.append(&[Event::session(
                &id,
                Payload::AttentionRequired(AttentionRequired {
                    reason: AttentionReason::NeedsInput,
                    message: String::new(),
                }),
            )])
            .unwrap();
        })
    }

    #[test]
    fn a_turn_ends_completed_when_the_agent_goes_idle_and_a_retry_reuses_it() {
        use crate::invocation::Status;
        crate::test_util::with_isolated_home("session-turn-idle", || {
            let pb = crate::pillbox::global();
            let s = turn_fixture(&pb, "turnidle");
            let idle = go_idle_after_input(&pb, &s.id);
            let turn = turn_via(&pb, &s.id, "fix it", Some("t1"), None, |_, _| Ok(())).unwrap();
            idle.join().unwrap();
            assert!(!turn.reused);
            assert_eq!(turn.record.status, Status::Completed);
            assert_eq!(turn.record.detail["reason"], "awaiting_input");

            // The same id and input is the recorded turn: nothing is delivered again.
            let again = turn_via(&pb, &s.id, "fix it", Some("t1"), None, |_, _| {
                panic!("a reused turn must not deliver")
            })
            .unwrap();
            assert!(again.reused);
            assert_eq!(again.record.status, Status::Completed);

            // The same id with another input is a different request.
            let conflict = turn_via(&pb, &s.id, "other", Some("t1"), None, |_, _| {
                panic!("a conflicting turn must not deliver")
            });
            assert!(conflict.is_err());
        });
    }

    #[test]
    fn a_turn_whose_delivery_logs_its_whole_end_completes() {
        use crate::contract::{AttentionReason, AttentionRequired, Event, Payload};
        use crate::invocation::Status;
        crate::test_util::with_isolated_home("session-turn-sync", || {
            let pb = crate::pillbox::global();
            let s = turn_fixture(&pb, "turnsync");
            // A managed delivery appends the turn's evidence, its end included, before it returns.
            let turn = turn_via(
                &pb,
                &s.id,
                "fix it",
                None,
                Some(std::time::Duration::from_secs(10)),
                |to, _| {
                    let mut log = crate::events::log::SessionLog::open(&pb, &to.id)?;
                    log.append(&[Event::session(
                        &to.id,
                        Payload::AttentionRequired(AttentionRequired {
                            reason: AttentionReason::NeedsInput,
                            message: String::new(),
                        }),
                    )])?;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(turn.record.status, Status::Completed);
            assert_eq!(turn.record.detail["reason"], "awaiting_input");
        });
    }

    #[test]
    fn a_turn_the_agent_stops_on_an_error_fails() {
        use crate::contract::Event;
        use crate::invocation::Status;
        crate::test_util::with_isolated_home("session-turn-stalled", || {
            let pb = crate::pillbox::global();
            let s = turn_fixture(&pb, "turnstall");
            // What OpenCode's mapper makes of a failed execution ends the turn.
            let stalled = crate::events::opencode::EventMapper::new().on_event(&serde_json::json!({
                "id": "evt_x", "created": 1, "type": "session.execution.failed",
                "data": {"sessionID": "s", "error": {"type": "provider.error", "message": "Model unavailable"}},
            }));
            assert!(!stalled.is_empty());
            let turn = turn_via(
                &pb,
                &s.id,
                "fix it",
                None,
                Some(std::time::Duration::from_secs(10)),
                |to, _| {
                    let mut log = crate::events::log::SessionLog::open(&pb, &to.id)?;
                    let events: Vec<_> = stalled
                        .iter()
                        .cloned()
                        .map(|p| Event::session(&to.id, p))
                        .collect();
                    log.append(&events)?;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(turn.record.status, Status::Failed);
            assert_eq!(turn.record.detail["reason"], "agent_error");
        });
    }

    #[test]
    fn a_turn_not_delivered_fails_and_one_never_seen_to_end_is_interrupted() {
        use crate::invocation::Status;
        crate::test_util::with_isolated_home("session-turn-unfinished", || {
            let pb = crate::pillbox::global();
            let s = turn_fixture(&pb, "turnends");
            let failed =
                turn_via(&pb, &s.id, "x", None, None, |_, _| anyhow::bail!("no VM")).unwrap();
            assert_eq!(failed.record.status, Status::Failed);
            assert_eq!(failed.record.detail["reason"], "not_delivered");

            let waited = turn_via(
                &pb,
                &s.id,
                "y",
                None,
                Some(std::time::Duration::from_millis(200)),
                |_, _| Ok(()),
            )
            .unwrap();
            assert_eq!(waited.record.status, Status::Interrupted);
            assert_eq!(waited.record.detail["reason"], "end_not_observed");
        });
    }

    #[test]
    fn send_that_fails_to_deliver_records_nothing() {
        crate::test_util::with_isolated_home("session-send-undelivered", || {
            let pb = crate::pillbox::global();
            let s = session::Session::test_fixture();
            session::write(&pb, &s).unwrap();
            assert!(send_via(&pb, &s.id, "x", |_, _| anyhow::bail!("no VM")).is_err());
            let events = crate::events::log::SessionLog::open(&pb, &s.id)
                .unwrap()
                .read_from(0)
                .unwrap();
            assert!(events.is_empty());
        });
    }

    #[test]
    fn record_input_writes_an_attributed_input_event() {
        crate::test_util::with_isolated_home("session-record-input", || {
            let pb = crate::pillbox::global();
            record_input(
                &pb,
                "sess-drive",
                "fix it",
                crate::contract::InputTarget::Agent,
            );
            let events = crate::events::log::SessionLog::open(&pb, "sess-drive")
                .unwrap()
                .read_from(0)
                .unwrap();
            assert_eq!(events.len(), 1);
            let ev = &events[0];
            assert!(matches!(&ev.payload, crate::contract::Payload::Input(i)
                if i.text == "fix it" && i.target == crate::contract::InputTarget::Agent));
            let actor = ev.actor.as_ref().expect("input is actor-stamped");
            assert_eq!(actor.kind, crate::contract::ActorKind::Human);
            assert!(
                actor.id.starts_with("u:"),
                "human id is kind-prefixed: {}",
                actor.id
            );
        });
    }

    #[test]
    fn artifact_put_get_round_trips_through_a_session() {
        crate::test_util::with_isolated_home("session-artifact-roundtrip", || {
            use crate::contract::{ActorKind, ArtifactClass, Payload};
            let pb = crate::pillbox::global();
            // A resolvable session record — the put/get handlers call `session::resolve`.
            let s = session::Session::test_fixture();
            session::write(&pb, &s).unwrap();

            // Producer: write an artifact body from a file.
            let tmp = tempfile::tempdir().unwrap();
            let body = br#"{"citations":[{"file":"src/auth.rs","line":42}]}"#;
            let f = tmp.path().join("cite.json");
            std::fs::write(&f, body).unwrap();
            session_artifact_put(
                &pb,
                &s.id,
                "code_explore.citations",
                Some("2 hits"),
                Some("application/json"),
                crate::cli::ArtifactClassArg::Signal,
                Some("w1"),
                Some(f.as_path()),
                false,
            )
            .unwrap();

            // The log now carries one `artifact` event with the typed ref...
            let events = crate::events::log::SessionLog::open(&pb, &s.id)
                .unwrap()
                .read_from(0)
                .unwrap();
            let ev = events
                .iter()
                .find(|e| matches!(e.payload, Payload::Artifact(_)))
                .expect("artifact event on the log");
            let Payload::Artifact(art) = &ev.payload else {
                unreachable!()
            };
            assert_eq!(art.kind, "code_explore.citations");
            assert_eq!(art.summary, "2 hits");
            assert_eq!(art.class, ArtifactClass::Signal);
            assert_eq!(art.worker_id, "w1");
            assert_eq!(art.bytes, body.len() as u64);
            assert!(!art.blob_ref.is_empty());
            // ...stamped as the generic CLI producer (service), not the agent.
            assert_eq!(ev.actor.as_ref().unwrap().kind, ActorKind::Service);

            // Reader: the blob dereferences back to the exact bytes.
            let store = crate::events::blob::BlobStore::open(&pb, &s.id).unwrap();
            assert_eq!(store.get(&art.blob_ref).unwrap(), body);
        });
    }

    #[test]
    fn artifact_ref_json_is_the_documented_shape() {
        let art = crate::contract::Artifact {
            kind: "judge.report".into(),
            summary: "consensus: ship".into(),
            content_type: "text/plain".into(),
            class: crate::contract::ArtifactClass::Content,
            blob_ref: "deadbeef".into(),
            bytes: 128,
            worker_id: String::new(),
        };
        let v = artifact_ref_json("abc123", &art, 9);
        assert_eq!(v["version"], 1);
        assert_eq!(v["session"], "abc123");
        assert_eq!(v["seq"], 9);
        assert_eq!(v["kind"], "judge.report");
        assert_eq!(v["blobRef"], "deadbeef");
        assert_eq!(v["bytes"], 128);
        assert_eq!(v["class"], "content");
        // Empty worker_id is omitted (skip_serializing_if carries through).
        assert!(v.get("workerId").is_none());
    }

    fn scored(grader: &str, passed: bool, score: f64, feedback: &str) -> crate::contract::Scored {
        crate::contract::Scored {
            grader: grader.into(),
            passed,
            score,
            feedback: feedback.into(),
            criteria: Vec::new(),
        }
    }

    #[test]
    fn score_verdict_json_is_the_documented_shape() {
        let v = score_verdict_json("abc123", &scored("pytest -q", true, 1.0, "5 passed"), 7);
        assert_eq!(v["version"], 1);
        assert_eq!(v["session"], "abc123");
        assert_eq!(v["grader"], "pytest -q");
        assert_eq!(v["passed"], true);
        assert_eq!(v["score"], 1.0);
        assert_eq!(v["feedback"], "5 passed");
        assert_eq!(v["seq"], 7);
        // No criteria for a plain --cmd grade — keep the legacy shape stable.
        assert!(v.get("criteria").is_none());
    }

    #[test]
    fn score_verdict_json_bytes_are_unchanged() {
        let v = score_verdict_json("abc123", &scored("pytest -q", true, 1.0, "5 passed"), 7);
        assert_eq!(
            v.to_string(),
            r#"{"feedback":"5 passed","grader":"pytest -q","passed":true,"score":1.0,"seq":7,"session":"abc123","version":1}"#
        );
    }

    #[test]
    fn score_rejects_sandbox_only_flags_before_touching_the_session() {
        crate::test_util::with_isolated_home("session-score-validation", || {
            let pb = crate::pillbox::global();
            let egress = vec!["pypi.org".to_string()];
            for (request, flag) in [
                (
                    ScoreRequest {
                        cmd: Some("true"),
                        rubric: None,
                        snapshot: None,
                        workspace: None,
                        in_sandbox: false,
                        grader_egress: &egress,
                        drop_privileges: false,
                    },
                    "--grader-egress only applies to --in-sandbox",
                ),
                (
                    ScoreRequest {
                        cmd: Some("true"),
                        rubric: None,
                        snapshot: None,
                        workspace: None,
                        in_sandbox: false,
                        grader_egress: &[],
                        drop_privileges: true,
                    },
                    "--drop-privileges only applies to --in-sandbox",
                ),
            ] {
                let error = score(&pb, "no-such-session", &request).unwrap_err();
                assert!(error.to_string().contains(flag), "{error}");
            }
        });
    }

    #[test]
    fn score_grades_a_workspace_and_records_the_verdict() {
        crate::test_util::with_isolated_home("session-score-core", || {
            let pb = crate::pillbox::global();
            let s = session::Session::test_fixture();
            session::write(&pb, &s).unwrap();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("ok"), "").unwrap();
            let outcome = score(
                &pb,
                &s.id[..6],
                &ScoreRequest {
                    cmd: Some("test -f ok"),
                    rubric: None,
                    snapshot: None,
                    workspace: Some(dir.path()),
                    // A test-owned tree: host grading is the point here.
                    in_sandbox: false,
                    grader_egress: &[],
                    drop_privileges: false,
                },
            )
            .unwrap();
            assert_eq!(outcome.session_id, s.id);
            assert!(outcome.scored.passed);
            let recorded = log_events(&pb, &s.id, &["scored".to_string()], 0).unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].seq, outcome.seq);
            assert_eq!(
                recorded[0].payload,
                crate::contract::Payload::Scored(outcome.scored)
            );
        });
    }

    #[test]
    fn score_verdict_json_escapes_arbitrary_feedback() {
        // Grader output with quotes/newlines must round-trip as one JSON value —
        // the whole reason for serde over a format string.
        let nasty = "line1\n\"quoted\"\ttab \\ backslash";
        let v = score_verdict_json("s", &scored("g", false, 0.0, nasty), 1);
        let s = v.to_string();
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed["feedback"], nasty);
        assert_eq!(parsed["passed"], false);
    }

    #[test]
    fn score_verdict_json_includes_criteria_for_a_rubric() {
        let mut s = scored("rubric:r.txt", false, 0.5, "✗ tests pass");
        s.criteria = vec![crate::contract::Criterion {
            name: "tests pass".into(),
            passed: false,
            feedback: "1 failed".into(),
        }];
        let v = score_verdict_json("s", &s, 3);
        assert_eq!(v["criteria"][0]["name"], "tests pass");
        assert_eq!(v["criteria"][0]["passed"], false);
        assert_eq!(v["score"], 0.5);
    }

    #[test]
    fn log_events_filter_by_type_and_render_last() {
        use crate::contract::{Event, Payload, Scored, ToolCall, ToolStatus};
        let ev = |p: Payload| Event::session("s", p);
        let tool = |name: &str| {
            ev(Payload::ToolCall(ToolCall {
                tool_call_id: name.into(),
                name: name.into(),
                status: ToolStatus::Completed,
                input: None,
                output: String::new(),
                title: String::new(),
            }))
        };
        let scored = |s: f64| {
            ev(Payload::Scored(Scored {
                grader: "g".into(),
                passed: s >= 1.0,
                score: s,
                feedback: String::new(),
                criteria: Vec::new(),
            }))
        };
        let events = vec![tool("read"), scored(0.0), tool("edit"), scored(1.0)];
        // `session log` = the typed core's filter, then the CLI's rendering.
        let select_log_events = |events: Vec<Event>, types: &[String], last: bool| {
            select_log_events(filter_events_by_type(events, types)?, last)
        };

        // No filter → all four, in order.
        let all = select_log_events(events.clone(), &[], false).unwrap();
        assert_eq!(all.len(), 4);

        // --type tool_call → just the two tool calls.
        let tools = select_log_events(events.clone(), &["tool_call".into()], false).unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["payload"]["name"], "read");

        // --type scored --last → only the final scored event.
        let last = select_log_events(events.clone(), &["scored".into()], true).unwrap();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0]["payload"]["score"], 1.0);

        // Unknown tag matches nothing (typo → empty, not error).
        assert!(select_log_events(events, &["nope".into()], false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn validate_session_id_rejects_empty_and_too_long() {
        assert!(validate_session_id("").is_err());
        let too_long = "a".repeat(65);
        assert!(validate_session_id(&too_long).is_err());
    }

    #[test]
    fn validate_session_id_rejects_shell_metacharacters() {
        // The id flows into the sandbox-side shell wrapper line. Any
        // of these would be a problem (or at minimum, weird) — reject
        // at the host CLI rather than relying on shellEscape alone.
        for bad in [
            "abc def",
            "abc;rm -rf /",
            "abc$IFS",
            "abc'foo",
            "abc`whoami`",
            "../../../../etc/passwd",
            "abc\n",
        ] {
            assert!(validate_session_id(bad).is_err(), "should reject `{bad}`");
        }
    }
}
