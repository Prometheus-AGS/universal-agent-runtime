<p align="center">
  <img src="website/static/img/brand/uar-wordmark-dark.svg" alt="Universal Agent Runtime" width="440" />
</p>

<p align="center"><strong>Governed execution. Typed protocols. One runtime boundary.</strong></p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-FF6A3D" /></a>
  <img alt="Version: 1.4.0-rc.7" src="https://img.shields.io/badge/version-1.4.0--rc.7-141C26" />
  <a href="https://prometheus-ags.github.io/universal-agent-runtime/"><img alt="Documentation portal" src="https://img.shields.io/badge/docs-portal-2563EB" /></a>
</p>

# Universal Agent Runtime

Universal Agent Runtime (UAR) is a Rust/Axum runtime for governed agent execution, model routing, typed streaming, tools, retrieval, and declarative agent UI. Its first-party operator interface is React 19 + TypeScript.

The Rust product version is **1.4.0-rc.7**. SDK, package, and schema versions are independent. The signed RC4 prerelease covers the selected Linux amd64 container APIs behind a trusted host or gateway. The 1.4.0 GA release and broader platform qualification are outside this release decision. The distributed server/sidecar product is the `server-full` bundle; it includes the React application, document intelligence, governance, telemetry, and supported protocol surfaces. The dependency-light `minimal` bundle remains a Stable headless profile, not the packaged customer distribution. See the [product support matrix](docs/product-support-matrix.md) before making deployment commitments.

The [GitHub Pages documentation portal](https://prometheus-ags.github.io/universal-agent-runtime/) covers installation, architecture, SDKs, skills, deployment, and security; begin with the [introduction](https://prometheus-ags.github.io/universal-agent-runtime/docs/intro). Its live routes are verified by the final documentation publication change.

RC.7 adds checkpointed delivery under the rules a run started with. After an orderly restart, a graph can finish its pending answer while preserving a completed child tool call. RC.7 also lets an ordinary user choose a verified conversation model, keeps text-only chat available when tools are denied, and surfaces rejected runtime configuration edits in Settings. [RC.7 release notes](docs/releases/v1.4.0-rc.7.md) · [Evaluation guide](website/docs/release-candidate.md)

## Run the qualified RC4 container

RC4 qualifies the Linux amd64 UAR APIs behind a trusted host or gateway. Follow the configuration and recovery procedures in the [operator guide](docs/releases/v1.4.0-rc.3.md). See the [signed RC4 release](https://github.com/Prometheus-AGS/universal-agent-runtime/releases/tag/v1.4.0-rc.4) for the exact test scope, image and downloadable evidence.

```bash
docker pull --platform linux/amd64 ghcr.io/prometheus-ags/universal-agent-runtime@sha256:0b6d94d6a776d7de8abd00085856c68dddd12e12251750f1aab8e1f1dc79780e
```

The guide covers [pilot setup](docs/releases/v1.4.0-rc.3.md#pilot-quick-start), [SurrealKV upgrade and compatibility](docs/releases/v1.4.0-rc.3.md#compatibility-and-upgrade), [feature verification](docs/releases/v1.4.0-rc.3.md#runtime-changes-and-how-to-verify-them), and [rollback](docs/releases/v1.4.0-rc.3.md#troubleshooting-and-rollback).

## What is supported

- OpenAI-compatible, Anthropic, and embeddings evidence is specific to the observed configuration and artifact. Controlled image delivery proves transport. Real-model visual understanding requires its own evidence.
- The compiled provider catalog is discovery metadata, not proof of execution certification.
- Catalog filtering is metadata. Actual constrained primary/retry/fallback/graph dispatch is being qualified under #464; route-query success is advisory. Adaptive learned routing is Experimental.
- MCP-discovered and native tools share schema validation, Cedar policy, approval, hard-deny, and audit controls. Native WASM tools are Preview and opt-in.
- Web is Stable. Desktop/Tauri and native WASM are Preview. Mobile is Experimental. Browser-side arbitrary WASM execution is unsupported.

The machine-readable source of truth is [docs/product-support-matrix.json](docs/product-support-matrix.json).

## Architecture

UAR is a single Rust/Axum process that owns inference routing, agent
execution, governance, retrieval, and event distribution, with a strictly
layered React 19 frontend. The frontend never talks to providers, tools,
or storage directly — everything crosses one governed REST/SSE boundary
on port 1906.

```mermaid
flowchart TB
    subgraph Browser["Frontend (React 19 + TypeScript, strict layering)"]
        C[Components<br/><i>render only</i>] --> H[Hooks / view models]
        H --> S[Zustand stores / entity graph]
        S --> SV[Typed services<br/><i>fetch + SSE, only stores import these</i>]
        PG[(PGlite<br/>local thread/message cache)]
        S <--> PG
    end

    SV -->|REST + SSE :1906| API[Axum API layer]

    subgraph Runtime["UAR runtime (Rust, server-full bundle)"]
        API --> RM[Run manager / orchestrator<br/><i>per-run broadcast channels</i>]
        API --> GOV[Cedar governance engine<br/><i>hot-reloaded PolicySet; Deny is final</i>]
        RM --> LLM[liter-llm<br/><i>unified provider/model addressing,<br/>capability routing</i>]
        RM --> TOOLS[Tool execution<br/><i>MCP + native, schema-validated,<br/>policy-gated, audited</i>]
        RM --> RAG[RAG pipeline<br/><i>hybrid RRF + lexical verification,<br/>citation stream, 5 embedding backends</i>]
        RM --> MEM[Memory / knowledge bases<br/><i>tenant-isolated</i>]
        GOV -.->|allow / deny| TOOLS
        GOV -.->|allow / deny| RM
    end

    RAG --> DB[(SurrealDB<br/><i>authoritative store</i>)]
    MEM --> DB
    RM --> DB
```

The browser consumes normalized runtime events. **AG-UI is the event
transport vocabulary**; **A2UI is the validated declarative rendering
contract**. A2UI artifacts map to an approved component catalog and never
execute model-provided HTML or JavaScript.

### Protocol surfaces

```mermaid
flowchart LR
    subgraph Peers["External peers"]
        OAI[OpenAI-compatible clients]
        A2AP[A2A agents]
        MCPS[MCP servers / tools]
    end

    subgraph UAR["UAR protocol boundary"]
        COMPAT["/v1 OpenAI-compatible API"]
        A2A[A2A endpoint]
        MCP[MCP client + governed tool bridge]
        AGUI[AG-UI event stream<br/><i>SSE, normalized run events</i>]
        A2UI[A2UI surfaces<br/><i>validated declarative UI</i>]
    end

    subgraph Renderers["A2UI renderers (semantic-conformance tested)"]
        R1[React — first-party product UI]
        R2[Lit]
        R3[Svelte]
    end

    OAI --> COMPAT
    A2AP <--> A2A
    MCPS <--> MCP
    AGUI --> R1
    A2UI --> R1
    A2UI --> R2
    A2UI --> R3
```

The A2UI catalog is certified per profile: 9 protocol components
(`Text`, `Button`, `TextField`, `CheckBox`, `ChoicePicker`, `Row`,
`Column`, `Card`, `Divider`) under `urn:uar:a2ui:catalog:1`, plus 7 UAR
entity extension components under `urn:uar:a2ui:catalog:1+entities`.
Unknown component types fail closed. All three renderers are built on the
same vendored `@a2ui/web_core` state model and share a semantic
conformance fixture asserting equivalent roles, accessible names, states,
and text across frameworks.

### Run lifecycle and live UI updates

```mermaid
sequenceDiagram
    participant Client as Client (any A2UI renderer)
    participant API as Axum API
    participant RM as Run manager
    participant Cedar as Cedar governance
    participant LLM as liter-llm provider

    Client->>API: POST /api/uar/runs (create)
    API->>RM: register run (broadcast channel)
    Client->>API: GET run SSE stream
    API-->>Client: normalized AG-UI events

    RM->>Cedar: authorize tool / action
    Cedar-->>RM: Allow (Deny is not overridable)
    RM->>LLM: routed completion (capability match)
    LLM-->>RM: stream chunks
    RM-->>Client: TextDelta / ToolStart / ToolEnd / Citation events

    Note over RM,Client: A2UI surface changes travel as<br/>StatePatch events; late-joining clients<br/>catch up via GET .../a2ui/surface-replay
```

SurrealDB is authoritative in the Stable default server bundle. PGlite is
a local browser/desktop cache for threads and messages. Versioned server
events reconcile the reactive entity graph; server entity versions win
conflicts while unsent drafts remain client-owned.

### Local verification

Routine development checks run locally before a change is committed. GitHub
Actions are reserved for deployment execution and deployment validation. The
repository's tiered verification rules keep fast checks close to each edit and
defer the full integration profile until phase completion.

RC5 targets AG-UI 1.0 on the dedicated agent API and A2UI 1.0 for the existing
UAR renderer and governed actions. Its dependency line is Prometheus Entity
Management 5.0.0. Existing A2UI v0.9 and v0.9.1 history remains readable.
See the [RC5 protocol migration guide](docs/protocols/rc5-protocol-migration.md).

Read [the system architecture](docs/ARCHITECTURE.md), [frontend ownership rules](docs/frontend-architecture.md), the [AG-UI](docs/protocols/ag-ui-profile.md) and [A2UI](docs/protocols/a2ui-profile.md) profiles, and the [architecture decision records](docs/adr/index.md).

## Run locally

Requirements: a current Rust toolchain, Node.js, and pnpm 11.15.0.

```bash
cp .env.example .env
pnpm install --frozen-lockfile
pnpm build
cargo run --bin universal-agent-runtime
```

UAR listens on `127.0.0.1:1906` by default. The port remains configurable through the CLI, environment, or YAML configuration described in [docs/configuration.md](docs/configuration.md).

Useful checks:

```bash
cargo fmt --all -- --check
cargo test --lib --features minimal
pnpm typecheck
pnpm test
pnpm run frontend:boundaries
pnpm run support-matrix:validate
pnpm run docs:validate
```

For a fully disconnected source build, see [docs/build-reproducibility.md](docs/build-reproducibility.md).

By default UAR requires a JWT on every API request (`security.jwt_required: true`). For local development, `tools/uar-jwt-proxy` is a local-only reverse proxy that mints and injects a valid JWT automatically, so a browser or client can talk to UAR without ever handling a token. See [docs/dev-tools.md](docs/dev-tools.md).

## Deployment and integrations

UAR can run as a server, container, or supervised local service. BossFang should currently supervise UAR out of process and use the OpenAI-compatible API first, adding A2A or AG-UI where richer task/event semantics are needed. A linked library should be reconsidered only after a narrow dependency-light kernel is extracted and profiling demonstrates a material IPC bottleneck. The detailed analysis is in the [BossFang integration guide](docs/librefang-integration.md#6-deployment-decision-library-or-supervised-service).

A desktop application can start UAR as a child process with `universal-agent-runtime --supervised`: it writes a launch token to the child's stdin, reads the port from one `READY:<port>` line, and stops the child by closing stdin. See [Starting UAR from another program](docs/operations/supervised-launch.md). `GET /api/uar/version` reports which build is running.

### Native service quickstart

Native packages for a macOS user LaunchAgent, Linux systemd, and Windows SCM
live under `packaging/native/`. They bind HTTP `1906` and
A2A gRPC `50051` to the local machine by default. Build the React bundle before
the release server:

```bash
pnpm install --frozen-lockfile
pnpm build
cargo build --locked --release --no-default-features --features server-full
```

On macOS, import provider variables once into the installer process. The service
reads the generated least-privilege environment; it never sources the complete
interactive profile.

```bash
source "$HOME/.bash_profile"
packaging/native/macos/install.sh \
  --binary target/release/universal-agent-runtime \
  --static-dir static
packaging/native/macos/control.sh status
open http://localhost:1906
```

Existing `~/.uar/config.yaml`, database state, selected model, and provider
settings are preserved, except that the obsolete native Alibaba selection
`alibaba/qwen3.7-max` is upgraded to the released `alibaba/qwen3.8-max` and the
known malformed `QWEN_TOKENPLAN_API_KEY` reference is normalized to
`DASHSCOPE_API_KEY`. Configuration backups go to
`~/.prometheus/backups/uar/`; every operator log goes to
`~/.prometheus/logs/universal-agent-runtime/`. Continue with the [native
deployment guide](docs/DEPLOYMENT.md#native-services) or the branded guides for
[macOS](website/docs/native-services/macos.md),
[Linux](website/docs/native-services/linux.md), and
[Windows](website/docs/native-services/windows.md).

Flint Gate owns edge auth enforcement, Flint Realtime Fabric owns durable realtime distribution, Flint Forge owns RLS-backed data APIs and edge execution, and Flint Platform Agent owns authenticated administration across these services. UAR retains inference, routing, agent execution, and governance ownership.

```mermaid
flowchart LR
    Client[Client or operator] --> Gate[Flint Gate<br/><i>edge authentication</i>]
    Gate --> UAR[Universal Agent Runtime<br/><i>inference and governed execution</i>]
    UAR --> Fabric[Flint Realtime Fabric<br/><i>durable event distribution</i>]
    Forge[Flint Forge<br/><i>RLS data APIs and edge execution</i>] --> Fabric
    Admin[Flint Platform Agent<br/><i>authenticated administration</i>] --> Gate
    Admin --> Forge
```

For a customer quickstart, use the [installation guide](website/docs/installation.md) and [deployment guide](website/docs/deployment.md).

## SDKs

UAR includes MIT-licensed 1.0 SDK source packages for Rust, Python, and
TypeScript. They provide typed HTTP clients and streaming support for the
runtime API. Registry publication is release-ordered; use these commands after
the corresponding package is published:

```text
Rust:       universal-agent-runtime-sdk = "1"
Python:     pip install universal-agent-runtime-sdk
TypeScript: npm install @prometheus-ags/universal-agent-runtime-sdk
```

See the [SDK overview](website/docs/sdks.md) and the language guides for
[Rust](website/docs/sdk-rust/intro.md),
[Python](website/docs/sdk-python/intro.md), and
[TypeScript](website/docs/sdk-typescript/intro.md).

## Skills

The `server-full` distribution includes the pinned Prometheus skill pack and
discovers built-ins on a fresh database. To install the pack into the UAR cache
without keeping a development checkout, run:

```bash
bash scripts/install-uar-skill-pack.sh
```

Built-in, API-created, and configuration-provisioned skills have distinct
lifecycle rules. Configuration removal tombstones only configuration-owned
skills and preserves an operator restore path. Read the [skills guide](website/docs/skills.md)
and [skill-pack installation contract](docs/skill-pack-installation.md).

## Security

Production deployments must configure authentication, non-default secrets, trusted origins, and an explicit tool policy. Tool execution is server-side and auditable; a Cedar `Deny` cannot be overridden by user approval. Never place provider credentials in frontend code or persisted UI state. See [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) and [docs/product-support-matrix.md](docs/product-support-matrix.md).

Report vulnerabilities per [SECURITY.md](SECURITY.md) (90-day coordinated-disclosure default); a machine-readable pointer is served at [`/.well-known/security.txt`](https://github.com/Prometheus-AGS/universal-agent-runtime) (RFC 9116).

### Supply-chain provenance

Release archives and the multi-architecture image are built and certified
locally from a clean source checkout. `scripts/prepare-release-evidence-local.sh`
generates CycloneDX/SPDX SBOMs, keyless [Sigstore](https://www.sigstore.dev/)
signatures, [in-toto](https://in-toto.io/) SLSA provenance, source-bound local
test/audit receipts, and a signed checksum root. A separate local process
reopens the exact indexed set and rejects added, removed, or modified evidence.
GitHub Actions are reserved for deployment execution and deployment validation;
they do not run product tests, release builds, security scans, soak tests, or
release certification.

```mermaid
flowchart LR
    SOURCE[Clean source commit] --> BUILD[Local build<br/><i>multi-arch image + archives</i>]
    BUILD --> SBOM[SBOM generation<br/><i>CycloneDX + SPDX</i>]
    SBOM --> PROVENANCE["Local SLSA provenance<br/><i>in-toto statement</i>"]
    PROVENANCE --> SIGN[cosign keyless signing<br/><i>Sigstore bundles</i>]
    SIGN --> VERIFY[Independent local process<br/><i>re-checks every signature,<br/>provenance record, checksum</i>]
    VERIFY --> REL[Evidence attached to<br/>GitHub release]
```

Verify a downloaded release archive yourself:

```bash
# Verify the archive's checksum + Sigstore signature bundle (ship alongside each release asset)
cosign verify-blob --bundle universal-agent-runtime-<version>-<platform>.tar.gz.sigstore.json \
  --certificate-identity '<approved-local-builder-identity>' \
  --certificate-oidc-issuer '<approved-oidc-issuer>' \
  universal-agent-runtime-<version>-<platform>.tar.gz

# Verify the signed container image by the manifest's immutable digest
cosign verify --certificate-identity '<approved-local-builder-identity>' \
  --certificate-oidc-issuer '<approved-oidc-issuer>' \
  ghcr.io/prometheus-ags/universal-agent-runtime@sha256:<digest>
```

Release evidence includes source-bound security-audit results and signed supply-chain artifacts. Reproducible-source verification can be run locally with the procedure in [docs/build-reproducibility.md](docs/build-reproducibility.md).

## License

The Rust product source version is 1.4.0-rc.7; supported deployment and recovery claims follow the evidence-scoped [support matrix](docs/product-support-matrix.md).

- **Code** — the runtime server, the SDKs (`sdks/python`, `sdks/rust`, `sdks/typescript`), and everything else in this repository: `MIT`. See [LICENSE](LICENSE).
- **Documentation** (`docs/`, and Markdown elsewhere not covered by a more specific license): `CC-BY-4.0`. See [LICENSE-CC-BY-4.0.md](LICENSE-CC-BY-4.0.md).

There is no commercial license to buy and no copyleft obligation to work around.
The Rust SDK's `embedded` feature links the runtime crate directly; under MIT
that carries no additional obligation.

> Relicensed from `AGPL-3.0-only` to `MIT` on 2026-08-07.

See also [TRADEMARKS.md](TRADEMARKS.md) for the project's trademark policy.
