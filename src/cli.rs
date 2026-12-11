//! Subcommand argument definitions for the `pillbox` CLI.
//!
//! The top-level `Cli` struct and `Command` enum live in `main.rs`; the
//! per-area `*Action` subcommand enums live here so `main.rs` stays a
//! readable entrypoint instead of a 1k-line clap wall. Each enum is the
//! declarative shape of one command group; the matching behavior lives
//! in `commands/<area>.rs` and dispatches off these.

use std::path::PathBuf;

use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub(crate) enum SnapshotAction {
    /// List every snapshot in the pillbox's repository.
    List {
        /// Emit a JSON array of snapshot records on stdout. Stable
        /// schema — pin against `version: 1`.
        #[arg(long)]
        json: bool,
    },
    /// Show one snapshot's metadata. Accepts a unique prefix.
    Show {
        /// Snapshot handle (full hex ID or a unique prefix ≥ 4 chars).
        handle: String,
        /// Emit the snapshot record as JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Remove one snapshot. Data packs survive until a future `prune`.
    Rm {
        /// Snapshot handle (full hex ID or a unique prefix ≥ 4 chars).
        handle: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum BookmarkAction {
    /// List every bookmark in the current project pillbox.
    List {
        /// Emit JSON. Stable schema — pin against `version: 1`.
        #[arg(long)]
        json: bool,
    },
    /// Show one bookmark.
    Show {
        /// Bookmark name.
        name: String,
        /// Emit JSON. Stable schema — pin against `version: 1`.
        #[arg(long)]
        json: bool,
    },
    /// Point a bookmark at a snapshot. Defaults to `latest`.
    Set {
        /// Bookmark name. Allows slash refs like `session/abc123`.
        name: String,
        /// Snapshot handle/prefix, or `latest`. Defaults to `latest`.
        snapshot: Option<String>,
    },
    /// Remove one bookmark. The underlying snapshot is untouched.
    Rm {
        /// Bookmark name.
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum SandboxAction {
    /// Spawn a long-lived microVM on a CoW, secret-scrubbed clone of the
    /// workspace, kept idle so commands can be `exec`'d into it. Prints the
    /// sandbox id on stdout.
    Spawn {
        /// Not supported: the sandbox boots this pillbox's runner image
        /// (`[runner] image` in pillbox.toml). Passing it is a usage error.
        #[arg(long, value_name = "IMAGE", hide = true)]
        image: Option<String>,
        /// Provision for an agent harness (`claude` today: only an env-forked
        /// agent with a stdout adapter qualifies, so the guest never holds a
        /// real credential). Commands then run as uid 1000 so the agent channel
        /// can drive it headlessly. Omit for a bare exec-only sandbox (commands
        /// run as root).
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,
        /// Host directory the sandbox's workspace clone is taken from (default: cwd).
        #[arg(long, value_name = "PATH")]
        workspace: Option<PathBuf>,
        /// Human label, surfaced in `sandbox list`.
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,
    },
    /// Run an agent turn in a sandbox (the agent channel). Streams the agent's
    /// activity as contract events; `--json` emits them as JSONL, otherwise a
    /// human-readable trace. The sandbox must have been spawned `--agent`.
    Agent {
        /// Sandbox id (or unique prefix ≥ 4 chars).
        id: String,
        /// Emit contract events as JSONL instead of a human trace.
        #[arg(long)]
        json: bool,
        /// The prompt, after `--`.
        #[arg(trailing_var_arg = true, value_name = "PROMPT")]
        prompt: Vec<String>,
    },
    /// Run a command in a sandbox (PTY-free). Default streams raw output and
    /// mirrors the exit code; `--json` emits structured exec events as JSONL.
    Exec {
        /// Sandbox id (or unique prefix ≥ 4 chars).
        id: String,
        /// Emit `ExecStarted`/`ExecOutput`/`ExecExit` as JSONL instead of
        /// passing raw bytes through to the terminal.
        #[arg(long)]
        json: bool,
        /// Command and arguments, after `--`.
        #[arg(trailing_var_arg = true, value_name = "ARGV")]
        argv: Vec<String>,
    },
    /// Tear down a sandbox — stop its VM, remove its clones, then its record.
    Destroy {
        /// Sandbox id (or unique prefix ≥ 4 chars).
        id: String,
    },
    /// List sandboxes in the current pillbox.
    List {
        /// Emit JSON. Stable schema — pin against `version: 1`.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WorkspaceAction {
    /// Rotate the repository encryption password.
    Rekey,
    /// Restore a snapshot from a rustic-on-S3 repo addressed by explicit
    /// coordinates — NO pillbox / meta.json / state dir required. The
    /// managed-tier Durable Object execs this inside a bare container to
    /// rehydrate the workspace before the agent runs.
    ///
    /// Secrets are read from the environment ONLY, never flags/argv:
    /// `PILLBOX_R2_ACCESS_KEY`, `PILLBOX_R2_SECRET_KEY`,
    /// optional `PILLBOX_R2_SESSION_TOKEN`, `PILLBOX_REPO_PASSWORD`.
    Restore(RemoteRepoRestore),
    /// Snapshot a directory into a rustic-on-S3 repo addressed by explicit
    /// coordinates — NO pillbox required. Prints ONLY the new snapshot
    /// handle (64-hex) as the final line of stdout. The managed-tier
    /// Durable Object execs this to push results out after the agent runs.
    ///
    /// Secrets are read from the environment ONLY, never flags/argv:
    /// `PILLBOX_R2_ACCESS_KEY`, `PILLBOX_R2_SECRET_KEY`,
    /// optional `PILLBOX_R2_SESSION_TOKEN`, `PILLBOX_REPO_PASSWORD`.
    Backup(RemoteRepoBackup),
}

/// Non-secret S3 repo coordinates shared by `restore`/`backup`. Secrets
/// (R2 keys + repo password) are deliberately absent — they come from the
/// environment so they never land in argv, shell history, or a process
/// listing.
#[derive(clap::Args, Debug)]
pub(crate) struct RemoteRepoCoords {
    /// S3-compatible endpoint URL (e.g. an R2 account endpoint).
    #[arg(long, value_name = "URL")]
    pub(crate) endpoint: String,
    /// Bucket holding the rustic repo.
    #[arg(long, value_name = "BUCKET")]
    pub(crate) bucket: String,
    /// S3 region. R2 ignores it but the driver requires a value; defaults
    /// to `auto` (R2's convention) when omitted.
    #[arg(long, value_name = "REGION", default_value = "auto")]
    pub(crate) region: String,
    /// Key prefix (repo root) inside the bucket. May be empty.
    #[arg(long, value_name = "PREFIX", default_value = "")]
    pub(crate) prefix: String,
}

#[derive(clap::Args, Debug)]
pub(crate) struct RemoteRepoRestore {
    #[command(flatten)]
    pub(crate) coords: RemoteRepoCoords,
    /// Snapshot handle (or unique prefix) to restore.
    #[arg(long, value_name = "HANDLE")]
    pub(crate) snapshot: String,
    /// Directory to restore into (created if absent).
    #[arg(long, value_name = "DIR")]
    pub(crate) target: String,
}

#[derive(clap::Args, Debug)]
pub(crate) struct RemoteRepoBackup {
    #[command(flatten)]
    pub(crate) coords: RemoteRepoCoords,
    /// Directory to snapshot into the repo.
    #[arg(long, value_name = "DIR")]
    pub(crate) target: String,
    /// Full snapshot handle restored before this backup. The managed helper
    /// records it as the result snapshot's lineage edge.
    #[arg(long, value_name = "HANDLE")]
    pub(crate) parent: String,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SecretAction {
    /// Store a secret value (reads from stdin by default).
    Add {
        name: String,
        #[arg(long, value_name = "VAR")]
        from_env: Option<String>,
        #[arg(long)]
        if_not_exists: bool,
        /// Write to the global pillbox instead of the resolved one.
        #[arg(long)]
        global: bool,
        /// Mark this secret as vaulted (stub-swap at injection time).
        #[arg(long)]
        vault: bool,
        #[arg(long, value_name = "KNOWN_NAME", requires = "vault",
              conflicts_with_all = ["host", "header_scheme", "prefix"])]
        maps_to: Option<String>,
        #[arg(long, value_name = "HOST", requires = "vault")]
        host: Option<String>,
        #[arg(long = "header-scheme", value_name = "SCHEME", requires = "vault")]
        header_scheme: Option<String>,
        #[arg(long, value_name = "PREFIX", requires = "vault")]
        prefix: Option<String>,
    },
    /// List stored secret names (project + global, deduplicated).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show a secret's value (masked by default).
    Show {
        name: String,
        #[arg(long)]
        reveal: bool,
        #[arg(long, requires = "reveal")]
        to_stdout: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete a stored secret from the resolved scope (or `--global`).
    Rm {
        name: String,
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum EnvAction {
    Load {
        name: String,
        path: PathBuf,
        #[arg(long)]
        if_not_exists: bool,
        #[arg(long)]
        global: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Show {
        name: String,
        #[arg(long)]
        reveal: bool,
        #[arg(long, requires = "reveal")]
        to_stdout: bool,
        #[arg(long)]
        json: bool,
    },
    Rm {
        name: String,
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AuthAction {
    /// Run the OAuth flow inside a one-shot sandbox.
    Login {
        /// Agent to authenticate (`claude` | `codex` | `opencode`).
        #[arg(long, value_name = "AGENT")]
        agent: String,
        /// Reserved — v0.6 PR 2 always writes to global. Pass for
        /// forward compatibility; identical to default behavior today.
        #[arg(long)]
        global: bool,
    },
    /// Show which agents have authenticated state.
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        global: bool,
    },
    /// Remove an agent's persistent state.
    Rm {
        provider: String,
        #[arg(long)]
        global: bool,
    },
}

/// Terminal status passed to `pillbox session done <id>`. Maps to the
/// `session.completed` / `session.failed` event types in `events.rs`.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum DoneStatus {
    Ok,
    Failed,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SessionAction {
    /// List sessions started from this pillbox (oldest first).
    List {
        /// Emit a JSON array of session records. Pin to `version: 1`.
        #[arg(long)]
        json: bool,
    },
    /// Show one session (accepts a unique id prefix ≥ 4 chars).
    Info {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Diagnose one session: derived status, failure detail, and an activity
    /// summary from the durable log — the "what happened / why is it stuck"
    /// companion to `info`. Accepts a unique id prefix ≥ 4 chars.
    Diagnose {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Summarize a session's model usage and any managed infrastructure cost
    /// envelope. Provider-reported spend is never presented as an all-in total.
    Cost {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Reattach to a detached session. Streams the session's PTY back
    /// into the current terminal. Detach again with Ctrl-A + D or by
    /// running `pillbox session detach <id>` from another shell.
    Attach { id: String },
    /// Signal a currently-attached pillbox process to detach. The
    /// session record is left in place; the backend keeps running.
    /// Idempotent — no error if the session is already detached.
    Detach { id: String },
    /// Tear down the backend resources (kill the sandbox) and remove
    /// the session record. Idempotent.
    Rm { id: String },
    /// Drive a running (detached) session. For a server agent this is one
    /// turn: it is recorded as an invocation of the session, sent, and the
    /// command waits until the agent goes idle, finishes or fails, then exits 0
    /// only if the turn completed. Re-sending with the same `--invocation-id`
    /// reads that turn's record back and never prompts the agent twice. For a
    /// PTY agent the text is keystrokes inside its one run: sent as-is (add a
    /// trailing newline to submit to a TUI) and the command returns at once.
    Send {
        id: String,
        /// Text to send (as-is). Include a trailing newline/`\r` to submit to a PTY agent.
        text: String,
        /// Name this turn so a retry is exact (server agents). Default: a fresh id,
        /// printed on stderr.
        #[arg(long, value_name = "ID")]
        invocation_id: Option<String>,
        /// Stop waiting for the turn after this many seconds (server agents); the
        /// turn is then recorded `interrupted`. Omit to wait indefinitely.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
    /// Annotate a session: record an attributed, durable §0 comment WITHOUT
    /// driving the agent (the async, keyboard-free "chime in" — distinct from
    /// `send`, which steers). Lands in the log stamped with your actor; an
    /// orchestrator may inject it as agent context. `--anchor` references what
    /// it's about (a seq, a path, a message id).
    Annotate {
        id: String,
        /// The comment text.
        text: String,
        /// Optional reference to what the annotation is about (free-form).
        #[arg(long)]
        anchor: Option<String>,
    },
    /// Watch a session's event stream rendered to this terminal — the
    /// human-facing reader over the durable log (the `docker logs` model;
    /// `subscribe` is the machine/WS sibling). For a live session it tails the
    /// transcript→log as the agent works. Ctrl-C to stop. Accepts an id prefix.
    Watch {
        id: String,
        /// Start from this seq (0 = full history from the top, the default).
        #[arg(long, default_value_t = 0)]
        from: u64,
    },
    /// Stream a session's durable event log to WebSocket subscribers as
    /// JSON (one Event per text frame, in seq order). The §0 read surface a
    /// chat bridge / orchestrator / browser connects to without a shell.
    /// Serves localhost until Ctrl-C. Accepts a unique id prefix.
    Subscribe {
        id: String,
        /// Start from this seq (0 = full replay from the top, the default).
        #[arg(long, default_value_t = 0)]
        from: u64,
        /// Address to bind (default `127.0.0.1:0` — an ephemeral port,
        /// printed on start).
        #[arg(long)]
        bind: Option<String>,
    },
    /// Rehydrate a session's result workspace into a directory. Reads
    /// `result_snapshot` from the session record (set by `session done
    /// --result-snapshot`) and asks the workspace backend to pull it.
    /// If no snapshot was pushed but the backend still has the session's
    /// live workspace clone on disk (a libkrun server/detached run edits a
    /// CoW clone that nothing snapshots), pulls straight from that clone
    /// instead — so a headless server session's edits are recoverable
    /// before `session rm` scrubs the clone. Used by orchestrators for
    /// post-mortem inspection of a failed fork: analyzer agents read the
    /// failed session's workspace without having to re-run anything.
    Pull {
        id: String,
        /// Destination directory. Created if missing. Defaults to
        /// `./session-<id>` so two sequential pulls don't clobber each
        /// other.
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
    },
    /// Externally grade a session's result — the **verifiable, non-self-
    /// reported reward channel** the optimization loops gate on. Runs the grader
    /// with cwd = the rehydrated result-snapshot (or `--workspace`/`--snapshot`),
    /// captures its **exit code + output**, and appends a `scored` §0 event.
    /// `--cmd` is one verifier (exit 0 → passed/score 1.0, else 0.0; output →
    /// feedback); `--rubric FILE` is N named criteria → per-criterion verdicts
    /// (`criteria[]`) + a fractional score. Distinct from `session done
    /// --status`, the agent's self-report (Goodhart-banned as a reward).
    #[command(group(clap::ArgGroup::new("grader").required(true).args(["cmd", "rubric"])))]
    Score {
        id: String,
        /// Verifier command, run via `sh -c` with cwd = the graded workspace.
        /// Its exit status is the verifiable pass/fail; its output is the
        /// feedback gradient (e.g. `pytest -q`, `cargo test`, a scoring script).
        /// Mutually exclusive with `--rubric`.
        #[arg(long, value_name = "CMD")]
        cmd: Option<String>,
        /// Grade against a rubric file instead of one `--cmd`: each non-blank,
        /// non-`#` line is `NAME :: COMMAND`, a named criterion run via `sh -c`
        /// in the graded workspace. The `scored` event gains per-criterion
        /// verdicts (`criteria[]`) and `score` becomes the passed fraction — the
        /// rich, decomposed feedback an optimizer reflects on. Mutually exclusive
        /// with `--cmd`.
        #[arg(long, value_name = "FILE")]
        rubric: Option<PathBuf>,
        /// Grade this snapshot (rehydrated) instead of the session's
        /// `result_snapshot`.
        #[arg(long, value_name = "HANDLE")]
        snapshot: Option<String>,
        /// Grade this directory directly (skip snapshot rehydration) — for a
        /// session whose result is already on disk.
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Run the grader inside a one-shot microVM (the runner image's
        /// toolchain) against the workspace, instead of on the host — for real
        /// repos whose tests need the image's deps. Requires the `libkrun`
        /// feature. The grader-VM is offline (no network) + secret-free by
        /// default; opt into network with `--grader-egress`.
        #[arg(long = "in-sandbox")]
        in_sandbox: bool,
        /// Let the `--in-sandbox` grader reach these hosts (repeatable) so a real
        /// repo's tests can fetch deps — e.g. `--grader-egress pypi.org
        /// --grader-egress files.pythonhosted.org` (pip) or `registry.npmjs.org`
        /// (npm). Routed through the same DNS-fence + MITM (empty swap, no creds)
        /// as a vault run; every other host stays fenced. Trades the offline
        /// reproducibility guarantee for reachability. Only valid with `--in-sandbox`.
        #[arg(long = "grader-egress", value_name = "HOST")]
        grader_egress: Vec<String>,
        /// Run the `--in-sandbox` grader as `nobody`. Dispatch sets this after
        /// locking protected paths (no write bit, owner included) and making the
        /// rest of the grade tree world-writable, so a root `build.rs` cannot
        /// chmod the tests back and rewrite them. Requires `--in-sandbox`.
        #[arg(long = "drop-privileges")]
        drop_privileges: bool,
        /// Emit the verdict as JSON on stdout — `{version, session, grader,
        /// passed, score, feedback, seq}` — so a caller reads the structured
        /// result directly instead of scraping stdout text or the §0 log. The
        /// `scored` event is appended when the grader ran; a microVM that exits
        /// before the grader starts is an error and records nothing. `seq` is
        /// the event's log seq.
        #[arg(long)]
        json: bool,
    },
    /// Drain a session's durable raw §0 capture (its persisted `/event` stream)
    /// into the canonical `log.jsonl`, post-hoc and idempotent. For headless /
    /// batch runs (the optimization loop) where no live `subscribe`/`watch` ran
    /// to fill the log: the reparented guest outlives `run`, so a host-side live
    /// tailer can't persist for it, but the guest's capture file does — so the
    /// full agent trajectory lands in the §0 log without racing the session.
    /// libkrun server agents today; PTY sessions drain live via
    /// `session subscribe`/`watch`. Re-running is a no-op (already ingested).
    Ingest {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Read a session's durable §0 log (`log.jsonl`) — the per-session event
    /// stream `score`/`ingest`/`wait-idle` write. The structured §0 read an
    /// orchestrator uses instead of opening the on-disk log by hand. Emits one
    /// event JSON per line (seq order). Distinct from `session events`, which is
    /// the pillbox-wide *lifecycle* stream (`session.started`/`dropped`).
    Log {
        id: String,
        /// Keep only events whose payload `type` is one of these (repeatable;
        /// snake_case tags, e.g. `tool_call`, `scored`, `message_end`). Unknown
        /// tags simply match nothing — a typo yields empty output, not an error.
        #[arg(long = "type", value_name = "TYPE")]
        r#type: Vec<String>,
        /// Emit only the last matching event (after `--type` filtering) — the
        /// "what's the latest scored/idle verdict" read.
        #[arg(long)]
        last: bool,
        /// Start from this seq, inclusive (default 0 = the whole log).
        #[arg(long, value_name = "SEQ")]
        from: Option<u64>,
    },
    /// Block until the session's current turn goes idle — the agent finished and
    /// is waiting for input (the §0 `AttentionRequired{NeedsInput}` signal, or a
    /// terminal `RunFinished`). The drive-surface "turn done" primitive: an
    /// orchestrator `session send`s a prompt, then `wait-idle` instead of polling.
    /// Drains the §0 capture into the durable log WHILE waiting (so the trajectory
    /// lands too — a later `session ingest` is then redundant). Exits 0 when idle,
    /// 1 on `--timeout`. Reads new events from the current log tail (or `--from SEQ`).
    WaitIdle {
        id: String,
        /// Give up after this many seconds (exit 1). Omit to wait indefinitely.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Wait for an idle event with `seq >= FROM` (default: only events after
        /// the current log tail — i.e. the turn you just triggered).
        #[arg(long, value_name = "SEQ")]
        from: Option<u64>,
    },
    /// Circuit-breaker over a session's LIVE §0 stream: subscribe, run a pure
    /// pathology detector over each event, and on a trip either kill the session
    /// (`--kill`) or just log the trip and exit 0 (the default dry-run). A
    /// standalone monitor — NOT wired into `dispatch`'s send→wait-idle loop.
    /// Detects: a repeated-identical tool call, an error spiral / `RunFailed`,
    /// and a cumulative-token blowout. With no `--max-*` flags set, it trips only
    /// on `RunFailed`. Returns when it trips, the stream ends, or Ctrl-C.
    Guard {
        id: String,
        /// Trip if the same tool call (name + input) fires this many times in a
        /// row, or this many consecutive tool errors occur. 0 disables both the
        /// repeat and error-spiral detectors (`RunFailed` still trips).
        #[arg(long = "max-repeats", value_name = "N", default_value_t = 0)]
        max_repeats: u32,
        /// Trip if the session's cumulative `Usage` tokens (input + output)
        /// exceed this budget. 0 disables the token-blowout detector.
        #[arg(long = "max-tokens", value_name = "N", default_value_t = 0)]
        max_tokens: u64,
        /// Arm termination: on a trip, tear down the session (the orphan-safe
        /// `session rm` kill path). Without it (the default), a trip is logged
        /// and the guard exits 0 — a dry run, since `--kill` can destroy a VM.
        #[arg(long)]
        kill: bool,
    },
    /// Tear down every session whose `expires_at` is in the past.
    /// Drives `session rm` for each — sandbox killed, record deleted.
    /// Sessions with no `expires_at` (no `--ttl` at spawn) are left
    /// alone forever; the user / orchestrator owns the policy.
    /// Intended for cron / orchestrator schedules; pillbox doesn't
    /// auto-prune on every invocation.
    Prune {
        /// List what would be pruned without actually pruning. Useful
        /// for sanity-checking a cron entry before turning it on.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Mark a session done, emitting `session.completed` or
    /// `session.failed` to every configured sink (JSONL + webhook +
    /// OTel). Invoked manually for orchestrator-driven completion, or
    /// automatically by the in-sandbox wrapper script after the agent
    /// exits. Does NOT tear down the sandbox — use `session rm` for
    /// that.
    ///
    /// Sandbox-side use: when called from inside a sandbox where the
    /// session record doesn't exist locally, builds a stub payload from
    /// the id and relies on webhook / OTel sinks to ferry the event to
    /// the host or orchestrator.
    Done {
        id: String,
        /// `ok` → emits `session.completed`. `failed` → emits
        /// `session.failed`.
        #[arg(long, value_enum)]
        status: DoneStatus,
        /// Free-text reason. Only meaningful with `--status failed`;
        /// surfaced in the event payload + via OTel `status.message`.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
        /// Exit code of the agent process, if known. Surfaced in the
        /// event payload + as an OTel attribute on the span.
        #[arg(long = "exit-code", value_name = "N")]
        exit_code: Option<i32>,
        /// Path (rustic snapshot URL or local file) to the agent's
        /// captured tool-call trace. Carried verbatim through to event
        /// consumers; pillbox doesn't dereference it today.
        #[arg(long = "trace-path", value_name = "PATH")]
        trace_path: Option<String>,
        /// Rustic snapshot handle of the agent's result workspace,
        /// captured by the in-sandbox wrapper (`pillbox push --tag
        /// session-<id>`) after the agent exits. Recorded on the
        /// session record so `pillbox session pull <id>` can rehydrate
        /// it later; also included in the terminal-event payload.
        #[arg(long = "result-snapshot", value_name = "HANDLE")]
        result_snapshot: Option<String>,
    },
    /// Stream session lifecycle events as JSONL on stdout.
    ///
    /// v0.7 spike emits `session.started` and `session.dropped` only;
    /// PR 2 adds `completed`/`failed` + webhook + OTel sinks. The
    /// `--json` flag is reserved for compat — every line is already
    /// JSON today; the flag exists so PR 2 can introduce a human
    /// default without breaking orchestrator callers.
    Events {
        /// Keep streaming as new events arrive (`tail -f` shape).
        #[arg(long)]
        follow: bool,
        /// Reserved for compat. v0.7 spike output is always JSONL.
        #[arg(long)]
        json: bool,
    },
    /// Drain (or `--follow`) an agent-native transcript file
    /// (Claude Code's `~/.claude/projects/<encoded>/<uuid>.jsonl`
    /// or Codex's `~/.codex/sessions/<y>/<m>/<d>/rollout-*.jsonl`)
    /// and emit one OTLP child span per rendered event, parented
    /// under the session span derived from `--session-id`. Requires
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` to be set to actually ship
    /// the spans — the parser still runs without it (useful for
    /// counting parses dry-run).
    ///
    /// Auto-emit-on-sandbox-launch (bind-mount the transcript dir,
    /// auto-spawn the tailer) is a follow-up; today the tail is
    /// driven by hand.
    Transcript {
        /// Path to the .jsonl transcript file.
        file: PathBuf,
        /// Pillbox-run session id whose session span the emitted
        /// transcript spans should parent under.
        #[arg(long = "session-id", value_name = "ID")]
        session_id: String,
        /// Harness that wrote the file (`claude` or `codex`).
        /// Auto-detected from path when omitted: `~/.claude/...`
        /// → claude, `~/.codex/...` → codex.
        #[arg(long, value_enum)]
        agent: Option<TranscriptAgent>,
        /// After draining existing content, block waiting on FS
        /// notifications and emit spans for each appended line.
        /// Exit with Ctrl-C. Designed for "watch your agent think"
        /// — point it at a live transcript and watch Workshop
        /// stream as the agent runs.
        #[arg(long)]
        follow: bool,
    },
    /// Attach or read a structured session artifact — a typed, durable output
    /// that isn't an ordinary agent message (a grader report, judge critique,
    /// dispatch worker summary, code-exploration citations, self-harness
    /// proposal, patch metadata). The body lands in the session's content-
    /// addressed blob store; an `artifact` §0 event records the typed reference.
    /// List them with `session log --type artifact`.
    Artifact {
        #[command(subcommand)]
        action: ArtifactAction,
    },
}

/// `pillbox session artifact …` — write/read a structured artifact reference.
#[derive(clap::Subcommand, Debug)]
pub(crate) enum ArtifactAction {
    /// Store an artifact body (from `--file` or stdin) in the blob store and
    /// append an `artifact` event referencing it. Prints `seq` + the blob ref
    /// (or, with `--json`, the full reference envelope). The way a host-side
    /// tool — a grader, a judge, a FastContext explorer — attaches output to a
    /// session without inlining it into the transcript.
    Put {
        /// Session id (or unique prefix ≥ 4 chars).
        id: String,
        /// Typed kind in a dotted namespace, e.g. `eval.grader_report`,
        /// `judge.report`, `dispatch.worker_summary`, `code_explore.citations`.
        #[arg(long)]
        kind: String,
        /// One-line summary — enough to triage from the log without fetching
        /// the body.
        #[arg(long)]
        summary: Option<String>,
        /// MIME-ish content type of the body (`application/json`, `text/plain`,
        /// `application/x-ndjson`, …).
        #[arg(long = "content-type", value_name = "TYPE")]
        content_type: Option<String>,
        /// Poolability class: `content` (default, local-only) or `signal`
        /// (scrub-poolable metadata). See docs/session-event-log.md.
        #[arg(long, value_enum, default_value_t = ArtifactClassArg::Content)]
        class: ArtifactClassArg,
        /// Correlate this artifact with a fan-out worker (a dispatch worker id).
        #[arg(long = "worker", value_name = "ID")]
        worker: Option<String>,
        /// Read the body from this file instead of stdin.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Emit the reference envelope as JSON (`{version, session, seq, kind,
        /// ref, bytes, class}`) instead of the human line.
        #[arg(long)]
        json: bool,
    },
    /// Read an artifact body by blob ref, writing it to stdout (the lazy
    /// dereference of a reference seen via `session log --type artifact`).
    Get {
        /// Session id (or unique prefix ≥ 4 chars).
        id: String,
        /// The blob ref (sha256 hex) to dereference.
        #[arg(long = "ref", value_name = "SHA256")]
        r#ref: String,
    },
}

/// `--class` selector for `session artifact put` (maps to
/// [`crate::contract::ArtifactClass`], which stays clap-free).
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum ArtifactClassArg {
    Content,
    Signal,
}

/// Harness selector for `pillbox session transcript --agent`.
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum TranscriptAgent {
    Claude,
    Codex,
}

#[derive(Subcommand, Debug)]
pub(crate) enum VaultAction {
    Ca {
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
}
