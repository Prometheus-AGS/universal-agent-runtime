---
sidebar_position: 13
title: Upgrade and Rollback
description: Upgrade UAR with verified artifacts, cold backups, functional checks, and an explicit rollback boundary.
source_records:
  - docs/compatibility-policy.md
  - docs/DEPLOYMENT.md
current_authority: /docs/upgrade-guide
---

# Upgrade and rollback

## Boundary statement

**An upgrade is complete only when the target artifact and migrated state pass
representative functional verification, and rollback is possible only within
the release's declared data compatibility boundary.** A build or liveness check
does not prove either condition.

## Support boundary

The current security policy supports the `1.0.x` line. Stable 1.x HTTP routes,
event profiles, configuration keys, release artifact names, and supported
persistent data remain compatible except where a documented security fix must
reject unsafe prior behavior. Preview and Experimental surfaces can change in a
minor release.

Read the target release notes, security notes, compatibility policy, and any
explicit migration before touching the running deployment.

## Backup prerequisite

Before upgrading:

1. record the current immutable artifact digest and effective configuration;
2. stop writes or establish the provider-specific consistent snapshot boundary;
3. back up application persistence, memory when enabled, uploads, policies, and
   operator configuration;
4. restore that backup into an isolated location;
5. perform functional read-back of representative agents, skills, sessions,
   knowledge, and settings.

Archive creation alone is not restore evidence. Follow
[Recovery and shutdown](./operations/recovery-and-shutdown.md).

## Immutable version selection

Verify the target release manifest and checksums, then pin the archive or image
digest. Record both old and new identities in the change record. Do not upgrade
from `main`, a floating tag, or an unverified locally named image.

## Configuration and data compatibility

Compare the target examples and generated configuration schema with the
effective current configuration. Pay particular attention to:

- authentication issuer, audience, JWKS/secret, and tenant behavior;
- persistence provider, URL, credentials, and feature composition;
- embedding model and vector dimension;
- provider/model names and credential resolution;
- enabled native/MCP tools, Cedar policies, and approval behavior;
- retention, backup, and shutdown deadlines.

Keep the persistence provider and location stable unless the release supplies a
tested migration. Never start an older binary against data changed by a newer
engine unless the release explicitly declares backward readability.

## Upgrade from 1.4.0-rc.6 to RC.7

RC.7 adds storage for resuming a checkpointed run. A protected checkpoint
binds the captured state to its owner, source run and runtime instance. A
durable claim records which continuation owns the right to resume that source
run. This matters after a restart, when two executors could otherwise act on
the same work. An older checkpoint missing the protected history cannot supply
that evidence retroactively.

| Deployment | What happens on startup |
|---|---|
| PostgreSQL | The provider runs its embedded SQLx migrations. Migration `20261125000000_protected_checkpoints.sql` creates tables for runtime epochs, protected envelopes, continuation claims and supervisor challenges. The unique owner/source-run claim and its checkpoint references are enforced in the database. |
| SurrealDB | The provider initializes checkpoint, epoch, claim and claim-history tables in its configured database. Its run-history and A2A schema updates add optional fields used to coordinate terminal events, admitted runs and continuation claims. File-backed SurrealKV qualifies as local durable storage. Remote SurrealDB requires the trusted host's existing durability attestation for durable work. |

Take a consistent backup before the first RC.7 start. On an isolated restored
copy, open a known RC.6 run as the same owner and verify its history. For a new
RC.7 run that produced a protected checkpoint, inspect
`GET /api/uar/runs/{run_id}/checkpoints`, including `execution_restorable` and
any `unavailable_reason`. Listing a checkpoint and successfully resuming
it are separate observations. See [Inspect runs](./operations/runs.md) for
the continuation workflow. Preserve the original backup if you need to
redeploy RC.6. Creating the new records supplies no downgrade procedure for
work accepted after cutover.
[PostgreSQL migration](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/migrations/20261125000000_protected_checkpoints.sql) · [SurrealDB initialization](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/src/uar/persistence/providers/surreal_host.rs)

## Historical RC3 embedded SurrealKV upgrade

Current deployments use SurrealDB 4.0. The procedure below describes the
earlier RC3 migration qualification.

Treat embedded SurrealDB 3.3.0 to 4.0.0 as a storage-engine change. Freeze
writes, stop every store owner, and retain the verified original snapshot. Use
the matching migration runner to convert a separate destination. Ordinary
startup does not opt into conversion. Inventory all enabled embedded stores,
including a distinct memory path. Check read-back, owner isolation, representative
writes and clean reopen before cutover. Roll back into a separate restore from
the verified 3.3 snapshot, and account for accepted writes on the candidate first.

Follow the [embedded upgrade runbook](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/v1.4.0-rc.4/docs/operations/embedded-surrealdb-4-upgrade.md)
for eligibility and command details. Start with a fresh volume for a first
[RC4 evaluation](./release-candidate-rc4.md).

## Apply the upgrade

For containers, replace the image with the verified digest and use the
deployment mechanism's documented drain/restart behavior. For source installs,
check out the verified tag, initialize submodules, build from locked
dependencies, and replace the binary through the process manager. Do not
combine an application upgrade with an unrelated datastore, model, policy, or
network migration.

## Functional verification

After startup, check in increasing depth:

1. `/healthz` returns liveness;
2. `/readyz` reports configured dependencies ready;
3. authenticated reads find pre-upgrade resources;
4. one reversible write survives reload/restart;
5. provider routing reaches the intended real model and returns genuine
   inference;
6. a representative skill, knowledge, agent, tool-policy, and realtime path
   behaves as the release requires.

Report each profile and platform separately. A successful documentation build,
binary build, probe, or synthetic response is not this functional evidence.

## Rollback

If the target fails its gate, stop writes and redeploy the prior verified
artifact. Restore the pre-upgrade data when the failed attempt changed state in
a way the prior version cannot read. Reapply the recorded prior configuration
and repeat the same functional checks.

If the release declares an irreversible migration and no tested inverse or
restore is available, rollback is blocked. Do not improvise a data conversion
against production state.

## Profile limits

Server upgrade evidence is separate for `server-full` and `minimal`.
`embedded-mobile` upgrades belong to each host application and platform package
and must cover the supplied persistence and inference adapters. No server,
iOS, Android, or desktop result transfers to another profile or platform.

Next: [Troubleshooting](./troubleshooting.md).
