//! The live-read / streaming surface of `session` — resolving a session for
//! streaming (spawning the transcript/event drain), serving it over WebSocket
//! (`subscribe`), rendering it to the terminal (`watch`), and blocking until a
//! turn goes idle (`wait-idle`). Split out of `mod.rs` to keep the lifecycle
//! commands separate from the read plane. The live source + its tailer come from
//! the [`LiveSession`](crate::sandbox::LiveSession) plane, so this file does not
//! branch on the backend.

use anyhow::Result;

use crate::errors::PillboxError;
use crate::pillbox::Pillbox;
use crate::{events, sandbox, session};

/// Resolve a session id/prefix for streaming and ensure its log is being
/// filled. A live record → open the backend's §0 source + the tailer that fills
/// it (the tailer is returned as a guard the caller holds for the stream's
/// lifetime, so a `session send`-driven session is readable as it runs); a
/// backend that can't host-tail (or whose source open fails) → note it and read
/// the existing log; a foreground/historical run → resolve the log dir. Shared
/// by `session subscribe` (serves WS) and `session watch` (renders to terminal).
fn resolve_streaming_session(
    resolved: &Pillbox,
    id: &str,
) -> Result<(String, Option<events::transcripts::TailerHandle>)> {
    if let Ok(s) = session::resolve(resolved, id) {
        // Gate on the *capability*, not on catching every error: a backend that
        // can host-tail this session (libkrun) spawns the tailer and lets a
        // genuine failure (registry miss, IO) propagate loud; one that can't (a
        // retired record) degrades to reading the existing log. Catching
        // every `event_source` error instead would silently swallow a real failure
        // as "no live tail" — and break `wait-idle`. The source is reopened
        // per-caller below, so only the tailer guard is kept here.
        let tailer = match sandbox::live_session(&s) {
            Ok(live) => {
                let can_tail = if s.integration() == crate::agents::Integration::Server {
                    live.caps().server_mode
                } else {
                    live.caps().live_pty_tail
                };
                if can_tail {
                    live.spawn_log_tailer(resolved)?
                } else {
                    eprintln!(
                        "pillbox: note: live event tailing isn't available for this `{}` \
                         session; reading the existing log",
                        s.substrate.label()
                    );
                    None
                }
            }
            Err(_) => {
                eprintln!(
                    "pillbox: note: this binary can't reach the `{}` backend; \
                     reading the existing log",
                    s.substrate.label()
                );
                None
            }
        };
        return Ok((s.id, tailer));
    }
    // Foreground/historical run: a durable LOG but no `.toml` record.
    Ok((session::resolve_logged(resolved, id)?, None))
}

pub(super) fn session_subscribe(
    resolved: &Pillbox,
    id: &str,
    from: u64,
    bind: Option<&str>,
) -> Result<()> {
    let (sid, _tailer) = resolve_streaming_session(resolved, id)?;
    // Read-side fan-out: while the log is being filled (live session), if a
    // notification webhook is configured, tail the log and POST attention
    // signals to it — a consumer of the log (its own read view), off the
    // tailer's producer path.
    if _tailer.is_some() {
        if let Some(url) = std::env::var("PILLBOX_EVENTS_WEBHOOK")
            .ok()
            .filter(|u| !u.is_empty())
        {
            // The webhook exporter tails the local file log. Managed execution
            // copies its bounded evidence into that same log before returning.
            if let Ok(elog) = crate::events::log::SessionLog::open(resolved, &sid) {
                crate::events::spawn_webhook_log_exporter(elog, url);
            }
        }
    }
    // `_tailer` lives for the gateway's lifetime (serve_session_ws blocks).
    crate::gateway::serve_session_ws(resolved, &sid, from, bind)
}

pub(super) fn session_watch(resolved: &Pillbox, id: &str, from: u64) -> Result<()> {
    use std::sync::atomic::AtomicBool;
    let (sid, _tailer) = resolve_streaming_session(resolved, id)?;
    eprintln!("pillbox: watching session {sid} (Ctrl-C to stop)");
    // All placements expose their evidence through the local session log.
    let source = crate::events::log::SessionLog::open(resolved, &sid)?;
    // Never set: Ctrl-C ends the process; `_tailer` lives until then.
    let stop = AtomicBool::new(false);
    let mut role = crate::contract::Role::Unspecified;
    source.subscribe(from, &stop, |ev| {
        render_watch_event(ev, &mut role);
        true
    })
}

/// Render one event to the terminal for `session watch`. Pure formatting lives
/// in [`format_watch_event`] (testable); this just tracks role and prints.
fn render_watch_event(ev: &crate::contract::Event, role: &mut crate::contract::Role) {
    if let crate::contract::Payload::MessageStart(m) = &ev.payload {
        *role = m.role;
    }
    if let Some(line) = format_watch_event(ev, *role) {
        println!("{line}");
    }
}

/// Format one event into a readable line for `session watch` — a human view of
/// the agent's stream (messages by role, tools, thinking, the attention signal,
/// the multiplayer steer/chime-in), not raw JSON. Returns `None` for ephemeral
/// telemetry (usage, lifecycle) that the watcher skips. `role` is the running
/// message role from the latest `MessageStart`.
fn format_watch_event(ev: &crate::contract::Event, role: crate::contract::Role) -> Option<String> {
    use crate::contract::{Payload, Role, ToolStatus};
    // Attribution tag: who produced this event. `[u:alice]`-style (the id is
    // already kind-prefixed); empty for legacy/unattributed events.
    let tag = ev
        .actor
        .as_ref()
        .map(|a| format!("[{}] ", a.id))
        .unwrap_or_default();
    Some(match &ev.payload {
        Payload::MessageStart(_) => return None,
        Payload::MessageDelta(d) => {
            let who = match role {
                Role::User => "you",
                Role::Assistant => "assistant",
                Role::System => "system",
                Role::Unspecified => "agent",
            };
            format!("{tag}{who}: {}", d.text.trim_end())
        }
        Payload::ToolCall(t) if t.status == ToolStatus::Running => {
            let arg = t.input.as_ref().map(summarize_one_line).unwrap_or_default();
            format!("  ⚙ {tag}{} {arg}", t.name)
        }
        Payload::ToolCall(t) => {
            let mark = if t.status == ToolStatus::Error {
                "✗"
            } else {
                "✓"
            };
            let out = first_line(&t.output);
            format!(
                "  {mark} {tag}{}",
                if out.is_empty() { "(done)".into() } else { out }
            )
        }
        Payload::Thinking(th) => format!("  · {tag}{}", first_line(&th.text)),
        Payload::AttentionRequired(a) => format!("⏳ {tag}needs attention ({:?})", a.reason),
        // The durable steer (who drove the agent, with what).
        Payload::Input(i) => format!("▶ {tag}drove: {}", first_line(&i.text)),
        // The non-driving chime-in; show its anchor when it references something.
        Payload::Annotation(an) => {
            let anchor = if an.anchor.is_empty() {
                String::new()
            } else {
                format!(" @{}", an.anchor)
            };
            format!("✎ {tag}noted{anchor}: {}", first_line(&an.text))
        }
        _ => return None, // usage / lifecycle / unknown — not rendered
    })
}

/// First non-empty line of `s`, char-safely capped for a terminal line.
fn first_line(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let capped: String = line.chars().take(100).collect();
    if line.chars().count() > 100 {
        format!("{capped}…")
    } else {
        capped
    }
}

/// A compact one-line view of a tool's JSON input.
fn summarize_one_line(v: &serde_json::Value) -> String {
    first_line(&v.to_string())
}

/// Block until the session's current turn goes idle — the drive-surface "turn
/// done" primitive (an orchestrator `send`s a prompt, then `wait-idle` instead of
/// polling). Spawns the same live drain `watch`/`subscribe` use, so the turn's
/// events — including the idle signal — land in the durable log as the agent
/// works (the trajectory is then already persisted; a later `session ingest` is
/// redundant). "Idle" = the §0 `AttentionRequired` signal (the agent yielded for
/// input) or a terminal `RunFinished`/`RunFailed`. Returns Err (exit 1) on timeout.
pub(super) fn session_wait_idle(
    resolved: &Pillbox,
    id: &str,
    timeout: Option<u64>,
    from: Option<u64>,
) -> Result<()> {
    let s = session::resolve(resolved, id)?;
    wait_idle(
        resolved,
        &s.id,
        timeout.map(std::time::Duration::from_secs),
        from,
    )?;
    println!("pillbox: session `{}` idle", s.id);
    Ok(())
}

/// Block until the session's current turn goes idle, or `timeout` passes —
/// `session wait-idle` without its banner. A timeout returns the error the CLI
/// prints ("session `<id>` did not go idle within the timeout"). With `from` =
/// `None` it waits for the next idle after the current log tail, and an
/// already-finished current turn counts as idle; `Some(seq)` replays exactly
/// from that seq.
pub(crate) fn wait_idle(
    resolved: &Pillbox,
    id: &str,
    timeout: Option<std::time::Duration>,
    from: Option<u64>,
) -> Result<TurnEnd> {
    use crate::contract::Payload;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    // Capture the log tail BEFORE the drain spawns, so the default "wait for the
    // next idle" can't race the tailer: events it appends get seq > baseline, and
    // subscribing from baseline+1 catches them (computing last_seq after spawn
    // could skip an already-drained idle). Default = next idle, not a stale one.
    let s = session::resolve(resolved, id)?;
    let existing_log = crate::events::log::SessionLog::open(resolved, &s.id)?;
    let baseline = existing_log.last_seq();
    let default_from = from.is_none();
    let from = from.unwrap_or(baseline + 1);

    // A detached producer can append the completion between `session send`
    // returning and this separate command starting. In default mode, recognize
    // an already-complete current turn instead of waiting for a future one. The
    // most recent durable Input is the driver's boundary; the transcript's user
    // MessageStart covers the seeded argv turn, which has no separate Input.
    // An older idle before either boundary is stale and must not satisfy this
    // wait. Explicit `--from` retains exact replay semantics and skips this
    // convenience check.
    if default_from {
        let existing = existing_log.read_from(0)?;
        let last_turn = existing
            .iter()
            .filter(|ev| {
                matches!(&ev.payload, Payload::Input(_))
                    || matches!(
                        &ev.payload,
                        Payload::MessageStart(message)
                            if message.role == crate::contract::Role::User
                    )
            })
            .map(|ev| ev.seq)
            .max()
            .unwrap_or(0);
        let last_end = existing
            .iter()
            .filter_map(|ev| TurnEnd::of(&ev.payload, ev.seq))
            .max_by_key(|end| end.seq);
        if let Some(end) = last_end.filter(|end| end.seq > last_turn) {
            return Ok(end);
        }
    }

    // The tailer drains the §0 capture into the log while we wait; it stops when
    // `_tailer` drops at fn return (TailerHandle's Drop joins it).
    let (sid, _tailer) = resolve_streaming_session(resolved, id)?;
    let log = crate::events::log::SessionLog::open(resolved, &sid)?;

    let stop = Arc::new(AtomicBool::new(false));
    // Flips `stop` at the deadline, which ends `subscribe`'s wait; dropped (and
    // joined) when this call returns, so no deadline outlives the wait.
    let _deadline = timeout.map(|timeout| Watchdog::arm(timeout, Arc::clone(&stop)));

    let mut end = None;
    log.subscribe(from, &stop, |ev| {
        end = TurnEnd::of(&ev.payload, ev.seq);
        end.is_none() // keep subscribing until a turn-done event (or `stop`/timeout)
    })?;

    end.ok_or_else(|| {
        PillboxError::runtime(
            "session wait-idle",
            format!("session `{}` did not go idle within the timeout", s.id),
        )
        .into()
    })
}

/// How a session's turn ended, from the §0 event that ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnEnd {
    pub(crate) kind: TurnEndKind,
    /// The ending event's log seq.
    pub(crate) seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnEndKind {
    /// The agent ended its turn and awaits input.
    Idle,
    /// The agent stopped its turn on an error (model unavailable, interrupted)
    /// and awaits input; its run goes on.
    Stalled,
    /// The agent's run finished.
    Finished,
    /// The agent's run failed.
    Failed,
}

impl TurnEnd {
    // A turn ends on exactly these events: attention (awaiting input, or stalled on an
    // error), run finished, run failed.
    fn of(payload: &crate::contract::Payload, seq: u64) -> Option<Self> {
        use crate::contract::{AttentionReason, Payload};
        let kind = match payload {
            Payload::AttentionRequired(a) if a.reason == AttentionReason::ErrorStalled => {
                TurnEndKind::Stalled
            }
            Payload::AttentionRequired(_) => TurnEndKind::Idle,
            Payload::RunFinished(_) => TurnEndKind::Finished,
            Payload::RunFailed(_) => TurnEndKind::Failed,
            _ => return None,
        };
        Some(Self { kind, seq })
    }
}

/// A deadline for [`wait_idle`]: its thread sets `stop` once `timeout` passes.
// The deadline ends with its wait: dropping a Watchdog cancels and joins its thread.
struct Watchdog {
    cancel: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn arm(
        timeout: std::time::Duration,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            // Only a real timeout trips `stop`; a cancel (sender dropped) just ends the thread.
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = cancelled.recv_timeout(timeout)
            {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
        Self {
            cancel: Some(cancel),
            thread: Some(thread),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.cancel.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A §0 circuit-breaker: subscribe to a session's LIVE event stream, run a pure
/// pathology detector over each event, and on a trip either kill the session
/// (`kill`) or just log it (the default dry-run). Modeled on the
/// [`spawn_webhook_log_exporter`](crate::events::spawn_webhook_log_exporter)
/// precedent — an external consumer that live-tails §0 and acts — but the action
/// is "kill" (or log) instead of "POST", and it runs in the foreground (the sink
/// returns `false` once tripped, ending the subscribe loop).
///
/// A standalone monitor: it does NOT touch `dispatch`'s synchronous
/// send→wait-idle loop (wiring it in is a deliberate follow-up). The kill reuses
/// `session rm`'s exact path (`live_session(&s).kill`) — orphan-safe (reap-by-
/// unique-spec), so no host-wide `~/.pillbox/krun` sweep. A resolve-miss (the
/// session was already removed) is tolerated: log + exit 0.
pub(super) fn session_guard(
    resolved: &Pillbox,
    id: &str,
    max_repeats: u32,
    max_tokens: u64,
    kill: bool,
) -> Result<()> {
    // Capture the head before starting the producer so startup failures and
    // initial usage cannot fall into the gap before subscription.
    let sid = session::resolve(resolved, id)
        .map(|s| s.id)
        .or_else(|_| session::resolve_logged(resolved, id))?;
    let source = crate::events::log::SessionLog::open(resolved, &sid)?;
    let from = source.last_seq().saturating_add(1);
    let mut producer = resolve_streaming_session(resolved, &sid);
    eprintln!(
        "pillbox: guarding session {sid} (max-repeats={max_repeats}, max-tokens={max_tokens}, \
         {}); Ctrl-C to stop",
        if kill { "armed: --kill" } else { "dry-run" }
    );
    let reason = match producer.as_mut() {
        Ok((_, tailer)) => {
            let session_dir = session::session_dir_path(resolved, &sid);
            let producer_pid = super::tailer_pid(&session_dir);
            guard_trip_reason(&source, from, max_repeats, max_tokens, || {
                if let Some(tailer) = tailer.as_mut() {
                    return tailer.check_running();
                }
                check_detached_producer(&session_dir, producer_pid)
            })
        }
        Err(error) => format!("event producer unavailable: {error:#}"),
    };
    eprintln!("pillbox: ⚠ guard tripped on session `{sid}`: {reason}");
    if !kill {
        println!("pillbox: would kill session `{sid}` ({reason}) — re-run with --kill to arm");
        return Ok(());
    }
    // Arm the teardown: reuse `session rm`'s orphan-safe kill exactly. Resolve
    // first (the breaker held only the streaming sid); a resolve-miss means the
    // session is already gone — log + exit 0 rather than erroring.
    let Ok(s) = session::resolve(resolved, &sid) else {
        eprintln!("pillbox: session `{sid}` already removed; nothing to kill");
        return Ok(());
    };
    sandbox::live_session(&s)?.kill(resolved)?;
    super::print_removed(&s);
    println!("pillbox: ✓ guard killed session `{sid}` ({reason})");
    Ok(())
}

fn check_detached_producer(session_dir: &std::path::Path, expected_pid: Option<i32>) -> Result<()> {
    let pid = expected_pid.ok_or_else(|| anyhow::anyhow!("no live event producer"))?;
    anyhow::ensure!(
        super::tailer_pid(session_dir) == Some(pid) && unsafe { libc::kill(pid, 0) } == 0,
        "detached event producer {pid} stopped or changed"
    );
    super::DetachedProducerLock::check_held(session_dir)
}

fn guard_trip_reason(
    source: &events::log::SessionLog,
    from: u64,
    max_repeats: u32,
    max_tokens: u64,
    check_health: impl FnMut() -> Result<()>,
) -> String {
    let mut detector = PathologyDetector::new(max_repeats, max_tokens);
    let mut tripped = None;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let result = source.subscribe_checked(from, &stop, check_health, |ev| {
        tripped = detector.observe(ev);
        tripped.is_none()
    });
    match result {
        Err(error) => format!("event monitoring failed: {error:#}"),
        Ok(()) => tripped.unwrap_or_else(|| "event monitoring ended unexpectedly".into()),
    }
}

/// A PURE pathology detector over a session's §0 event stream — no I/O, so it's
/// unit-tested over a `&[Event]` (the `select_winner`/`distill_feedback` pure-
/// policy pattern). `observe` folds one event into the running state and returns
/// `Some(reason)` the first time a signal trips. Three signals:
///   1. **Repeated identical tool call** — consecutive `ToolStatus::Running`
///      with the same (name, input) key, `>= max_repeats` times (when > 0).
///   2. **Error spiral** — `>= max_repeats` consecutive `ToolStatus::Error`
///      (same threshold), and any `RunFailed` is an immediate trip.
///   3. **Token blowout** — cumulative `Usage` input+output tokens past
///      `max_tokens` (when > 0).
///
/// With both thresholds 0, only `RunFailed` or accounting overflow trips.
struct PathologyDetector {
    /// Consecutive-identical-ToolCall threshold AND consecutive-error threshold;
    /// 0 disables both (RunFailed still trips).
    max_repeats: u32,
    /// Cumulative input+output token budget; 0 disables the blowout detector.
    max_tokens: u64,
    /// The (name, input) key of the last `Running` tool call + its run length.
    last_call: Option<(String, String)>,
    repeat_run: u32,
    /// Consecutive `ToolStatus::Error` count.
    error_run: u32,
    /// Running sum of `Usage` input+output tokens.
    tokens: u64,
}

impl PathologyDetector {
    fn new(max_repeats: u32, max_tokens: u64) -> Self {
        Self {
            max_repeats,
            max_tokens,
            last_call: None,
            repeat_run: 0,
            error_run: 0,
            tokens: 0,
        }
    }

    /// Fold one event into the detector; `Some(reason)` on the first trip.
    fn observe(&mut self, ev: &crate::contract::Event) -> Option<String> {
        use crate::contract::{Payload, ToolStatus};
        match &ev.payload {
            // A run-level failure is always an immediate trip.
            Payload::RunFailed(f) => {
                return Some(format!("run failed: {}", f.reason));
            }
            Payload::ToolCall(t) => match t.status {
                ToolStatus::Running => {
                    // A non-error step breaks an error spiral.
                    self.error_run = 0;
                    // Key on (name, input): the same call with the same args,
                    // back to back, is the spin. `input` is canonicalized to a
                    // string so equality is structural, not pointer.
                    let key = (
                        t.name.clone(),
                        t.input
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                    );
                    if self.last_call.as_ref() == Some(&key) {
                        self.repeat_run += 1;
                    } else {
                        self.last_call = Some(key);
                        self.repeat_run = 1;
                    }
                    if self.max_repeats > 0 && self.repeat_run >= self.max_repeats {
                        let (name, _) = self.last_call.as_ref().expect("set above");
                        return Some(format!(
                            "repeated tool call `{name}` {}× in a row",
                            self.repeat_run
                        ));
                    }
                }
                ToolStatus::Error => {
                    self.error_run += 1;
                    if self.max_repeats > 0 && self.error_run >= self.max_repeats {
                        return Some(format!(
                            "{}× consecutive tool errors (error spiral)",
                            self.error_run
                        ));
                    }
                }
                // A completed/other tool status breaks the error spiral; it
                // isn't a `Running` start, so the repeat run is untouched.
                ToolStatus::Completed | ToolStatus::Unspecified => {
                    self.error_run = 0;
                }
            },
            Payload::Usage(u) => {
                let Some(tokens) = u
                    .input_tokens
                    .unwrap_or(0)
                    .checked_add(u.output_tokens.unwrap_or(0))
                    .and_then(|delta| self.tokens.checked_add(delta))
                else {
                    return Some("token accounting overflow".into());
                };
                self.tokens = tokens;
                if self.max_tokens > 0 && self.tokens > self.max_tokens {
                    return Some(format!(
                        "token blowout: {} tokens > budget {}",
                        self.tokens, self.max_tokens
                    ));
                }
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{format_watch_event, PathologyDetector};

    #[test]
    fn wait_idle_that_goes_idle_early_leaves_no_deadline_thread() {
        use crate::contract::{Event, Input, InputTarget, Payload};
        crate::test_util::with_isolated_home("wait-idle-deadline", || {
            let pb = crate::pillbox::global();
            // An unreachable backend reads the existing log (no tailer), so the
            // wait runs through `subscribe` without a VM.
            let mut s = crate::session::Session::test_fixture();
            s.substrate = crate::sandbox::Substrate::from_legacy("e2b", "sb-1");
            crate::session::write(&pb, &s).unwrap();
            let mut log = crate::events::log::SessionLog::open(&pb, &s.id).unwrap();
            log.append(&[
                Event::session(
                    &s.id,
                    Payload::Input(Input {
                        text: "go".into(),
                        target: InputTarget::Pty,
                    }),
                ),
                Event::session(
                    &s.id,
                    Payload::RunFinished(crate::contract::RunFinished {
                        result_snapshot: String::new(),
                        exit_code: 0,
                        served_model: None,
                        effective_limits: None,
                    }),
                ),
            ])
            .unwrap();

            let began = std::time::Instant::now();
            // `from` set: skip the already-idle fast path and take the subscribe path.
            super::wait_idle(
                &pb,
                &s.id,
                Some(std::time::Duration::from_secs(3600)),
                Some(1),
            )
            .unwrap();
            // Returning at all means the 1-hour deadline thread was cancelled and joined.
            assert!(began.elapsed() < std::time::Duration::from_secs(30));
        });
    }

    #[test]
    fn dropping_a_watchdog_ends_its_thread_without_tripping_stop() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = super::Watchdog::arm(
            std::time::Duration::from_secs(3600),
            std::sync::Arc::clone(&stop),
        );
        let began = std::time::Instant::now();
        // Drop joins the thread, so it returning promptly means the thread ended.
        drop(watchdog);
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        // The thread's clone of `stop` is gone the moment drop returns: Drop both
        // cancelled the thread and joined it (a detached thread would still hold it).
        assert_eq!(std::sync::Arc::strong_count(&stop), 1);
        assert!(!stop.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn wait_idle_that_never_goes_idle_reports_the_timeout() {
        use crate::contract::{Event, Input, InputTarget, Payload};
        crate::test_util::with_isolated_home("wait-idle-timeout", || {
            let pb = crate::pillbox::global();
            // Unreachable backend: no tailer, so the log stays exactly as written.
            let mut s = crate::session::Session::test_fixture();
            s.substrate = crate::sandbox::Substrate::from_legacy("e2b", "sb-1");
            crate::session::write(&pb, &s).unwrap();
            let mut log = crate::events::log::SessionLog::open(&pb, &s.id).unwrap();
            log.append(&[Event::session(
                &s.id,
                Payload::Input(Input {
                    text: "go".into(),
                    target: InputTarget::Pty,
                }),
            )])
            .unwrap();

            let err = super::wait_idle(
                &pb,
                &s.id,
                Some(std::time::Duration::from_millis(100)),
                None,
            )
            .unwrap_err();
            assert_eq!(
                err.downcast::<crate::errors::PillboxError>()
                    .unwrap()
                    .to_string(),
                "session wait-idle failed. session `abc123def456` did not go idle within the timeout"
            );
        });
    }

    #[test]
    fn watchdog_trips_stop_when_its_timeout_passes() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = super::Watchdog::arm(
            std::time::Duration::from_millis(10),
            std::sync::Arc::clone(&stop),
        );
        let began = std::time::Instant::now();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            assert!(began.elapsed() < std::time::Duration::from_secs(30));
            std::thread::yield_now();
        }
        drop(watchdog);
    }
    use crate::contract::{
        Actor, Annotation, Event, Input, InputTarget, MessageDelta, Payload, Role, RunFailed,
        ToolCall, ToolStatus, Usage, UsageSource,
    };

    fn msg(text: &str) -> Payload {
        Payload::MessageDelta(MessageDelta {
            message_id: "m".into(),
            text: text.into(),
        })
    }

    #[test]
    fn actor_renders_as_compact_tag() {
        let ev = Event::session("s", msg("hi")).with_actor(Actor::agent("claude"));
        let line = format_watch_event(&ev, Role::Assistant).unwrap();
        assert_eq!(line, "[a:claude] assistant: hi");
    }

    #[test]
    fn missing_actor_renders_no_tag() {
        let ev = Event::session("s", msg("hi"));
        let line = format_watch_event(&ev, Role::Assistant).unwrap();
        assert_eq!(line, "assistant: hi");
    }

    #[test]
    fn input_renders_driver_and_text() {
        let ev = Event::session(
            "s",
            Payload::Input(Input {
                text: "run the tests".into(),
                target: InputTarget::Agent,
            }),
        )
        .with_actor(Actor::human("alice"));
        let line = format_watch_event(&ev, Role::Unspecified).unwrap();
        assert_eq!(line, "▶ [u:alice] drove: run the tests");
    }

    #[test]
    fn annotation_renders_author_anchor_and_text() {
        let ev = Event::session(
            "s",
            Payload::Annotation(Annotation {
                text: "watch the retry path".into(),
                anchor: "src/net.rs".into(),
            }),
        )
        .with_actor(Actor::human("bob"));
        let line = format_watch_event(&ev, Role::Unspecified).unwrap();
        assert_eq!(line, "✎ [u:bob] noted @src/net.rs: watch the retry path");
    }

    // ── PathologyDetector (pure; no VM) ──────────────────────────────────────

    /// A `Running` tool call with `name` + JSON `input`.
    fn running(name: &str, input: serde_json::Value) -> Event {
        Event::session(
            "s",
            Payload::ToolCall(ToolCall {
                tool_call_id: format!("tc-{name}"),
                name: name.into(),
                status: ToolStatus::Running,
                input: Some(input),
                output: String::new(),
                title: String::new(),
            }),
        )
    }

    /// A tool call with an explicit status (for error-spiral / completed cases).
    fn tool_status(name: &str, status: ToolStatus) -> Event {
        Event::session(
            "s",
            Payload::ToolCall(ToolCall {
                tool_call_id: format!("tc-{name}"),
                name: name.into(),
                status,
                input: None,
                output: String::new(),
                title: String::new(),
            }),
        )
    }

    /// A `Usage` event carrying `input`/`output` token counts.
    fn usage(input: u64, output: u64) -> Event {
        Event::session(
            "s",
            Payload::Usage(Usage {
                message_id: "m".into(),
                input_tokens: Some(input),
                output_tokens: Some(output),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
                cost_usd: None,
                source: UsageSource::Wire,
            }),
        )
    }

    #[test]
    fn token_overflow_trips_within_and_across_records() {
        for max_tokens in [0, u64::MAX] {
            let mut detector = PathologyDetector::new(0, max_tokens);
            assert_eq!(
                detector.observe(&usage(u64::MAX, 1)).as_deref(),
                Some("token accounting overflow")
            );
            let mut detector = PathologyDetector::new(0, max_tokens);
            assert!(detector.observe(&usage(u64::MAX, 0)).is_none());
            assert_eq!(
                detector.observe(&usage(0, 1)).as_deref(),
                Some("token accounting overflow")
            );
        }
    }

    #[test]
    fn guard_trips_without_events_when_producer_health_fails() {
        let dir = tempfile::tempdir().unwrap();
        let log = crate::events::log::SessionLog::open_at(dir.path().to_path_buf()).unwrap();
        let mut checks = 0;
        let reason = super::guard_trip_reason(&log, 0, 3, 100, || {
            checks += 1;
            anyhow::ensure!(checks < 2, "producer stopped");
            Ok(())
        });
        assert!(reason.contains("producer stopped"), "{reason}");
        assert_eq!(checks, 2);
    }

    #[test]
    fn malformed_codex_record_trips_guard_without_advancing_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let transcripts = home.join(".codex/sessions");
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join("rollout.jsonl"), "not-json\n").unwrap();
        let log_dir = dir.path().join("session");
        std::fs::create_dir_all(&log_dir).unwrap();
        let log = crate::events::log::SessionLog::open_at(log_dir.clone()).unwrap();
        let cursor = log_dir.join("cursor.json");
        let mut tailer = crate::events::transcripts::TailerHandle::spawn_detached(
            log,
            &home,
            "codex",
            "",
            "session",
            cursor.clone(),
        )
        .unwrap();
        let source = crate::events::log::SessionLog::open_at(log_dir).unwrap();
        let started = std::time::Instant::now();
        let reason = super::guard_trip_reason(&source, 0, 3, 100, || {
            anyhow::ensure!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "test timed out"
            );
            tailer.check_running()
        });
        assert!(reason.contains("parse Codex"), "{reason}");
        assert!(source.read_from(0).unwrap().is_empty());
        let checkpoint: serde_json::Value =
            serde_json::from_slice(&std::fs::read(cursor).unwrap()).unwrap();
        assert_eq!(
            checkpoint["position"]["offset"], 0,
            "rejected first record cannot advance the cursor"
        );
    }

    #[test]
    fn guard_rejects_missing_or_changed_detached_producer() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::check_detached_producer(dir.path(), None).is_err());

        // The detached producer owns this flock in a separate process. Holding
        // it in the test harness makes the drop assertion timing-dependent:
        // a concurrent fork can inherit the harness's open descriptor and keep
        // the kernel lock alive past `drop` on macOS.
        const CHILD_ENV: &str = "PILLBOX_TEST_DETACHED_PRODUCER_LOCK_CHILD";
        const READY: &str = "__pillbox_detached_lock_ready__";
        const RELEASED: &str = "__pillbox_detached_lock_released__";
        let child_dir = std::env::var_os(CHILD_ENV);
        if let Some(child_dir) = child_dir {
            let held = crate::commands::session::DetachedProducerLock::try_acquire(
                std::path::Path::new(&child_dir),
            )
            .unwrap();
            println!("{READY}");
            let mut stdout = std::io::stdout();
            std::io::Write::flush(&mut stdout).unwrap();

            let mut command = String::new();
            std::io::stdin().read_line(&mut command).unwrap();
            assert_eq!(command.trim(), "release");
            drop(held);
            println!("{RELEASED}");
            std::io::Write::flush(&mut stdout).unwrap();

            command.clear();
            std::io::stdin().read_line(&mut command).unwrap();
            assert_eq!(command.trim(), "exit");
            return;
        }

        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::session::stream::tests::guard_rejects_missing_or_changed_detached_producer",
                "--nocapture",
            ])
            .env(CHILD_ENV, dir.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child_stdin = child.stdin.take().unwrap();
        let mut child_stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let mut ready = false;
        for _ in 0..16 {
            line.clear();
            if std::io::BufRead::read_line(&mut child_stdout, &mut line).unwrap() == 0 {
                break;
            }
            if line.contains(READY) {
                ready = true;
                break;
            }
        }
        assert!(ready, "detached producer child did not signal readiness");

        let pid = child.id() as i32;
        let pid_file = dir.path().join(crate::commands::session::TAILER_PID_FILE);
        std::fs::write(&pid_file, pid.to_string()).unwrap();
        super::check_detached_producer(dir.path(), Some(pid)).unwrap();

        std::io::Write::write_all(&mut child_stdin, b"release\n").unwrap();
        std::io::Write::flush(&mut child_stdin).unwrap();
        let mut released = false;
        for _ in 0..16 {
            line.clear();
            if std::io::BufRead::read_line(&mut child_stdout, &mut line).unwrap() == 0 {
                break;
            }
            if line.contains(RELEASED) {
                released = true;
                break;
            }
        }
        assert!(released, "detached producer child did not release its lock");
        assert!(super::check_detached_producer(dir.path(), Some(pid))
            .unwrap_err()
            .to_string()
            .contains("ownership lock"));

        std::io::Write::write_all(&mut child_stdin, b"exit\n").unwrap();
        drop(child_stdin);
        assert!(child.wait().unwrap().success());
        std::fs::remove_file(pid_file).unwrap();
        assert!(super::check_detached_producer(dir.path(), Some(pid)).is_err());
    }

    /// Fold a slice through the detector, returning the first trip reason (pure).
    fn first_trip(d: &mut PathologyDetector, events: &[Event]) -> Option<String> {
        events.iter().find_map(|ev| d.observe(ev))
    }

    #[test]
    fn trips_after_n_identical_running_tool_calls() {
        // The same (name, input) call three times in a row trips at max_repeats=3.
        let evs = [
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "ls"})),
        ];
        let mut d = PathologyDetector::new(3, 0);
        let trip = first_trip(&mut d, &evs).expect("3 identical calls must trip");
        assert!(trip.contains("repeated tool call"), "{trip}");
        assert!(trip.contains("Bash"), "{trip}");
    }

    #[test]
    fn does_not_trip_on_distinct_or_interleaved_calls() {
        // N distinct calls (different inputs) never reach a run of max_repeats.
        let distinct = [
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "pwd"})),
            running("Bash", serde_json::json!({"command": "cat x"})),
        ];
        let mut d = PathologyDetector::new(3, 0);
        assert!(
            first_trip(&mut d, &distinct).is_none(),
            "distinct inputs must not trip"
        );

        // Healthy interleaving: same call, but a different call breaks each run.
        let interleaved = [
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Read", serde_json::json!({"path": "a"})),
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Read", serde_json::json!({"path": "a"})),
        ];
        let mut d = PathologyDetector::new(2, 0);
        assert!(
            first_trip(&mut d, &interleaved).is_none(),
            "interleaved calls must not trip"
        );
    }

    #[test]
    fn trips_on_consecutive_errors_and_immediately_on_run_failed() {
        // Two consecutive tool errors trip at max_repeats=2.
        let errs = [
            tool_status("Bash", ToolStatus::Error),
            tool_status("Bash", ToolStatus::Error),
        ];
        let mut d = PathologyDetector::new(2, 0);
        let trip = first_trip(&mut d, &errs).expect("error spiral must trip");
        assert!(trip.contains("consecutive tool errors"), "{trip}");

        // RunFailed trips immediately, regardless of thresholds (both 0 here).
        let failed = [Event::session(
            "s",
            Payload::RunFailed(RunFailed {
                reason: "boom".into(),
                exit_code: 1,
            }),
        )];
        let mut d = PathologyDetector::new(0, 0);
        let trip = first_trip(&mut d, &failed).expect("RunFailed must always trip");
        assert!(trip.contains("run failed"), "{trip}");
        assert!(trip.contains("boom"), "{trip}");
    }

    #[test]
    fn trips_when_cumulative_tokens_exceed_budget() {
        // Cumulative input+output crosses the budget on the second Usage.
        let evs = [usage(40, 30), usage(20, 20)]; // 70, then 110
        let mut d = PathologyDetector::new(0, 100);
        let trip = first_trip(&mut d, &evs).expect("110 > 100 must trip");
        assert!(trip.contains("token blowout"), "{trip}");

        // Below budget: no trip.
        let mut d = PathologyDetector::new(0, 100);
        assert!(
            first_trip(&mut d, &[usage(40, 30)]).is_none(),
            "70 <= 100 must not trip"
        );
    }

    #[test]
    fn a_differing_event_resets_the_run() {
        // Two identical calls, a different call, then two more identical: no run
        // ever reaches three, so max_repeats=3 must not trip.
        let evs = [
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Read", serde_json::json!({"path": "x"})),
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "ls"})),
        ];
        let mut d = PathologyDetector::new(3, 0);
        assert!(
            first_trip(&mut d, &evs).is_none(),
            "a differing call must reset the repeat run"
        );

        // Likewise a non-error (Completed) step breaks an error spiral.
        let evs = [
            tool_status("Bash", ToolStatus::Error),
            tool_status("Bash", ToolStatus::Completed),
            tool_status("Bash", ToolStatus::Error),
        ];
        let mut d = PathologyDetector::new(2, 0);
        assert!(
            first_trip(&mut d, &evs).is_none(),
            "a completed step must reset the error run"
        );
    }

    #[test]
    fn no_flags_trips_only_on_run_failed() {
        // With both thresholds 0, repeats and errors are inert — only RunFailed.
        let benign = [
            running("Bash", serde_json::json!({"command": "ls"})),
            running("Bash", serde_json::json!({"command": "ls"})),
            tool_status("Bash", ToolStatus::Error),
            tool_status("Bash", ToolStatus::Error),
            usage(10_000, 10_000),
        ];
        let mut d = PathologyDetector::new(0, 0);
        assert!(
            first_trip(&mut d, &benign).is_none(),
            "no flags → inert on repeats/errors/tokens"
        );
    }
}
