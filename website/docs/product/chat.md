---
sidebar_position: 1
title: Chat
description: Start conversations, select effective agent configuration, and observe governed runs in the first-party React application.
source_records:
  - frontend/src/pages/chat-page.tsx
  - frontend/src/features/chat/chat-thread-view.tsx
  - docs/product-surface-inventory.md
current_authority: /docs/product/chat
---

# Chat

## Boundary statement

**The Chat screen is a client for UAR execution, not the model runtime.** A
selected label proves what the UI requested. The effective run configuration
and returned runtime events prove what UAR resolved and executed.

The first-party React application mounts Chat at `/threads`. The screen owns
conversation selection, agent and session controls, message composition, run
status, and normalized output. Provider calls, tools, retrieval, memory, policy,
and authoritative server state remain behind UAR's governed boundary.

For lost responses and immediate reload, reconcile the original native turn
and read canonical session history before considering a new run. Retain ordered
assistant segments and media. The
[RC3 recovery procedure](../release-candidate-rc4.md#recover-chat-turns-and-a2ui-actions)
shows how to test for an extra POST, provider call, or effect.

## Start a conversation

1. Configure a provider and default model. Chat blocks with **No Model
   Configured** when UAR cannot resolve one.
2. Open `/threads` and select an existing thread or choose **New conversation**.
3. Select an agent or keep the default. Open session configuration to inspect or
   change the conversation-scoped model and resource choices.
4. Send a message. The client submits through UAR and renders the returned text,
   tool lifecycle, citations, status, and supported A2UI artifacts.
5. Inspect the effective configuration and run stream when the claim depends on
   a particular agent, model, skill, tool, or knowledge base.

Changing an agent or session setting affects a subsequent request; it does not
rewrite an in-flight or completed turn.

## Choose a model as an ordinary user

Open a conversation's session configuration and use the model picker. It reads `GET /v1/models` through the user's existing connection. A user can select an available model without access to provider administration. The picker includes available physical model entries and preserves the exact provider and model identifiers. Agent targets and unavailable entries are excluded. An empty catalog displays **No verified models are available**.

Choose the model and save the conversation override. Send a fresh message and inspect the saved selection, the effective route for that run and the reply in thread history. To return to the inherited model, clear the override, save and check the route on the following turn.

On the installed Intel backend `38445e46`, an ordinary user selected `local-openai-proxy/gpt-6.2-sol`. The saved model, effective conversation override and recorded destination agreed, and the new reply appeared in the same run's history. That receipt belongs to the installed backend and its served picker assets. [Provider inference and the no-tools case](../providers/inference.md#use-a-text-model-when-tool-execution-is-denied).

## State and reconnect behavior

Thread/message state can be retained in browser PGlite while server entities
remain authoritative. Unsent drafts are client-owned. Run streams may replay
events retained by the current process when a valid cursor is supplied; they do
not promise durable history after restart or eviction.

The responsive sidebar becomes an overlay on narrow viewports. Keyboard focus,
loading state, empty state, and route transitions remain part of the product UI
contract, not proof that a backend operation succeeded.

## Profile limits

- `server-full` packages this React screen and its REST/SSE services.
- `minimal` exposes relevant server paths but does not include the packaged UI
  as a profile claim.
- `embedded-mobile` supplies its own host presentation around transport-free
  runtime services; the React route does not transfer unchanged to that host.

Continue with [Create and run agents](/docs/agents/overview),
[Verify genuine inference](/docs/providers/inference), and
[Understand realtime state](/docs/operations/realtime).

