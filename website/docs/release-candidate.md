---
sidebar_position: 10
title: Evaluate UAR 1.4.0-rc.7
description: Check which artifact is running, understand checkpoint recovery, and interpret the Mac and Linux results.
---

# Evaluate UAR 1.4.0-rc.7

A graph has called a child tool and saved its result. The server restarts before it delivers the final answer. Repeating the call could duplicate a user-visible effect. Loading today's catalog settings could also change how the pending answer is formed. RC.7 stores the originating rules and the completed child result with the run so the replacement process can deliver the remaining answer.

## Identify the artifact

The previous published documentation was built from the RC.6 tag, `84840af1`. The December 2 GRAPH-06 run used `a160bc49`. It built native servers and identity providers on Intel macOS and Linux amd64. A native development build, a standalone installer and a container image have distinct identities. Use the release asset manifest or the registry's platform digest for the artifact you intend to install. [RC.6 release](https://github.com/Prometheus-AGS/universal-agent-runtime/releases/tag/v1.4.0-rc.6) · [RC.7 checkpoint qualification](https://github.com/Prometheus-AGS/universal-agent-runtime/pull/558)

After starting the server through your installation's normal service manager, query the instance itself. Set `UAR_BASE_URL` to the HTTP endpoint provided by your host.

```sh
curl -fsS "$UAR_BASE_URL/healthz"
curl -fsS "$UAR_BASE_URL/readyz"
curl -fsS "$UAR_BASE_URL/api/uar/version"
```

Compare the reported version and `git_commit` with the release manifest. An empty commit leaves source identity unconfirmed. For a container, record the platform and immutable image digest as well. Keep the previous configuration, artifact and database recovery point until you have tested the replacement. [Installation](./installation.md) · [Backup and restore](./backup-and-restore.md) · [Upgrade and rollback](./upgrade-guide.md)

## What a checkpoint preserves

The verified case starts with an owned graph using the `auto` context strategy. A child completes one tool effect. The graph persists its checkpoint with an answer still pending. After an orderly service restart, the catalog is edited to use a seven-message sliding window. The replacement process reopens the original checkpoint, emits one answer and finishes the stream with `agui.done`. The saved child receipt is the same before and after recovery.

When evaluating your own integration, keep the source run, continuation, child and checkpoint identifiers. Use a disposable effect you can count independently. Confirm one final answer on the continuation and one lifetime effect on the child. A successful health check or a new answer from a fresh conversation cannot establish either outcome. The offline control used both captured executions and rejected three altered histories on each platform: a duplicate effect, a missing delivery and a change to the originating rules.

## Choose the applicable recovery guarantee

Check the run type and persistence backend before promising restart recovery. The GRAPH-06 evidence covers an orderly restart of the checkpointed graph path. A full-harness process with an ephemeral session has a different recovery contract. Compare the supported interfaces and backend capabilities before rolling out this behavior to a team. [Recovery and shutdown](./operations/recovery-and-shutdown.md) · [Product support matrix](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/product-support-matrix.md)

## Use the changes since RC.6

| Operator or user goal | Where to start |
| --- | --- |
| Change the default provider while a standalone PostgreSQL runtime is serving conversations | Save a verified destination in the watched YAML, then check the Settings warning and send an inherited turn. [Configuration](./configuration.md#switch-a-configuration-owned-provider-on-local-postgresql) |
| Select a verified model for a single conversation | Open conversation configuration as the ordinary user. Save the route and verify the next reply. Clear the override when you want to inherit the default. [Chat](./product/chat.md) |
| Use a namespaced provider model or a text-only route | Verify the full provider model ID in Settings. A tools-denied turn can use a text-only route when it has no tools to offer. [Provider inference](./providers/inference.md) |
| Resume a graph and inspect its effects | Retain the run and checkpoint IDs. Inspect child receipts and the resumed answer through the same owner. [Delegation](./architecture/delegation.md) · [Run operations](./operations/runs.md) |
| Re-index a replacement document and inspect a claim | Follow ingestion status for the new source revision. Check which evidence is still available before relying on a saved answer. [Knowledge](./knowledge/overview.md) · [Retrieval](./rag/intro.md) |
| Operate external tools, governed skills or protocol peers | Inspect the approval and server generation for the intended call. After a lost acknowledgement, read its disposition before retrying. [MCP](./protocols/mcp.md) · [Tools](./tools/overview.md) · [Skills](./skills/overview.md) · [A2A](./protocols/a2a.md) |

The Intel standalone PostgreSQL package, the desktop sidecar and the Linux server images have separate feature selections. Check which package you are installing before following a database-specific procedure.

## Release scope and next steps

Use the release notes for the RC.6-to-RC.7 changes in routing, protocols, persistence and retrieval. Packaging and registry publication must bind to the release source on each supported platform. Broader recovery or final-release claims require their own evidence. Issue #524 remains deferred. For reproducing an earlier deployment, the archived guide retains the exact RC.4 image digest and recovery procedure. [RC.7 changes](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/docs/releases/v1.4.0-rc.7.md) · [Historical RC.4 guide](./release-candidate-rc4.md)
