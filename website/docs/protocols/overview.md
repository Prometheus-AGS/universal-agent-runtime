---
sidebar_position: 1
title: Protocol Overview
description: How UAR adapters enter one runtime authority and emit profile-bounded outputs.
source_records:
  - docs/API_CHAT_COMPLETION.md
current_authority: /docs/protocols/overview
---

# Protocol overview

The [canonical interface recovery table](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/product-support-matrix.md#execution-and-recovery-guarantees)
separates durable admission from bounded event replay, checkpoint continuation
and external-effect settlement. Current whole-set/Linux amd64 container and
independently pinned counterpart qualification remain unverified; optional
features are partial unless individually recorded. The [final checklist](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/releases/v1.4.0-final.md)
consumes this contract without granting permission to run the closed gate.

## Boundary statement

**A protocol adapter changes a wire shape; it does not create a second runtime
authority.** Identity, effective configuration, provider/model routing, tool
governance, execution, and runtime-owned outcomes remain inside UAR.

```mermaid
flowchart LR
    HTTP[UAR, OpenAI, Anthropic HTTP] --> Adapter[Protocol adapters]
    Embedded[Embedded host calls] --> Services[Runtime services]
    Adapter --> Services
    Services --> Runtime[Run manager]
    MCP[MCP servers and tools] <--> Runtime
    A2A[A2A peers] <--> Runtime
    Runtime --> Events[Normalized events]
    Events --> SSE[OpenAI and AG-UI SSE]
    Events --> A2UI[A2UI state and artifacts]
    Events --> Host[Embedded host events]
```

## Diagram in words

UAR, OpenAI-compatible, and Anthropic-compatible HTTP requests enter adapters
before calling shared runtime services. A transport-free embedded host calls
those services directly. MCP connects external tools and context; A2A connects
peer agents. Both still pass through host-owned identity and execution
boundaries. Runtime execution emits normalized events that server adapters map
to SSE forms, A2UI state, or an embedded host callback.

## Choose an entrance

| Need | Entrance | Output | State ownership |
|---|---|---|---|
| UAR chat | `POST /api/chat/completion` | JSON or SSE | runtime session plus caller-carried session id |
| OpenAI-shaped chat | `POST /v1/chat/completions` | OpenAI JSON/chunks and documented UAR extensions | same runtime authority as UAR chat |
| Anthropic-shaped messages | `POST /v1/messages` | Anthropic message or event vocabulary | same provider/model router and runtime |
| Governed agent lifecycle | `/api/uar/runs` | resource responses and normalized run-event SSE | run manager, replay buffer, configured persistence |
| Tool/context federation | configured MCP servers and `/mcp/uar` | MCP messages and tool results | MCP registry plus trusted host |
| Agent Communication Protocol | Configured JSON-RPC path (default `/acp`) and its `/stream` endpoint | Session, run and caller-tool continuation | Verified owner, exact predecessor, durable tool batch |
| Peer-agent transport | A2A routes and optional gRPC | A2A tasks, messages, and artifacts | tenant-aware A2A stores |
| Declarative UI | A2UI run routes | validated surface state and actions | A2UI registry and realtime backbone |
| Embedded application | Rust in-process API | host callbacks and return values | embedding host plus shared runtime services |

## Return tool results to an ACP run

A client that owns a tool can execute it locally and return the results to UAR. Enable `acp.enabled` and use durable persistence for this workflow. An ACP session declaration normally lives in the process. A protected tool batch can restore the bound session when an owner returns with the exact result submission after a restart.

1. Send `sessions/create` with the client's tool declaration, or supply a run-specific declaration with `runs/create`. Keep the session ID and the returned `client_tools` envelope.
2. If UAR requests tools, complete the batch and append one tool-result message per call to the exact returned history. Preserve the tool-call IDs and order. Send `runs/submit_tool_results` with the same session and declarations.
3. Consume the projected events and final result. On the streaming path, caller-tool responses are buffered until durably completed, and the final `acp_result` carries the continuation envelope. An identical completed submission can replay its stored response. A previously claimed submission with an uncertain outcome stays unavailable.

This describes the candidate's Agent Communication Protocol adapter. Independent peer compatibility and interrupted side-effect recovery need their own receipts. [ACP adapter contract](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/api/acp/mod.rs).

## Authority and compatibility

Compatibility applies to the implemented adapter, fields, and event forms. It
does not assert every upstream extension or transport is present. Provider
selection remains `provider/model` routing even when the client wire shape is
OpenAI- or Anthropic-compatible.

Resource APIs and live events have different authority. A database-backed
resource can be reloaded after a process restart. A live event explains a
transition but is not automatically durable history. Each protocol guide names
its replay and retention boundary.

## Profile limits

`minimal` and `server-full` contain the HTTP/SSE surface. `server-full` adds the
A2A transport and broader release feature set. `embedded-mobile` is
transport-free: the host supplies persistence and inference and consumes
in-process events. Evidence from one entrance or profile applies only to that
entrance and profile.

Next: [HTTP compatibility](./http-compatibility.md).
