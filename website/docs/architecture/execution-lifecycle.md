---
sidebar_position: 3
title: Execution Lifecycle
description: The path from an incoming request to a terminal runtime event.
source_records:
  - openspec/specs/customer-documentation/spec.md
current_authority: /docs/architecture/execution-lifecycle
---

# Execution lifecycle

## Boundary statement

**A request becomes a run only after the runtime resolves its execution
context.** A turn is a caller-visible conversational interaction; current UAR
does not claim a separate typed `TurnId`. A step is observable progress inside
the run, not authority to bypass the host.

## Lifecycle map

```mermaid
stateDiagram-v2
    [*] --> Request
    Request --> Context: adapt protocol and resolve configuration
    Context --> Run: create run and emit RunStart
    Run --> Graph: orchestrator-agent with graph
    Run --> ToolLoop: other agents
    Graph --> Step: execute routed node
    ToolLoop --> Step: model or tool iteration
    Step --> Approval: tool needs approval
    Approval --> Step: approved
    Approval --> Cancelled: rejected or cancelled
    Step --> Run: more work
    Run --> Done: normal completion
    Run --> Error: execution failure
    Run --> Cancelled: explicit cancel, disconnect, or shutdown
    Done --> [*]
    Error --> [*]
    Cancelled --> [*]
```

## Diagram in words

An adapter turns an incoming request into UAR messages and configuration input.
The runtime resolves the effective agent, model route, session context, and
policy before creating a run. `RunStart` begins the observable lifecycle. The
built-in `orchestrator-agent` takes the graph branch; other agents use the
simple model-and-tool loop. Each node or loop iteration can emit step, content,
tool, memory, skill, artifact, and policy events. Approval can pause a tool call.
The run ends with normal completion, an error, or cancellation—never with an
unlabelled disappearance.

## Request and turn

Server requests arrive through HTTP adapters; embedded callers invoke runtime
services directly. Both forms provide messages and may provide session history.
In the public product vocabulary, one caller interaction is a turn. The current
wire model identifies the run and session; planned typed turn and round IDs are
not yet a delivered contract.

Before execution, UAR resolves effective configuration. Agent, conversation,
turn-level inputs, provider defaults, attached knowledge, selected skills, and
policy settings can influence the run. For a follow-up that includes a tool result or an image, the history reducer preserves each tool-call group with its ordered replies and retains multipart messages. In governed history it can reduce eligible plain dialogue within the declared strategy. If protected records exceed an eligible destination's input allowance, the reducer reports `protected_history_overflow`. Supplying a shorter copy of a tool result changes the conversation. [History reduction](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/runtime/context/reduce.rs).

## Diagnose a route or an interrupted turn

Start with the model selection the caller actually supplied. An explicit registered target and an inherited route have different fallback rules. The router evaluates the eligible destination against the prepared request, including retained images, tool definitions and output allowance. A configured task classifier can distinguish coding, agentic, context and general requests to inform ranking. It receives the task input with an empty tool list. A class supplies a ranking signal within the eligible set. [Classifier and routing policy](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/llm/task_classifier.rs).

For an unexpected fallback, compare the chosen provider/model, attempted sends, exclusion reason and terminal status for the same run. Distinguish an opening failure from interruption after answer content or a tool proposal has become visible. Reissuing the latter request can duplicate the answer or an effect. Use the retained run and inspect its terminal outcome before starting new work. The [routing scenarios](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/scripts/behaviors/features/routing-exact-choice.feature) describe the candidate's intended behavior. The [GRAPH-06 receipt](../operations/runs.md#deliver-a-completed-childs-answer-after-a-restart) measures checkpointed graph delivery only.

## Run startup

The run manager registers cancellation and event state, then starts asynchronous
execution. `RunStart` names the run and selected agent. State patches can expose
the run's running status, while memory-recall or skill-activation events explain
context added before or during inference.

Creating a run does not mean an external action has happened. It means UAR has
accepted execution responsibility and opened an observable lifecycle.

## Step and tool call

`RuntimeStep` carries a monotonic per-run step number with `started` or
`finished`. In graph execution, the engine emits these events as nodes execute. In the simple tool loop, steps bound orchestrator iterations.

A model may stream text or produce a tool call. The host resolves the tool,
evaluates governance and risk, and then either denies, requests approval, or
executes it. A tool call has its own start, optional delta, and end events. The
tool call lifecycle sits inside the run lifecycle.

## Terminal event

UAR distinguishes three terminal classes:

- `RunDone` or `RunDoneWithUsage` means the runtime completed normally. The
  latter can carry reported token usage, model, and estimated cost.
- `Error` means execution failed. Error events do not become normal completion
  merely because a client can render their message.
- `Cancelled` means an explicit cancel, loss of the last relevant subscriber,
  graph cancellation, or server shutdown ended the run.

Clients should treat the terminal event—not the last text delta—as the lifecycle
boundary.

## Profile limits

`minimal` and `server-full` expose the server request and SSE lifecycle.
`server-full` adds the broader governance, A2A, telemetry, local-model, and admin
composition. `embedded-mobile` uses the same run manager and normalized events
in process, but it has no built-in HTTP/SSE transport; the host decides how to
present and retain them.

Lifecycle evidence remains profile-specific. An embedded run proves direct
library execution, not server streaming. A server SSE run proves the configured
server path, not a mobile host's persistence or offline behavior.

Next: [State and events](./state-and-events).
