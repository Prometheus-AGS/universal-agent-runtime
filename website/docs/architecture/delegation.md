---
sidebar_position: 7
title: Delegation and Graph Execution
description: The current built-in orchestrator graph and the limits of UAR delegation.
source_records:
  - openspec/specs/customer-documentation/spec.md
  - openspec/specs/multi-agent-orchestration/spec.md
current_authority: /docs/architecture/delegation
---

# Delegation and graph execution

## Boundary statement

Delegation gives an eligible child a distinct run ID. The trusted host checks the parent's authority to spawn the child and wait for its result. Every tool invocation remains subject to the effective policy.

## How the parent delivers a child's result

The default server graph for `orchestrator-agent` has three nodes. The router selects from the registered agents eligible under the parent’s policy. The second node starts the selected local child with its own run ID. The third delivers the child's attributed answer. Ordinary agents use the model-and-tool loop.

```mermaid
flowchart LR
    Parent[Parent run] --> Router[Choose eligible registered agent]
    Router --> Child[Execute child run]
    Child --> Delivery[Deliver saved answer]
    Delivery --> Terminal[Parent terminal event]
```

## Diagram in words

The parent enters the router, which chooses a registered agent permitted to handle the request. The selected child runs and returns its result to the delivery node. That node passes the saved answer to the parent, which emits its terminal event.

The host requires permission to spawn and wait, excludes orchestrators from the local roster, and pins the selected roster revision. These checks matter when an administrator changes an agent while the parent is choosing a delegate. To follow delegated work, keep the parent and child IDs and inspect both runs. A tool effect belongs to the invocation that made it. [Routing and child admission](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/runtime/graph/delegation.rs).

## The simple tool loop

For ordinary agents, the run manager streams a model response and accumulates
tool calls. Each iteration can execute allowed tools, append their results to
the conversation, and call the model again. Runtime steps make iteration
boundaries visible. The loop ends on a final response, error, budget or policy
outcome, cancellation, or another terminal condition.

“Simple” describes the topology, not the capability set. Skills, retrieval,
memory, approvals, and native or MCP tools can still participate.

## Graph-driven execution

`AgentGraph` owns named nodes, directed or conditional edges, and an entry node.
`GraphState` carries messages, a JSON data bag, and an iteration count. Each node
receives read-only run context containing the model driver, MCP registry,
configuration, optional persistence, and run/session identity, then returns
continue, finished, or error state.

The engine emits live step boundaries as it traverses the graph. A cancelled node can have a start with no finish. A terminal error or cancellation explains that incomplete step. The engine caps traversal at 1,000 iterations.

## Resume at delivery

Separating execution from delivery gives the host a precise recovery point. When the child's work is complete and the pending node is `deliver-answer`, the installed graph can consume the protected child result and deliver it without spawning that child again. An arbitrary custom graph does not acquire this recovery contract from having a node with the same name. [Installed graph definition](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f9/src/uar/runtime/graph/engine.rs).

For an operational example and the scope of the native case and control, see [Deliver a completed child's answer after a restart](../operations/runs.md#deliver-a-completed-childs-answer-after-a-restart).

## What is deferred

Arbitrary recursive child creation, a hierarchical delegation ledger and independent tenant budgets per child remain deferred. The registered-agent graph's delivery checkpoint covers a child that has completed its action. Abrupt process loss and concurrent recovery requests fall outside the qualified case.

## State and persistence

Graph state is in-process working state. A graph context can carry configured
persistence, and checkpoint nodes can use the persistence boundary, but the
engine does not make every intermediate data-bag value durable. The normalized
step trace is observable and bounded by the run event lifecycle.

See [State and events](./state-and-events) before treating a graph trace as a
durable audit log.

## Profile limits

The run manager and built-in graph are used by the server compositions and the
embedded runtime builder. The surrounding capabilities still differ:
`server-full` has the full governance and transport set, `minimal` has the
default server subset, and `embedded-mobile` depends on host-injected inference
and persistence with no server transport.

A graph result in one profile certifies neither another profile's model driver
nor its storage, policy, or transport boundary.

Return to [Runtime architecture](./intro) or continue to the product workflow
guides as they become the current authority for providers, agents, skills, and
knowledge.
