---
sidebar_position: 5
title: Agent-to-Agent Protocol
description: A2A task, context, tenant, JSON-RPC, registry, and gRPC boundaries in server-full.
source_records:
  - docs/A2A_PROTOCOL.md
current_authority: /docs/protocols/a2a
---

# Agent-to-Agent Protocol

The [canonical A2A recovery row](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/product-support-matrix.md#execution-and-recovery-guarantees)
governs task identity, bounded replay/cursor gaps, cancellation and unknown
effects. Source wire-version labels and Agent Card fields do not certify every
optional feature or transport. Earlier independent-client results remain tied to
their original artifacts. Use the [RC3 pilot protocol checks](../release-candidate-rc4.md#run-tools-team-tasks-and-protocol-peers)
and the [finite final checklist](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/releases/v1.4.0-final.md).

## Boundary statement

**A2A peer input becomes a UAR task only inside the authenticated, tenant-aware
handler.** A peer-supplied task, context, or tenant-like string is not itself a
verified tenant identity or an authorization decision.

## Choose the wire interface

| Client | Discovery and transport | Operations |
|---|---|---|
| A2A 1.0 HTTP | `GET /.well-known/agent-card.json`, then `POST /a2a/v1/compiler` or `/a2a/v1/agents/{agent_id}` with `A2A-Version: 1.0` | `SendMessage`, `SendStreamingMessage`, `GetTask`, `ListTasks`, `CancelTask`, `SubscribeToTask` |
| Legacy HTTP | `GET /.well-known/agent.json`, then `POST /a2a/compiler` or `/a2a/agents/{agent_id}` | `message/send`, `tasks/get`, `tasks/cancel` |
| gRPC | Configured gRPC listener when the transport is enabled | Use the operations and types for the negotiated service version |

The 1.0 HTTP handler requires a verified principal and matching version. It accepts text parts and rejects unsupported push-notification operations. Registry discovery lives under `/a2a/registry`. [HTTP mounts](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/server.rs) and [1.0 wire contract](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/api/a2a/v1.rs).

## Follow a task across a disconnect

1. Send a text message with a stable message ID to the intended registered agent. Keep the returned task ID and context ID alongside the agent and verified owner.
2. Reconnect to the same agent with `GetTask`. For a live task, `SubscribeToTask` streams updates. For a terminal task, read the final state and artifacts with `GetTask`.
3. If you request cancellation, inspect the resulting task metadata. `cleanup_unconfirmed` means the host lacks confirmation that all affected work stopped. Preserve the task ID and reconcile the external effect before submitting a replacement.

The 1.0 service uses owner- and agent-scoped durable bindings with a supporting backend. It correlates each turn with a root invocation and checks retained source runs before returning their content. A submitted cancellation, a terminal task and confirmed cleanup answer three different questions. An in-memory-only host cannot supply the durable recovery path. Native GRAPH-06 qualification concerns local graph delivery. Independent A2A transport and peer qualification still require their own matching artifacts. [Task recovery and cancellation](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/api/a2a/thread_service.rs).

## Registry boundary

The A2A registry advertises known peer agents and skills. Registry discovery
does not authenticate a peer, authorize a task, or prove the remote agent is
healthy. Treat remote base URLs and advertised capabilities as operator-managed
metadata until an authenticated call succeeds.

## Compatibility limit

Current source is the present-tense authority where older narrative material
names a different A2A revision, route, or port. UAR implements the checked-in
types and transports; it does not claim every optional A2A operation, push
notification, or streaming behavior.

## Profile limits

The documented A2A transport is a `server-full` claim. The default `minimal`
profile does not enable `a2a-transport`, and `embedded-mobile` exposes no A2A
network listener. A custom additive build must be named and verified as its own
composition.

Next: [Tools and trusted-host execution](../tools/overview.md).
