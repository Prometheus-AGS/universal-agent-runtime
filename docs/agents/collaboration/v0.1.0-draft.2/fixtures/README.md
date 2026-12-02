# Draft.2 fixture inventory

> **Current authority:** [Agent delegation](https://prometheus-ags.github.io/universal-agent-runtime/docs/architecture/delegation)

- `schema-invalid/` contains values rejected by a concrete JSON schema.
- `semantic-invalid/` contains schema-shaped values rejected by digest, lock, capability, or private-authority rules.
- `legacy/` fixes the v1.1 and v2 Agent Markdown headings and authored-presence distinction.

The expected layer, result, and reason code for every file are in `../fixture-manifest.json`. No fixture is runtime conformance evidence.
