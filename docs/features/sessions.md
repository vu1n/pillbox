---
id: sessions
paths:
  - "src/session.rs"
  - "src/commands/session/**"
  - "src/events/**"
  - "src/gateway.rs"
  - "src/contract.rs"
  - "cloudflare-spike/contract.schema.json"
  - "src/attach/**"
  - "src/cost.rs"
  - "proto/pillbox/v1/**"
entry:
  - "src/commands/session/mod.rs:dispatch"
  - "src/events/log.rs:SessionLog"
  - "src/gateway.rs"
tests:
  - "tests/session.rs:session_done_emits_completed_event"
  - "tests/session.rs:session_done_records_the_result_snapshot_on_its_terminal_event"
  - "tests/session.rs:a_pid_no_live_attach_holds_is_never_signalled"
  - "src/session.rs:the_attach_lease_has_one_holder_and_ends_with_it"
  - "src/commands/session/mod.rs:a_turn_ends_completed_when_the_agent_goes_idle_and_a_retry_reuses_it"
  - "src/commands/session/mod.rs:a_turn_not_delivered_fails_and_one_never_seen_to_end_is_interrupted"
  - "src/commands/session/mod.rs:a_turn_whose_delivery_logs_its_whole_end_completes"
  - "src/commands/session/mod.rs:a_turn_the_agent_stops_on_an_error_fails"
  - "src/events/status.rs:a_later_terminal_line_without_a_snapshot_keeps_the_recorded_one"
  - "src/events/log.rs:concurrent_appenders_get_unique_contiguous_seqs"
  - "tests/attach.rs:direct_socket_attach_carries_agent_output"
  - "src/contract.rs:contract_schema_is_current"
  - "cloudflare-spike/contract_codegen.test.mjs"
  - "src/events/capture.rs:a_fifo_or_device_capture_is_refused_without_blocking"
  - "src/events/opencode.rs:follow_reader_refuses_a_symlink_or_fifo_capture"
  - "src/events/opencode.rs:an_oversized_sse_line_or_frame_is_skipped_and_later_frames_drain"
  - "src/events/transcripts/tailer.rs:a_swapped_parent_directory_stops_the_best_effort_tail"
  - "src/events/transcripts/tailer.rs:an_operator_named_symlink_is_followed"
  - "src/session.rs:a_legacy_session_record_of_each_kind_loads_with_its_substrate_and_output_keys"
  - "src/sandbox/substrate.rs:a_substrate_of_an_unknown_kind_is_kept_verbatim"
---

# Session control, events and attachment

Users can inspect and drive sessions, replay attributed events, read artifacts/costs, and detach or attach to interactive execution. The local append log is the event authority. See [session log](../session-event-log.md), [attach transport](../attach-transport.md) and [commands](../commands.md).

## Sub-features

- Registry lookup, prefix resolution, status, completion, labels and expiry/pruning.
- Durable sequenced events, transcript adapters, blobs and read-side exporters.
- Input/send, local subscription/watch, PTY transport and detach/reattach.
- Turns: each turn of a session is a sealed invocation in `sessions/<id>/invocations/` (`session::turn`, the same `invocation::InvocationStore` text execution uses), retryable by `--invocation-id`.
- Typed in-process session calls (`turn`, `send`, `stream::wait_idle`, `workspace_of`, `score`, `rehydrate_result`) that the CLI handlers render; their `--json` output is one client, not the API.

## How to get to it (user POV)

`pillbox session list --json` locates an ID. `pillbox session info ID --json` inspects it; `pillbox session log ID` reads evidence and `pillbox session cost ID --json` reports measured usage. For a live server-agent session, `pillbox session send ID "next task"` drives the next turn and returns when it ends, printing the turn's id; pass `--invocation-id ID` to make a retry reuse that turn instead of sending again. PTY agents receive bytes as-is (no turn) and need a trailing newline/return to submit.

## Driving it with the repository harness

`cargo test --no-default-features --test session` exercises the CLI against planted local records and verifies completion events and prefix handling. `cargo test --no-default-features events::log::tests` verifies replay/recovery and concurrent sequence assignment. `cargo test --no-default-features --test attach direct_socket_attach_carries_agent_output -- --ignored` explicitly runs the ignored local PTY-host test and checks an output marker without a VM; use an idle machine because it is timing-sensitive. `cargo test --no-default-features --features contract-schema contract_schema_is_current` checks the committed JSON Schema against `src/contract.rs`; `node --test cloudflare-spike/contract_codegen.test.mjs` checks that `check:contract` catches a stale or hand-edited `contract.ts` without rewriting it.

## Gotchas

- A session record is written once, at launch, and never rewritten. Who is attached is the attach lease (`flock` on `sessions/<id>/attach.lock`, `session::attach_lease`/`attached_pid`), and a run's outcome and result snapshot are its terminal lifecycle event (`events::record_session_end`, read by `events::status::terminal_outcomes`). Records that still carry `attached_pid`/`result_snapshot` read the same: the pid is ignored, the snapshot is used when no terminal event names one.
- A turn is the §0 events after the log tail taken before its input is delivered (a managed delivery appends the whole turn, end included, before it returns), and it ends at the first that ends the agent's work: awaiting input (completed), stopped on an error (`AttentionRequired{ErrorStalled}`, failed `agent_error`), run finished or failed. Delivering it is not the end. A turn delivered but not seen to end (timeout, lost tailer) is `interrupted`, not failed: the agent may still be working, so a retry with the same `--invocation-id` reports it rather than sending again. The `session send` process owns the turn's claim; killing it marks the turn interrupted.

- The local registry/log is scoped to the selected pillbox; use the project directory or `--pillbox`.
- Local log/WS subscription does not imply a managed replay broker. Managed returned evidence is copied into the local log.
- Read-side replay and producer lifetime are separate concerns; a successful log read does not prove a detached producer is healthy.
- `src/contract.rs` is the only hand-written §0 contract. `cloudflare-spike/contract.schema.json` and `cloudflare-spike/src/contract.ts` are generated from it; a contract change regenerates both (`cloudflare-spike/contract-sync.md`), or `contract_schema_is_current` (needs `--features contract-schema`) and `npm run check:contract` fail.
- Every file a guest writes (opencode/codex event captures, structured-stdout captures, transcripts) is opened through `events::capture::open_guest_file` (no symlink follow, no FIFO block, regular files only) and read with `read_line_capped`; a line or SSE frame past `MAX_CAPTURE_LINE_BYTES` (the 8 MiB §0 record cap) is skipped with a warning, not buffered. dispatch/eval drain these in-process, so an unbounded read there would take down the orchestrator.
- `O_NOFOLLOW` guards only a path's last component, and the transcript `Tailer` re-opens its path on every pump, so a guest-discovered transcript is a `TranscriptSource::Guest` bound to the `(device, inode)` discovery saw: a pump that opens another file (a parent directory swapped for a symlink) stops the best-effort tail with a warning and fails the durable one. `session transcript FILE --follow` names an operator path, so it passes `TranscriptSource::Operator` and opens FILE as named, symlinks included.
- A session record stores what runs it once, as a typed `Substrate` in its `[substrate]` table (`src/sandbox/substrate.rs`); the `backend`, `placement` and `sandbox_id` output keys are derived from it, and nothing else stores or matches a backend name. A pre-substrate record migrates on read (`migrate_legacy`). A docker record, one whose handle doesn't decode, or one of a substrate kind this pillbox doesn't know loads as `Substrate::Retired`: listed and removable, never driven, and an unknown `[substrate]` table is written back verbatim.
