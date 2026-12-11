# Command reference

The full `pillbox` CLI surface — the detail behind the AGENTS.md router.

> **Substrate:** libkrun is THE local backend. `PILLBOX_BACKEND` picks the
> substrate a new run is placed on: unset (or `libkrun`) → the local libkrun
> microVM, `managed` → the experimental Cloudflare managed tier. Any other value
> is a usage error (exit 2) — `docker` included: the Docker backend was removed.
> A pillbox built without the `libkrun` feature (the in-guest tools build) has
> no substrate and refuses every command that needs one with exit 2.

## Command surface

### Lifecycle (top-level)

| Command | What it does |
|---|---|
| `pillbox init` | Create the global pillbox. Idempotent. |
| `pillbox new [--name N] [--agent A] [workspace flags]` | Create a project pillbox in cwd. Writes `pillbox.toml` + state dir + initializes a rustic repo. |
| `pillbox list [--json]` | Every pillbox on disk (global + projects). |
| `pillbox rm NAME` | Delete a project pillbox. Refuses `global`. |
| `pillbox info [--json]` | Show the resolved pillbox for cwd (or `--pillbox`). |

### Per-pillbox

Every command below resolves the current pillbox from cwd (or
`--pillbox NAME`). Add `--global` to writes that should target the
global pillbox regardless of where you are.

| Command | What it does |
|---|---|
| `pillbox run [--agent A] [opts] [-- args]` | Launch the agent against the current pillbox. |
| `pillbox dispatch --from-bookmark NAME -k N (--rubric FILE \| --cmd "VERIFIER") [--segments SPEC] [--retries N] [--stall-limit N] [--baseline-check] [--restate-task] [--protect PATTERN]… [--no-default-protect] [--grader-egress HOST]… [--grader-files DIR] [--agent A] [--model M] [--temperature F] [--memory] [--ttl DURATION] [--json] -- PROMPT…` | Fork `k` detached worker sessions from a snapshot bookmark onto one prompt, drive each to idle, **grade** each (rubric/cmd) on a scrubbed copy inside the grader microVM (protected paths — tests, CI, rubrics — restored from the bookmark; `--protect` adds more; `--grader-files DIR` injects hidden checks at `.pillbox-grader/`), **retry** failures with distilled feedback (cut short by the `--stall-limit` breaker when a rubric score stops rising), **select** the highest-scoring passer (tie-break: fewer retries, then earliest), and **pull** its workspace. `--baseline-check` grades the untouched bookmark on the host and refuses a reward that already passes there. `--restate-task` re-sends the task verbatim (in an `<original-task>` block) with every retry and every segment after the first; off by default. Emits a `DispatchVerdict` (`docs/dispatch.md`); exit 0 = winner, 1 = no worker passed, 2 = usage. **libkrun-only** (no grader VM → exit 2, no host fallback). Each worker's evidence lands as a `dispatch.worker_summary` §0 artifact. Losers are left running for `session rm`/`prune` (not auto-killed) — pass `--ttl` + `session prune` to reap a campaign. **Two axes:** fork-`k` = best-of-k **diversity** (use `--temperature`); **`--segments SPEC`** = the proven in-session **segmentation** lever — drive an ordered TOML chain of focused, checkpoint-gated sub-prompts in ONE session (the `--rubric`/`--cmd` stays the final reward; gates are per-segment). They compose. |
| `pillbox secret add NAME [opts]` | Store a secret. Scope: resolved (use `--global` to force global). |
| `pillbox secret list [--json]` | List secrets visible from the current pillbox (project + global, deduplicated). |
| `pillbox secret show NAME [--reveal] [--to-stdout] [--json]` | Show one secret (inheritance applies). |
| `pillbox secret rm NAME [--global]` | Delete a secret. |
| `pillbox env load NAME PATH [--global]` | Parse `.env` file, store as bundle. |
| `pillbox env list/show/rm` | Same shape as secrets. |
| `pillbox auth login --agent A` | Run the agent's OAuth flow inside a sandbox. Always writes to global. The login microVM reaches only the vault providers' hosts plus the hosts that agent's login flows need (e.g. `github.com` for GitHub Copilot's device flow in opencode/pi/prime-agent); a provider on any other host (GitHub Enterprise, a custom OpenAI-compatible base URL) fails at DNS, and the login ends with `pillbox: the egress fence refused <host> …`. For `cursor`, browser login (`agent login`) is one path; API-key auth is also supported via a stored `CURSOR_API_KEY` (see Cursor auth below). |
| `pillbox auth list/rm` | List/remove agent OAuth state. |
| `pillbox vault ca/status [--json]` | Inspect the per-pillbox vault CA. |
| `pillbox sidecar [--bind] [--json]` | Standalone vault sidecar process. |
| `pillbox session list [--json]` | List sessions started from this pillbox (oldest first). |
| `pillbox session info ID [--json]` | Show one session (accepts unique id prefix ≥ 4 chars). Structured-session JSON separates the persisted `execution.requested` provider/model/profile/reasoning request from `served_model` and `effective_limits`. Reported runtime facts cite their session-log `seq`; missing facts are explicit `unavailable` values and are never filled from the request. |
| `pillbox session diagnose ID [--json]` | Diagnose one session: derived status, failure detail, an activity summary from the durable log, and the **conditions table** (`Ready` / `AwaitingInput` / `Finished` / `ResultAvailable`, each True/False with a reason and a since-time) — the "what happened / why is it stuck" companion to `info`. `--json` carries the same `conditions[]` as `info`/`list` (schema below). Accepts an id prefix ≥ 4 chars. |
| `pillbox session attach ID` | Reattach to a detached local libkrun PTY session. Detach again with Ctrl-A + D or `pillbox session detach ID` from another shell. Managed sessions have no host PTY. |
| `pillbox session detach ID` | Signal the pillbox holding the session's attach lease to detach (SIGTERM, no-op if no process holds it). A second `session attach` while one is attached is refused. |
| `pillbox session send ID TEXT [--invocation-id ID] [--timeout SECS]` | Drive a running session through `LiveSession`. For a server-mode/managed agent this is one **turn**: a sealed invocation in `sessions/<id>/invocations/` that sends the prompt and returns when the agent goes idle, stops on an error, finishes or fails (exit 1 unless it went idle or finished), printing the turn's id. `--invocation-id` makes it retryable: the same id and text return the recorded turn without sending again; a different text is refused. A turn not seen to end within `--timeout` is `interrupted` (the agent may still be working). For a local libkrun PTY agent it writes raw keystrokes and returns at once (no turn, so no `--invocation-id`/`--timeout`); add a trailing newline/`\r` to submit to a TUI agent. On a libkrun PTY the body and that terminator go as two writes 250 ms apart, because a composer that gets both in one write can keep the turn as an unsent draft (Codex `codex` gets the body as a bracketed paste, then CR); the bytes are otherwise unchanged. |
| `pillbox session annotate ID TEXT [--anchor REF]` | Record an attributed, durable §0 comment WITHOUT driving the agent — the async, keyboard-free "chime in" (distinct from `send`, which steers). Lands in the log stamped with your actor; an orchestrator may inject it as agent context. `--anchor` references what it's about (a seq, a path, a message id). |
| `pillbox session subscribe ID [--from SEQ] [--bind ADDR]` | Stream a session's durable event log to WebSocket subscribers as JSON (one Event per text frame, in seq order from `--from`). For a **live** (detached) session it also tails the transcript→log while serving, so a driven detached session is readable; for a foreground/historical session it serves the existing log. Binds localhost (`--bind`, default `127.0.0.1:0` — printed) until Ctrl-C. The §0 local read surface a chat bridge / orchestrator / browser connects to without a shell. If `$PILLBOX_EVENTS_WEBHOOK` is set, also POSTs attention signals to it (read-side). |
| `pillbox session watch ID [--from SEQ]` | Render a session's event stream to **this terminal** — messages by role, tools (⚙/✓/✗), thinking, the ⏳ attention signal — the human-facing reader (`docker logs` model; `subscribe` is the machine/WS sibling). Tails a live session as it works. Ctrl-C to stop. Accepts an id prefix. |
| `pillbox session rm ID` | Tear down the backend (kill sandbox) and remove the session record. |
| `pillbox session done ID --status ok\|failed [--reason TEXT] [--exit-code N] [--trace-path PATH] [--result-snapshot HANDLE]` | Emit `session.completed` / `session.failed` to every configured sink. Invoked automatically by the in-sandbox wrapper after the agent exits (also passes `--result-snapshot` from the result workspace push); can also be called manually. On the host, the terminal event is where the run's outcome and result snapshot are recorded (the session record is written once, at launch), so a failed write to `events.jsonl` fails the command. Does NOT tear down the sandbox — use `session rm` for that. |
| `pillbox session pull ID [--to DIR]` | Rehydrate a session's result workspace into a directory. Reads `result_snapshot` from the run's terminal event; errors clearly if the agent hasn't finished. Default `DIR` is `./session-<id>`. |
| `pillbox session score ID (--cmd "VERIFIER" \| --rubric FILE) [--snapshot HANDLE \| --workspace DIR] [--in-sandbox] [--drop-privileges] [--grader-egress HOST]… [--json]` | **Externally grade** a session's result — the verifiable, non-self-reported reward channel (vs `session done --status`, which is the agent's self-report, Goodhart-banned). `--cmd VERIFIER` runs one command via `sh -c` with cwd = the rehydrated `result_snapshot` (or `--snapshot`/`--workspace`), captures its **exit code + output**, and appends a `scored` §0 event (exit 0 → passed/score 1.0, else 0.0; combined output → `feedback`, tail-capped at 32K). **`--rubric FILE`** (mutually exclusive with `--cmd`) grades against a checklist — each non-blank, non-`#` line is `NAME :: COMMAND`, a named criterion run in the same workspace — and the `scored` event gains **per-criterion verdicts** (`criteria: [{name, passed, feedback}]`) with `score` = the passed fraction (a real gradient; the decomposed feedback an optimizer reflects on). Default runs on the host; **`--in-sandbox`** runs it in a one-shot microVM (the runner toolchain, offline + secret-free) — for real repos whose tests need the image's deps (libkrun feature). The guest prints a marker only after the workspace is mounted; if it is missing (the VM died first) the command errors and records no `scored` event. **`--drop-privileges`** (in-sandbox only) runs that grader as `nobody` — dispatch sets it once protected paths are mode-locked. **`--grader-egress HOST`** (repeatable, in-sandbox only) opens the grader's DNS-fence to the listed hosts so its tests can fetch deps (`--grader-egress pypi.org --grader-egress files.pythonhosted.org` for pip; `registry.npmjs.org` for npm) — same MITM-with-empty-swap path as a vault run, no creds, every other host fenced; trades offline reproducibility for reachability. **`--json`** emits the verdict (`{version, session, grader, passed, score, feedback, seq}`) on stdout so a loop reads the result directly — no stdout-scrape, no §0-log reach-in; `seq` is the `scored` event's log seq. Otherwise read back via the session's §0 log (`session subscribe`/`watch` or the log file); the optimization loops consume these. |
| `pillbox session ingest ID [--json]` | Drain a session's durable raw §0 capture (its persisted `/api/event` stream) into the canonical `log.jsonl`, **post-hoc and idempotent**. For headless/batch runs (the optimization loop) where no live `subscribe`/`watch` filled the log: the reparented guest outlives `run`, so a host-side live tailer can't persist for it, but the guest's capture file does — so the full agent **trajectory** (messages + tool calls) lands in the §0 log without racing the session. Run it BEFORE `session score` so trajectory events precede the `scored` event in seq order. Re-running is a no-op (`.ingested` marker). **libkrun opencode today**; PTY sessions drain live via `session subscribe`/`watch`. No VM boot — pure file read + log append. |
| `pillbox session log ID [--type TYPE]… [--last] [--from SEQ]` | **Read** a session's durable §0 log (`log.jsonl`) — the per-session event stream `score`/`ingest`/`wait-idle` write — as one event JSON per line in seq order. The structured §0 read an orchestrator/eval harness uses instead of opening the on-disk log by hand. `--type` filters by payload tag (repeatable; snake_case, e.g. `tool_call`, `scored`, `message_end`; an unknown tag matches nothing — typo → empty, not error); `--last` keeps only the final match (the "latest scored/idle verdict" read); `--from SEQ` starts mid-log. Resolves the session **record** (consistent with `score`/`ingest`), so an already-`rm`'d session's orphaned log isn't readable this way. Distinct from `session events`, the pillbox-wide *lifecycle* stream. |
| `pillbox session wait-idle ID [--timeout SECS] [--from SEQ]` | Block until the session's current turn goes **idle** — the agent finished and is waiting for input (the §0 `AttentionRequired` signal) or the run terminated (`RunFinished`/`RunFailed`). The "turn done" primitive `session send` waits on for a server agent; use it directly after keystrokes to a PTY agent. Drains the §0 capture into the durable log **while** waiting (so the trajectory lands too — a later `session ingest` is then redundant). Exits 0 on idle, **1 on `--timeout`**. Waits for an idle event after the current log tail (or `--from SEQ`). `session info --json` exposes the result-workspace path for graders/orchestrators. |
| `pillbox session guard ID [--max-repeats N] [--max-tokens N] [--kill]` | **Circuit-breaker** over a session's LIVE §0 stream: subscribe (filling the durable log as it watches, like `wait-idle`), run a **pure pathology detector** over each event, and on a trip either tear down the session (`--kill`, the orphan-safe `session rm` kill path) or — by **default (dry-run)** — just log the trip and exit 0. `--kill` is the explicit arm because a kill can destroy a VM. Three event-driven signals: (1) a **repeated identical tool call** — the same (name, input) firing `≥ N` times in a row (`--max-repeats N`); (2) an **error spiral** — `≥ N` consecutive tool errors (same `--max-repeats` threshold), and any `RunFailed` always trips immediately; (3) a **token blowout** — cumulative `Usage` input+output tokens past `--max-tokens N`. `--max-repeats`/`--max-tokens` default to 0 (disabled); with neither set, the guard trips only on `RunFailed`. Returns when it trips, the stream ends, or Ctrl-C. A **standalone monitor** — not (yet) wired into `dispatch`'s send→wait-idle loop. (`--stall-secs`, a wall-clock watchdog, is a deferred follow-up.) |
| `pillbox session artifact put ID --kind K [--summary S] [--content-type T] [--class content\|signal] [--worker WID] [--file PATH] [--json]` | Attach a **structured artifact** to a session — a typed, durable output that isn't an ordinary agent message (a grader report, judge critique, dispatch worker summary, code-exploration citations, self-harness proposal, patch metadata). Reads the body from `--file` or stdin, stores it in the session's **content-addressed blob store** (`sessions/<id>/blobs/<sha256>`, idempotent dedup), and appends an `artifact` §0 event holding the small typed reference (`kind`/`summary`/`contentType`/`class`/`blobRef`/`bytes`/`workerId`) — the body **never inlines** into the log, so a big payload can't drown replay. `--kind` is a free-form dotted namespace (`eval.grader_report`, `judge.report`, `dispatch.worker_summary`, `code_explore.citations`, …); readers filter by prefix. `--class` carries the content-vs-signal poolability split (default `content` = local-only; `signal` = scrub-poolable metadata). `--json` emits `{version, session, seq, kind, ref, bytes, class}` so a loop reads the ref directly. The generalization of `scored` — the way any host-side tool (a grader, a judge, a FastContext explorer, the dispatch loop) attaches output without inlining it or being compiled into pillbox. The `artifact` event is the foundation the eval loop + dispatch-evidence channel consume. |
| `pillbox session artifact get ID --ref SHA256` | **Read** an artifact body by its blob ref (the lazy dereference of a `blobRef` seen via `session log --type artifact`) — streams the bytes to stdout. The ref is validated as a bare sha256 handle before any filesystem touch (the path-traversal guard). List a session's artifacts with `session log --type artifact`. |
| `pillbox session prune [--dry-run]` | Tear down every session whose `expires_at` is in the past (calls `session rm` per record). Sessions without `--ttl` are left alone. Intended for cron/orchestrator schedules; pillbox doesn't auto-prune. |
| `pillbox session events [--follow] [--json]` | Tail the local events stream (`<pillbox>/events.jsonl`). |
| `pillbox session transcript FILE --session-id ID [--agent claude\|codex] [--follow]` | Drain an agent-native transcript (Claude Code `~/.claude/projects/<encoded>/<uuid>.jsonl` or Codex `~/.codex/sessions/<y>/<m>/<d>/rollout-*.jsonl`) and emit one OTLP child span per rendered event, parented under the session span derived from `ID`. Harness auto-detected from path; `--agent` overrides. `--follow` drains then blocks waiting on FS notifications and emits spans for each appended line (Ctrl-C to stop) — the "watch your agent think" mode. Requires `OTEL_EXPORTER_OTLP_ENDPOINT` to actually ship; parser runs regardless and reports the event count. See [docs/observability.md](./docs/observability.md). |
| `pillbox doctor [--json]` | Diagnose `$HOME`, data-dir perms, the selected substrate (and, for libkrun, virtualization, runtime deps, disk headroom, orphaned VMMs), and whether the runner image is available for rootfs export (optional). |
| `pillbox version` | Print pillbox + runner image versions. |
| `pillbox push [--tag T] [--message M] [--bookmark NAME] [--parent HANDLE]… [--json]` | Snapshot cwd into the pillbox's rustic repo. `--bookmark NAME` also points a bookmark at the new snapshot atomically (snapshot+name in one call, bound to this push — no handle-copy or `latest` race; needs a project pillbox). `--parent HANDLE` (repeatable, prefix-ok) records parent snapshots as this one's **lineage** — the merge-back edge an orchestrator declares after merging collected results (`push --parent <base> --parent <winner>`). Parents resolve to full ids (unknown parent → error) and are stored pillbox-native (survive `session rm`, work on S3/R2); surfaced as a `parents` array by `snapshot show/list --json`. |
| `pillbox pull [--snapshot HANDLE \| --bookmark NAME]` | Restore cwd from a snapshot (defaults to latest) or bookmark. |
| `pillbox collect SESSION… [--to DIR] [--as-refs] [--json]` | **Collect** finished session results + lineage for an orchestrator to merge — the substrate half of a fan-out loop (pillbox collects, the orchestrator decides how to merge; `dispatch` = `collect` + grade + select-one). Rehydrates each session's result tree into `<to>/<session>/` (default `./collected`) and emits a `--json` manifest of the **merge triple** per result: `base_snapshot`/`base_git_anchor` (fork point + merge base commit), `result_snapshot` (theirs), `dir`, `source`. All-or-nothing on unfinished sessions. `--as-refs` also synthesizes a git commit per result (tree = result, parent = merge base) under `refs/pillbox/collect/<session>` so the orchestrator `git merge`/`jj`s with its own policy (requires cwd = git work tree; adds `ref` to the manifest). pillbox never merges. See docs/collect.md. |
| `pillbox snapshot list [--json]` | List every snapshot in the pillbox's repo. |
| `pillbox snapshot show HANDLE [--json]` | Show one snapshot (HANDLE may be a unique prefix). |
| `pillbox snapshot rm HANDLE` | Forget a snapshot (data packs survive until prune). |
| `pillbox bookmark list [--json]` | List named snapshot bookmarks. |
| `pillbox bookmark show NAME [--json]` | Show one bookmark. |
| `pillbox bookmark set NAME [HANDLE\|latest]` | Point a bookmark at a snapshot (defaults to latest). |
| `pillbox bookmark rm NAME` | Remove a bookmark; the underlying snapshot is untouched. |
| `pillbox workspace rekey` | Rotate the rustic repo password. **Caveat:** rustic_core 0.11 has no public API to delete the prior key; both passwords keep working until upstream lands deletion. Treat the old password as compromised. |

### Sandboxes — a long-lived exec target (microVM)

`pillbox run` launches one agent turn. The `sandbox` group instead spawns a
**long-lived** libkrun microVM you keep around and `exec`/`agent` into
repeatedly — the PTY-free exec channel an orchestrator drives. The VM works on
its own CoW, secret-scrubbed clone of the workspace (never the host directory):
its writes land in the clone, whose host path `sandbox list --json` reports as
`workspace_clone`. `PILLBOX_BACKEND=managed` and a build without libkrun refuse
`spawn`, and a record left by the removed Docker backend can only be destroyed
(its container is left for you to remove). See
[sandboxes](features/sandboxes.md).

| Command | What it does |
|---|---|
| `pillbox sandbox spawn [--agent A] [--workspace PATH] [--label TEXT]` | Boot an idle sandbox VM on a clone of the workspace (default: cwd); returns once its exec channel answers and prints the sandbox id. `--agent` (`claude` today) provisions the agent's credentials env-forked, so the guest only ever holds stubs, and runs commands as uid 1000; an agent that isn't vault-capable or has no stdout adapter is a usage error before anything boots; omit for a bare exec-only sandbox (commands run as root). `--image` is a usage error: the VM boots this pillbox's runner image. |
| `pillbox sandbox exec ID [--json] -- ARGV…` | Run a command (PTY-free) in the guest workspace. Streams raw output + mirrors the exit code; `--json` emits `ExecStarted`/`ExecOutput`/`ExecExit` as JSONL; a sandbox that refuses or can't be reached fails before `ExecStarted`. A command that can't start exits 127 (not found) or 126 (not executable, unusable cwd) with the reason on stderr. Each exec is its own connection, so execs may run concurrently. |
| `pillbox sandbox agent ID [--json] -- PROMPT…` | Run an agent turn (the agent channel) in a sandbox spawned `--agent`. Streams contract events; `--json` for JSONL, else a human trace. Only a sandbox spawned with an agent `spawn --agent` accepts (`claude`). Plain mode exits with the turn's outcome (the harness's non-zero exit, else `run_finished`'s exit code, else 1 when no `run_finished` arrived). `--json` exits 0 when `run_finished` already reports that outcome, as `exec --json` does with `ExecExit`, and with the outcome otherwise. |
| `pillbox sandbox list [--json]` | List sandboxes in the current pillbox (`--json` adds `workspace_clone` for a microVM sandbox). |
| `pillbox sandbox destroy ID` | Stop the sandbox VM, remove its rootfs and clones, then its record. A VM that can't be confirmed stopped keeps its record and files. A record pillbox can't drive (docker-backed, an unknown backend, or a libkrun handle that won't decode) is dropped with a stderr notice of what was left behind (for docker: `docker rm -f <container>`) and a line saying nothing was torn down, and exits 0; `exec` on one is a usage error. |

### Local VM filesystem isolation

Every local microVM uses a private writable rootfs clone, including `/tmp` and
system directories. The image cache is never mounted as a guest's writable root.
Detached/server sessions retain their own clone until `session rm` confirms
shutdown. Failed teardown preserves their session record and private files.
On macOS, seeds and clones use a private case-sensitive APFS sparse volume with
a 64 GiB logical ceiling. Fresh v5 seeds replace older generations for new launches;
old sessions retain their paths. The volume grows only as written and is not
automatically resized or unmounted. Insufficient host or volume space fails clearly.

### Structured run ownership

Local structured one-shot runs (`pi`, `prime-agent` and `cursor`) keep a lifetime socket to their
supervising CLI. The VMM arms its watcher before guest or egress work starts. If
the CLI exits or is killed, including SIGTERM and SIGKILL, the VMM terminates its
own process group; a session record does not transfer ownership. Normal return
also confirms teardown before reporting a result. This adds no run deadline.

Explicit detached sessions and server-mode sessions retain their existing
persistent ownership; `session attach` may still detach with SIGTERM.

### `pillbox run` flags

| Flag | Default | Purpose |
|---|---|---|
| `--agent A` | `pillbox.toml` `agent` field, then `claude` | Agent to launch (`claude` \| `claude-stream` \| `codex` \| `codex-serve` \| `opencode` \| `pi` \| `prime-agent` \| `cursor`). `pi`, `prime-agent`, `cursor` and `claude-stream` are libkrun-only structured one-shot agents (`stream-json` → §0; the prompt is everything after `--`). `claude-stream` runs `claude -p --output-format stream-json` headless, shares `claude`'s auth (one `auth login --agent claude`) and its vault env-fork (stubbed OAuth in the guest), takes an optional bare `--model` (`sonnet`, a full model id) plus `--reasoning-effort` (→ `--effort`), and rejects `--mcp`/`--detach`. The interactive PTY `claude` is the default and is unaffected. `prime-agent` is Prime Intellect's fork of pi: same `--model PROVIDER/MODEL`, adapter and posture as `pi`, with its own auth home (`~/.prime/agent/auth.json`). Cursor auth: `auth login --agent cursor` **or** inject `CURSOR_API_KEY` (see Cursor auth below). `codex-serve` drives `codex app-server` (codex's structured JSON-RPC protocol) as a server-mode agent — libkrun-only, shares `codex`'s auth (one `auth login --agent codex`), driven via `session send` + read via `session watch`/`subscribe`. The PTY `codex` is the default and unaffected. |
| `--workspace PATH` | cwd | Host directory to mount. |
| `--name NAME` | `pillbox.toml` `name`, else basename(workspace) | Mount-point name (`/workspace/NAME`). |
| `--mount HOST:GUEST` | — | Refused (exit 2, before anything launches): the microVM takes no extra host mounts. A preset `mount` is refused the same way. |
| `--with NAME[=ENV_VAR]` | — | Inject one stored secret. |
| `--env BUNDLE` | — | Inject every variable from a stored env bundle. |
| `--env-file PATH` | — | Inject every variable from a `.env` on disk. |
| `--vault` | — | Route agent traffic through the stub-swap proxy. |
| `--egress-allow HOST` | — | Open one host through the libkrun egress fence **and** the vault broker allowlist (repeatable; exact match, or `.suffix` for subdomains). For a self-hosted model endpoint or a registry a build needs. |
| `--egress-deny` | — | Switch on the vault broker's **default-deny**: block outbound to any host with no credential provider that isn't on `--egress-allow`. Enforced at the vault proxy — needs `--vault` (or a vaulted `--with`), else warns and is a no-op. See [docs/vault.md](./docs/vault.md). |
| `--memory` | — | Wire in swarm memory (the external [`kypp`](https://github.com/vu1n/kypp) engine, attached not owned): brief the agent from project memory at start, capture this session's §0 log after. Host-side, best-effort — a missing/erroring `kypp` warns, never fails the run. |
| `--mcp NAME=URL` | — | Attach a shared MCP server (`http(s)://`). NAME is what the agent sees. A server on the host's loopback (`localhost`/`127.0.0.1`/`[::1]:PORT`) is forwarded into the microVM at the gateway; a remote server must be `https://` on port 443 with a DNS host name, which joins the run's egress allowlist. claude, codex and opencode honor it; other agents and the managed tier refuse it. Repeatable. See [docs/shared-mcp.md](./docs/shared-mcp.md). |
| `--mcp-token NAME=SECRET_NAME` | — | Attach a bearer token (from the secret store) to a `--mcp NAME`. claude folds it into a 0600 headers tempfile; codex into an env var via `bearer_token_env_var`. Never lands in argv or shell history. Repeatable. |
| `--from-bookmark NAME` | — | Start from a named snapshot bookmark — the **guest** workspace is forked from that snapshot before the agent launches. Bookmark forks require the local libkrun backend. Without `--workspace`, the snapshot is materialized into a shared base cache and CoW-cloned per run (so `k` dispatch workers pay one restore, not `k`) and your **cwd and the selected project directory are left untouched** — use `pillbox pull` to restore a snapshot into cwd. With `--workspace DIR`, the snapshot is restored into that dir. |
| `--detach` | — | Start a local libkrun session and immediately return; the microVM and its credential/egress broker keep running. Reattach with `pillbox session attach <id>`. Managed detached finalization is not implemented. |
| `--events-webhook URL` | — | POST every lifecycle event to URL as JSON. Forwarded to the in-sandbox wrapper so terminal events (`session.completed`/`failed`) reach back to the orchestrator. Equivalent to `$PILLBOX_EVENTS_WEBHOOK`. See [docs/observability.md](./docs/observability.md) for the full sink reference (JSONL / webhook / OTLP via `$OTEL_EXPORTER_OTLP_ENDPOINT`). |
| `--ttl DURATION` | — | Per-session retention TTL — `30m` / `24h` / `7d` (`s`/`m`/`h`/`d` units only, max 365d). Writes `expires_at` to the record. `pillbox session prune` drops expired sessions. Requires `--detach`. |
| `--label TEXT` | — | Human label for a detached session, surfaced in `pillbox session list`. Only meaningful with `--detach`. |
| `--json` | — | Emit the started session as `{version:1, session:{id,…}}` on stdout instead of the human banner — `pillbox run --json \| jq -r .session.id`. Needs a persisted session: a `--detach` run (any agent) or a server-mode agent (`opencode`, always reparented). A foreground PTY run has nothing to emit and is rejected at dispatch. |
| `--preset NAME` | — | Apply the descriptor's `[preset.NAME]` — mounts, secret refs, env bundles, MCP servers, the egress allowlist and model knobs declared once in `pillbox.toml`. Explicit flags still win (lists union, scalars override, booleans or). Prints one stderr line saying what the preset contributed. Not `--profile` (the model profile). See [docs/config.md](./docs/config.md#presets--a-run-environment-by-name). |
| `--model PROVIDER/MODEL` | agent default | Requested model for a structured server agent, e.g. `openai/gpt-5.6-luna`. The provider and model are validated and persisted separately; compare them with runtime evidence in `session info --json`. |
| `--profile PROFILE` | explicit none | Optional exact model profile selected by the caller. Pillbox transports and records it; it does not choose Sol/Terra/Luna. Rejected for PTY-only integrations. |
| `--reasoning-effort low\|medium\|high` | harness default | Normalized requested reasoning effort. Runtime-native names remain observed evidence and do not widen this enum. Rejected for PTY-only integrations. |
| `--temperature FLOAT` | — | Sampling temperature for a server-mode agent (`opencode`), bound to the session's model when the server starts (OpenCode 2 has no per-prompt temperature). `0` = greedy/deterministic decoding (the eval rig's variance knob). Ignored by PTY agents. |
| `--parent ID` | — | The session this run forked from. Carried to the lifecycle event as `parent_session_id` and to OTel as `parent_span_id`, so a forked trace stitches across pillboxes. Observability metadata — the parent need not exist in this pillbox. |

Env composition order (later layers override earlier):

```
--env (lowest)  →  --env-file  →  --with (highest)
```

If a layer shadows an earlier variable, pillbox emits one note to
stderr:

```
pillbox: note: ANTHROPIC_API_KEY shadowed by --with
```

#### Agent sandbox defaults (claude)

The sandbox is the isolation boundary, so a `claude` run is launched
non-interactive-friendly by default: pillbox **pre-trusts** the mounted
workspace (seeds `~/.claude.json` so the trust dialog doesn't block) and passes
**`--permission-mode auto`** (so per-tool prompts don't stall a seeded or
driven session). Override the mode by passing your own after `--` (e.g.
`pillbox run -- --permission-mode plan`); it wins. Seed an interactive turn with
the agent's positional prompt: `pillbox run --agent claude -- "your prompt"`
(interactive, *not* `-p`). Full `--dangerously-skip-permissions` is refused by
claude as root (the runner runs as root); `auto` is the strongest mode that
works today.

#### Cursor auth

`cursor` accepts either OAuth login or a Cursor user API key (the CLI's
`CURSOR_API_KEY` / `--api-key` path). Prefer login for interactive use; prefer
the API key for CI / headless runs.

```sh
# Browser login (remote URL + poll; no localhost callback). Writes
# ~/.pillbox/global/auth/cursor/.config/cursor/auth.json
pillbox auth login --agent cursor

# API key — store once, inject on run (no login sentinel required)
pillbox secret add CURSOR_API_KEY          # paste key, Ctrl-D
pillbox run --agent cursor --with CURSOR_API_KEY -- "say hello"
```

`--with CURSOR_API_KEY` injects the secret as the env var `CURSOR_API_KEY`.
If the stored secret has a different name, map it onto that env var:
`--with MY_CURSOR_KEY=CURSOR_API_KEY`. The Cursor CLI reads `CURSOR_API_KEY`
specifically — renaming *away* from that name will fail auth. An env bundle /
`--env-file` that sets `CURSOR_API_KEY` works the same way. Cursor is not
vault-capable yet — do not pass `--vault` for this agent.

`--model` for cursor takes a **bare** model id (`composer-2.5`, `grok-4.5`),
not `PROVIDER/MODEL`.

### `pillbox secret add` flags

| Flag | Purpose |
|---|---|
| `--from-env VAR` | Read value from host env var instead of stdin. |
| `--if-not-exists` | Fail if the secret already exists in the chosen scope. |
| `--global` | Write to the global pillbox (default: resolved pillbox). |
| `--vault` | Mark as vaulted (stub-swap at injection time). |
| `--maps-to KNOWN` | Alias to a known name's vault config (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GITHUB_TOKEN`). |
| `--host H` `--header-scheme {x-api-key\|authorization-bearer}` `--prefix P` | Vault metadata for a custom name (all three required together). |

### Sessions — detach + reattach

A local libkrun `pillbox run --detach` session can be left running and
reconnected to later. The VM owns its credential/egress broker, so vaulted
detached runs are supported. Managed detached finalization is not implemented;
only libkrun sessions can be reattached.

| Action | How |
|---|---|
| Start in the background | `pillbox run --detach [--label TEXT]` — prints the new session id, agent keeps running. |
| Detach from an interactive run | `Ctrl-A D` from the local terminal. Sandbox keeps running; pillbox returns. |
| List | `pillbox session list` — id, attached/detached, agent, started_at, label. |
| Reattach | `pillbox session attach ID` (id or unique ≥4-char prefix). |
| Detach from another shell | `pillbox session detach ID` — SIGTERMs the local pillbox that's attached. Exits 0 if already detached. |
| Tear down | `pillbox session rm ID` — kills the sandbox and removes the local record. |

The detach hotkey is `Ctrl-A D` (matches GNU screen). `Ctrl-A Ctrl-A`
sends a literal Ctrl-A through to the sandbox PTY so readline's
beginning-of-line still works inside the agent.

Sessions are NOT inherited across pillboxes — they live in the
pillbox that started them. A project pillbox's `session list` shows
only its own sessions; the global pillbox's list shows global ones.

### Engine subcommands (Stratus)

Hidden from `pillbox --help`: Stratus calls these, users do not. They resolve no pillbox, are in
the `--no-default-features` build, and print one versioned JSON object with
`--json`.

| Command | What it does |
|---|---|
| `pillbox checkpoint pack --workspace DIR [--harness-state DIR] --harness NAME [--harness-session-id ID] [--transcript REL] --out FILE [--json]` | Write a deterministic session packet (`pillbox.session-packet/1`): `packet.json`, then `workspace/…` and `harness/…`. Credential files are never packed and are reported in `excluded`. Same trees, same digest. Prints `{version, format, digest, bytes, manifest, excluded}`. |
| `pillbox checkpoint unpack --packet FILE --expect sha256:HEX --workspace DIR [--harness-state DIR] [--allow-nonempty] [--json]` | Verify the digest, then every entry against the manifest, then unpack; nothing is written unless the packet verifies. Refuses traversal, escaping symlinks, unlisted entries and a non-empty target (unless `--allow-nonempty`). Prints `{version, format, digest, manifest}`. Exit 1 = refused packet, 2 = bad flags or non-empty target. |

The same subcommands ship alone as the `pillbox-packet` binary (`pillbox-packet pack|unpack`,
crate `crates/packet/`), for callers that build the packet without the rest of pillbox.

Layout, exclusions, limits and checks: [session-packet.md](../crates/packet/session-packet.md);
schema: [`crates/packet/session-packet-1.schema.json`](../crates/packet/session-packet-1.schema.json).

---

## Inheritance rules

| Resource | Read | Write |
|---|---|---|
| Secrets | project + global, project wins on conflict | resolved pillbox (or `--global`) |
| Env bundles | project + global, project wins on conflict | resolved pillbox (or `--global`) |
| Agent auth | global only | global only |
| Vault state | per-pillbox | per-pillbox |
| Sessions | per-pillbox (no inheritance) | resolved pillbox |

From a global pillbox, reads see only global. From a project pillbox,
reads merge global into project (project wins on overlap).

---

## Exit codes (depend on these)

| Code | Meaning | Examples |
|---|---|---|
| 0 | Success | — |
| 1 | Runtime error, recoverable | secret not found, login expired, agent exited non-zero |
| 2 | Usage error | bad flag, unknown subcommand, mutually-exclusive flags |
| 3 | Configuration error | corrupt secret store, `.env` parse failure, v0.5 layout detected |
| 4 | Resource not ready | Docker daemon down, runner image missing |

Stable across v0.6. Pillbox scripts can rely on these.

---

## Error message format

```
pillbox: <action> failed. <reason>.
  Next: <exact command to run>
```

Example:

```
pillbox: run failed. no stored credentials for `claude`.
  Next: pillbox auth login --agent claude
```

---

## JSON output schemas (`--json`)

All `--json` outputs include a `version` field. Add fields freely in
future releases; the version bumps on restructure. Pin against
`version: 1` for now.

```jsonc
// pillbox list --json
{
  "version": 1,
  "pillboxes": [
    { "name": "global", "scope": "global", "state_dir": "/Users/x/.pillbox/global" },
    { "name": "myapp",  "scope": "project",
      "key": "-Users-x-work-myapp",
      "source_dir": "/Users/x/work/myapp",
      "state_dir":  "/Users/x/.pillbox/projects/-Users-x-work-myapp",
      "agent": "claude",
      "created_at": "2026-05-19T17:30:00Z" }
  ]
}

// pillbox info --json
{
  "version": 1,
  "pillbox": { "name": "myapp", "scope": "project", ... },
  "from_pillbox_toml": true   // false when discovery fell back to global
}

// pillbox secret list --json
// `scope` = "global" or the project's display name. Project secrets that
// shadow a global one show as project-scoped.
{
  "version": 1,
  "pillbox": "myapp",
  "secrets": [
    { "name": "ANTHROPIC_API_KEY", "scope": "global",
      "vault": { "host": "api.anthropic.com", "scheme": "x-api-key" } },
    { "name": "OPENAI_API_KEY", "scope": "myapp" }
  ]
}

// pillbox secret show NAME --json
{
  "version": 1,
  "name": "ANTHROPIC_API_KEY",
  "value": "sk-ant-***",
  "revealed": false,
  "source": "global",
  "vault": { "host": "...", "scheme": "..." }
}

// pillbox env list --json
{
  "version": 1,
  "pillbox": "myapp",
  "bundles": [
    { "name": "prod",  "scope": "myapp",  "variable_count": 7 },
    { "name": "stage", "scope": "global", "variable_count": 5 }
  ]
}

// pillbox auth list --json
{
  "version": 1,
  "agents": [
    { "id": "claude", "home": "/Users/x/.pillbox/global/auth/claude", "authenticated": true }
  ]
}

// pillbox doctor --json
{
  "version": 1,
  "backend": "libkrun",          // the selected substrate; null when PILLBOX_BACKEND is refused
  "checks": [
    { "name": "home_resolvable", "ok": true, "detail": "/Users/x", "required": true },
    { "name": "data_dir_perms", "ok": true, "detail": "/Users/x/.pillbox mode 700", "required": true },
    { "name": "substrate", "ok": true, "detail": "libkrun", "required": true },
    { "name": "virtualization", "ok": true, "detail": "CPU virtualization available", "required": true },
    { "name": "runner_image", "ok": true, "detail": "pillbox:latest (...)", "required": false }
  ],
  "overall_ok": true
}

// pillbox snapshot list --json
{
  "version": 1,
  "pillbox": "myapp",
  "snapshots": [
    {
      "handle": "<64-char hex>",
      "short": "<first 8 chars>",
      "created_at": "2026-05-20T17:30:00Z",
      "tag": "v1",
      "message": "first cut",
      "git_anchor": "abc123...",
      "git_dirty": false,
      "parents": ["<64-char hex>", ...],   // lineage DAG edges; [] if none
      "bytes": 1024
    }
  ]
}

// pillbox snapshot show HANDLE --json  (also: pillbox push --json)
{
  "version": 1,
  "snapshot": { "handle": "...", "short": "...", "created_at": "...",
                "tag": null, "message": null,
                "git_anchor": null, "git_dirty": false, "parents": [], "bytes": 0 }
}

// pillbox bookmark list --json
{
  "version": 1,
  "pillbox": "myapp",
  "bookmarks": [
    { "name": "main", "snapshot": "<64-char hex>", "short": "<first 8>",
      "created_at": "2026-05-20T17:30:00Z",
      "updated_at": "2026-05-21T09:00:00Z" }
  ]
}

// pillbox bookmark show NAME --json
{
  "version": 1,
  "bookmark": { "name": "main", "snapshot": "<64-char hex>", "short": "<first 8>",
                "created_at": "...", "updated_at": "..." }
}

// pillbox vault status --json
{
  "version": 1,
  "ca_exists": true,
  "ca_dir": "/Users/x/.pillbox/projects/.../vault",
  "ca_cert_path": "/Users/x/.pillbox/projects/.../vault/pillbox-vault-ca.crt",
  "pillbox": "myapp"
}
```

```jsonc
// pillbox session info ID --json   (list and diagnose carry the same session shape)
{
  "version": 1,
  "session": {
    "id": "a1b2c3d4e5f6", "backend": "libkrun", "placement": "local",
    "agent_id": "opencode", "started_at": "2026-09-21T06:00:00Z",
    "status": "needs-input",           // running | needs-input | done | failed (derived from the §0 log)
    "result_snapshot": null, "expires_at": null, "attached_pid": null,
    // Typed facts in the Kubernetes condition shape — the field an
    // orchestrator branches on instead of parsing `status` or the prose.
    // `AwaitingInput` is the one a send→wait-idle driver waits on;
    // `Finished` is the one a one-shot run waits on; `ResultAvailable`
    // says whether `session pull` has a snapshot to rehydrate.
    "conditions": [
      { "type": "Ready",           "status": "True",  "reason": "AwaitingInput",
        "message": "the agent ended its turn; drive it with `pillbox session send a1b2c3d4e5f6 …`",
        "last_transition_time": "2026-09-21T06:01:12Z" },
      { "type": "AwaitingInput",   "status": "True",  "reason": "TurnEnded",
        "message": "…", "last_transition_time": "2026-09-21T06:01:12Z" },
      { "type": "Finished",        "status": "False", "reason": "InProgress",
        "message": "no host-visible terminal outcome yet" },
      { "type": "ResultAvailable", "status": "False", "reason": "NotPushed",
        "message": "no result snapshot on the record yet" }
    ],
    "execution": { "requested": { … }, "served_model": { … } }   // structured agents only
  }
}
```

`status` is `"True"` or `"False"`, never `"Unknown"`: a fact the host can't see
reads as its resting value (a detached session with no host-visible signal is
`Ready=True/Running`), per the deriver's honesty rule. `last_transition_time` is
the `at` of the event that produced the value and is omitted when the log has
none. Reasons per type: `Ready` → `Running` \| `AwaitingInput` \| `Completed` \|
`Failed`; `AwaitingInput` → `TurnEnded` \| `Busy` \| `Finished`; `Finished` →
`Completed` \| `Failed` \| `InProgress`; `ResultAvailable` → `SnapshotPushed` \|
`NotPushed`.

---

## Migrating from v0.5

v0.6 is a **hard reset**. No migration shim. If `~/.pillbox/` still has
the v0.5 layout (`data/`, `secrets/`, `env/`, or `vault/` at the top
level), pillbox refuses to run and points at the recovery:

```
mv ~/.pillbox ~/.pillbox.v0.5-backup
pillbox init
pillbox auth login --agent claude
# ... re-add secrets, env bundles, etc.
```

v0.5 command shapes that break in v0.6:

| v0.5 | v0.6 |
|---|---|
| `pillbox claude run` | `pillbox run --agent claude` (or just `pillbox run`) |
| `pillbox claude login` | `pillbox auth login --agent claude` |
| `pillbox secret add NAME` | `pillbox secret add NAME` (scoped to current pillbox) |
| `pillbox config` | `pillbox info` |
| pillbox.toml `with = [...]` `mount = [...]` `env_file = [...]` `env = "..."` | dropped — CLI-only in v0.6 |

---

## Anti-patterns

- Don't commit `~/.pillbox/` to git (plaintext secrets).
- Don't reach for `--global` reflexively — most secrets belong in the
  project pillbox where they can be `rm`'d cleanly when the project
  retires.
- Don't expect v0.5 state to migrate. Back up + re-add.
- Do use `pillbox doctor --json` as the first call in a fresh
  environment.

---

## Pillbox version this guide describes

Two version namespaces, on purpose:

- **Design milestone** — `v0.6` (pillbox-as-bundle reshape + workspace
  versioning + sessions, local-only), since extended by the libkrun pivot and
  the **§0 multiplayer** layer. The doc headings track this label.
- **Published crate / `pillbox version`** — `0.2.0` (git tags `v0.1.0`,
  `v0.2.0`). This is what `pillbox version` reports; it is *not* the milestone
  label, so don't expect them to match.

If a command shape here disagrees with your binary, trust `pillbox --help`.

## Sealed repository execution (SB-004; release gate pending)

The local execution/3 adapter is being validated. Its exact wire shape, lifecycle and evidence
format are documented in [bounded local repository execution](local-repository-execution.md).

```sh
pillbox execution snapshot --repository /path/to/repo --commit FULL_GIT_OID
pillbox execution execute --request request.json --repository /path/to/repo
pillbox execution status INVOCATION_ID
pillbox execution cancel INVOCATION_ID
pillbox execution verify-project --probe probe.json --repository /absolute/path/to/repo
```

Execute runs in the foreground; use another process for status/cancel. Matching retries return
the durable original invocation. A changed request conflicts and a lost owner never resamples.
Only the local microVM backend can execute; no backend fallback grants this capability.

`verify-project` is a separate operator probe. Its closed manifest binds a full committed Git
tree, expected complete snapshot digest, immutable verifier image, output ID, outer deadline,
and sealed Python verifier. It launches only the offline libkrun verifier VM and loads no Pillbox
project, session, or credentials; the existing immutable image cache is still used. Its JSON v1
`project_verifier_probe` record includes the complete canonical probe digest, outer deadline,
raw supervisor report, bounded final diagnostics, and parsed observation after VM teardown; it is
not an execution/3 receipt. A failed verifier returns exit 1 with a `fail` observation. Transport,
report, diagnostic, and teardown errors have no verdict. See [the probe contract](local-repository-execution.md#standalone-project-verifier-probe).

## Sealed local text execution

The `pillbox.text/1` request runs one tool-free Codex GPT-6 Luna turn under an
immutable local microVM profile. Its exact request, bounds, and evidence
contract are in [Codex execution](codex-execution.md).

```sh
pillbox text execute --request request.json
pillbox text status INVOCATION_ID
pillbox text cancel INVOCATION_ID
```

Execute is foreground. An identical retry returns the original durable state;
changed content conflicts, and an invocation interrupted by owner loss is never
sampled again under that ID. The CLI returns JSON v1 with an `execution`
record. A completed record contains bounded final text and exact Pillbox
SessionLog and blob references. No repository path or manifest is accepted.

`pillbox.text/2` is the harness-agnostic form of the same command. The request
names the agent (`agent.harness`, `agent.model`, `agent.reasoning_effort`), the
input and the limits, and nothing about how to run it: a request carrying a
harness version, runner image, model catalog, credential or egress host is
rejected, as is a malformed one (bad identity, input, output format or
limits), before any record exists. Pillbox resolves the runner image
(`$PILLBOX_RUNNER_IMAGE`, else `[runner].image`, else the default) and records
the harness version that image reports. A completed record carries `resolved` (`harness`,
`harness_version`, `adapter_revision`, `runner_image_id`, `requested_model`,
`served_model`). A failed record carries a closed `code` (`runtime_unavailable`,
`runtime_timeout`, `runtime_rejected`, `runtime_protocol_error`,
`internal_error`) and the `stage` that was running (`resolve`, `credentials`,
`image_prepare`, `guest_prepare`, `vmm_spawn`, `guest_rpc_ready`, `turn`,
`finalize`); the message stays in the session log, and `session_ref` is null
when no session log was written. `codex`, `claude_code`, `opencode`, `pi` and
`prime-agent` have text drivers. `codex` serves `gpt-6-luna` at `low`, `medium` or `high`
effort; another model or effort fails at `resolve` with `runtime_rejected`, and
a runner image that is not available locally with `runtime_unavailable`.

The `opencode` driver runs OpenCode 2 (`opencode serve`, the version the runner
image carries) in its own invocation-owned microVM, with no shares:

- `agent.model` is OpenCode's `provider/model`. The provider must be one Pillbox
  knows the API host of (`anthropic`, `deepseek`, `google`, `groq`, `mistral`,
  `moonshotai`, `moonshotai-cn`, `openai`, `opencode`, `opencode-go`,
  `openrouter`, `xai`, `zai`, `zai-coding-plan`, `zhipuai`,
  `zhipuai-coding-plan`); egress is that host plus `models.dev`, OpenCode's
  model catalog. Zen's `*-free` models are rejected at `resolve`, because the
  free tier refuses a session without tools.
- `agent.reasoning_effort` is sent as the model's variant. A model without that
  variant fails the turn; it is never dropped. Variant names differ per model,
  and some models have none, so those cannot run a text turn.
- The input, `output_format` and `limits` are held to the same bounds as Codex
  (`text/0` output only) before any VM work.
- Tools are denied by a `deny` rule for every action, in the server config and
  on the session, so OpenCode sends the model no tools. A tool call (in any
  session, a subagent's included), a permission request or a form still fails
  the turn (`runtime_protocol_error`
  at `turn`) and the VM is stopped.
- The key is the pillbox secret named after the variable OpenCode reads it
  from (`ZHIPU_API_KEY` for every z.ai/Zhipu provider, `OPENROUTER_API_KEY`,
  `ANTHROPIC_API_KEY`, ...; `pillbox secret add NAME`). Only that one key
  enters the VM, as that variable, in a fresh OpenCode home: the user's own
  OpenCode store holds every provider's credential and their history, so it is
  never copied. Without the secret the turn fails at `credentials` with
  `runtime_unavailable`.
- `resolved.harness_version` is what the server reports at `/api/info`.
  `served_model` is `null`: OpenCode does not surface the provider's model id.
- The answer is the text of the last assistant message, at most
  `max_final_text_bytes`; an empty or longer answer fails the turn.

For `pi` and `prime-agent`, `agent.model` is the harness's own `PROVIDER/MODEL`
(for example `zai/glm-5.3` or `anthropic/claude-sonnet-5`) and
`agent.reasoning_effort` is `low`, `medium` or `high` (pi's `--thinking`). The
provider must be `anthropic`, `openai`, `openrouter` or `zai`, and the model must
be in the catalog Pillbox embeds for that harness
(`src/execution/text-models-pi-1.0.2.json`,
`src/execution/text-models-prime-agent-0.9.8.json`, taken from the bundled
releases); anything else fails at `resolve` with `runtime_rejected`. The
credential is the provider's API key stored by `/login` in the agent's Pillbox
auth home (`pillbox auth login --agent pi` or `--agent prime-agent`). A missing
entry, an OAuth login, or a `!command` key fails at `credentials` with
`runtime_unavailable`. The guest gets a stub key; the VMM swaps in the real key
only on that provider's host, which is the guest's only egress. The turn runs
`--mode json` with the prompt on stdin and `--no-tools`, `--no-extensions`,
`--no-skills`, `--no-prompt-templates`, `--no-context-files` and `--offline`.
Any tool call in the stream, even one the harness refused, fails the turn with
`runtime_protocol_error` at `turn`, as does an empty, cut-off (`stopReason`
other than `stop`) or oversized answer. `harness_version` is the guest's
`--version` output and `served_model` is the provider's `responseModel`, or
`null`.

For `claude_code`, the final text limit is at most 32 KiB. Empty, oversized, incomplete or
tool-bearing Claude answers fail with `runtime_protocol_error` at `turn`;
answers are never padded or truncated.

Claude uses the existing vault subscription OAuth store (`claude` auth), a
private libkrun guest with no host workspace shares, and provider egress only
to `api.anthropic.com`. Built-in tools, MCP servers, hooks and skills are
disabled. Any native tool event or nonempty `permission_denials` fails the turn.
The adapter's conservative internal model catalog accepts `claude-opus-4-8`,
`claude-opus-4-7`, `claude-opus-4-6` and `claude-sonnet-4-6`, with `low`,
`medium` or `high` effort. Aliases and other selections are rejected at
`resolve` before reading credentials. The observed version comes from native
`system/init`; `served_model` comes from assistant API-message metadata, or is
null when absent. The init-selected model is never substituted for it.

A completed record, and a failed one whose turn already spent tokens, carries
`usage` when the harness reported any:

```json
"usage": {
  "cost_usd": 0.0123,
  "input_tokens": 12,
  "output_tokens": 340,
  "cache_read_tokens": 5000,
  "cache_write_tokens": 800
}
```

The object is closed. `cost_usd` is always present: the harness's own figure,
or `null` when it reports tokens but no cost. Pillbox never prices tokens. The
token counts are non-negative integers, each omitted when the harness did not
report it, and they do not overlap: `input_tokens` excludes cache reads and
writes, and reasoning tokens are inside `output_tokens`. A harness that reports
nothing gets no `usage` key, never zeros. A value that is not a number, is
negative or non-finite, or exceeds 10^10 tokens or $1,000,000 is dropped; when
nothing valid remains, `usage` is absent.

| field | codex (`thread/tokenUsage/updated`, `tokenUsage.total`) | claude_code (`result` line) | opencode (`session.usage.updated`) | pi, prime-agent (every assistant `message_end`, summed) |
|---|---|---|---|---|
| `cost_usd` | `null` (Codex reports no cost) | `total_cost_usd` (API-equivalent on a subscription, not a bill) | `cost` (OpenCode's catalog price for the tokens) | `usage.cost.total` (pi's figure from its model catalog; `null` if any response lacks it) |
| `input_tokens` | `inputTokens` − `cachedInputTokens` − `cacheWriteInputTokens` (dropped if negative) | `usage.input_tokens` | `tokens.input` | `usage.input` (pi already excludes cache reads and writes) |
| `output_tokens` | `outputTokens` | `usage.output_tokens` | `tokens.output` + `tokens.reasoning` | `usage.output` |
| `cache_read_tokens` | `cachedInputTokens` | `usage.cache_read_input_tokens` | `tokens.cache.read` | `usage.cacheRead` |
| `cache_write_tokens` | `cacheWriteInputTokens` | `usage.cache_creation_input_tokens` | `tokens.cache.write` | `usage.cacheWrite` |

Codex's newest `total` for the invocation's thread and turn is the turn's usage,
because a text invocation runs one turn on a fresh thread. The claude_code
column is parsed by `execution/usage.rs` from the terminal `result`, including
a result subsequently rejected for policy or output limits. OpenCode's latest
`session.usage.updated` is the session total, and the session is fresh, so it
is the turn's usage; without one, the `session.step.ended`/`.failed` figures are
summed. Pillbox sets the session title so OpenCode makes no separate
title-generation call. Both versions append the same
`usage` event (`{"turn_usage": …}`) to the text session log.

Both versions append a `text.stage.completed` event per stage to the session
log and emit `session.started` / `session.completed` / `session.failed`
lifecycle events, so `session log`, `events.jsonl` and OTel show where a turn
spent its time.

`grok_bot` is not a text/2 harness. Grok Bot is a hosted teammate on a
Cursor cloud computer, with no headless call that returns one tool-free final
text, so Pillbox does not register it. A request that names `grok_bot` fails
admission as an unknown harness. There is no usage mapping. A turn does not
return token counts or a cost a driver could pass to `usage`, so the key would
be absent. Account usage analytics show which model served a request, but that
is not a field on the turn, so `resolved.served_model` would be null. The
sources and the blockers are in [Grok Bot text driver](grok-bot-text-driver.md).
