---
sidebar_position: 2
title: Inspect and Cancel Runs
description: Follow a run stream, inspect its trace, and cancel owned work.
source_records:
  - openspec/specs/runtime-event-replay-entity-sync/spec.md
  - docs/product-surface-inventory.md
current_authority: /docs/operations/runs
---

# Inspect and Cancel Runs

A run is the server-owned execution of an agent artifact and input. UAR assigns the run ID, emits normalized lifecycle events, and checks the authenticated user before stream, approval, checkpoint, resume, or cancel operations.

:::warning Boundary statement
The live stream, the server’s retained event archive and the browser’s PGlite store have different lifetimes. Check the event snapshot’s `retention` and `gapReason` before using it to explain what a run did.
:::

## Packaged UI workflow

Start a run from the chat surface. The response stream carries the server-assigned run ID; the chat Stop action calls the server cancel endpoint. Open `/admin/runs` to select a run and inspect its messages, reasoning, tools, state changes, artifacts, checkpoints, and related conversation. Pending approval is resolved from the chat dialog or `/admin/approvals`.

The Runs page is primarily an inspection surface. Cancellation is initiated by the active chat Stop control or the API described below; do not infer a cancellation control from the run list alone.

## API workflow

| Method | Endpoint | Purpose |
|---|---|---|
| `POST` | `/api/uar/runs` | Create a run and receive `run_id` plus `stream_url` |
| `GET` | `/api/uar/runs/{run_id}/stream` | Subscribe and replay retained events after an optional cursor |
| `GET` | `/api/uar/runs/{run_id}/events?after=0` | Read an owner-scoped snapshot and cursor |
| `POST` | `/api/uar/runs/{run_id}/resume/{checkpoint_id}` | Request continuation from a specific protected checkpoint |
| `POST` | `/api/uar/runs/{run_id}/cancel` | Cancel an owned in-flight run |
| `POST` | `/api/uar/sessions/{session_id}/cancel` | Cancel the active run projected through a session |
| `POST` | `/api/uar/runs/{run_id}/approval` | Resolve the packaged UI approval channel |
| `GET` | `/api/uar/runs/{run_id}/checkpoints` | List checkpoints when persistence is configured |
| `POST` | `/api/uar/runs/{run_id}/resume` | Resume through the supported checkpoint path |

Run cancellation is idempotent for an owned known run: the body reports whether live work was cancelled. An unknown or other-user run is not exposed as cancellable. The stream supports `last_event_id` and the `Last-Event-ID` header; `stream_mode=agui_spec` also emits an AG-UI replay snapshot.

## Deliver a completed child's answer after a restart

A graph can stop after a child has finished a tool action and before the parent delivers its answer. Starting the original task again could repeat the action. A protected checkpoint records the pending delivery, the original execution rules and the evidence for the completed child.

1. Through the same owner context, read `GET /api/uar/runs/{run_id}/checkpoints`. Inspect `execution_restorable` and `unavailable_reason`. Keep the source run and checkpoint IDs together.
2. After a graceful restart with the same persistent store, send an empty JSON object to `POST /api/uar/runs/{run_id}/resume/{checkpoint_id}` for the checkpoint you selected. The server restores saved history and checks current authority. A request that supplies replacement history is rejected.
3. Follow the returned `stream_url` for the **new** `run_id`. Match `resumed_from_run_id` and `checkpoint_id` to the source. In a delivery-only continuation, inspect one delivery start, one finish, the expected answer and one terminal outcome. Correlate the original child receipt with the external tool's effect count if you need to establish that the action happened once.
4. If the server reports `checkpoint_predecessor_uncertain`, preserve the checkpoint and reconcile the prior effect with its owner. The resume response field `continuation_admitted` describes approval recovery. For a checkpoint without an approval, it can be false even when the delivery run succeeds.

**Observed scope.** The GRAPH-06 native captures each showed a budget stop, one graceful restart and a change to the catalog's context rule. The macOS and Linux continuations used the original rule and delivered the answer once. The paired control detected a repeated effect, omitted delivery and a substituted rule. The original qualification identifies the runtime inventory by SHA-256 `7315234249b4466f51abec895e4b4d730ed05143e8fccd3fb05b3bdca7f6f826`. Abrupt power loss, simultaneous resume requests and installation of a distributed package are separate, unexercised cases in that qualification. [Native case and control review](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/.kbd-orchestrator/phases/runtime-harness-gap-closure/handoffs/graph-06/evidence/independent-review.md).

## Terminal outcome

The terminal event tells the client whether a run completed, failed, or was cancelled. Cancellation propagates through the run token and emits a cancelled terminal event when the runtime observes it. Repeated cancellation must not create a second terminal outcome.

Disconnecting the last stream subscriber starts a short guard path that can cancel the run when no subscriber returns. Explicit cancel remains the clearest operator intent.

## Pending approval

A pending approval parks a tool call inside the run. Approving resumes that call; rejecting, timeout, channel close, or run cancellation prevents execution. See [Resolve Tool Approvals](/docs/governance/approvals) for the exact policy order.

## State ownership and durability

The server run manager owns live subscriptions. With a supported persistence backend, the server can also serve retained terminal history from a `durable-archive`. Read `GET /api/uar/runs/{run_id}/events?after=0`, save `cursor`, and pass it as `after` for the next page. A non-null `gapReason` tells the consumer that the cursor or available history cannot provide continuity. An incomplete graph archive cannot establish delivery; the read path checks the terminal cursor. A knowledge or tool-outcome refusal can also limit the public history. Browser PGlite holds a local rendering copy. [Event snapshot and archive checks](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/api/run_events.rs).

## Profile limits

The HTTP run API is available in `server-full` and `minimal`. The packaged Runs, chat, and approval surfaces are `server-full`. `embedded-mobile` must map host lifecycle and persistence onto its own run surface. Cross-process inspection depends on the server retaining a complete, authorized archive. A browser’s local rows belong to that browser.

See [Runtime Console](/docs/operations/runtime-console) for the broader projection and [Realtime State](/docs/operations/realtime) for the two streaming boundaries.
