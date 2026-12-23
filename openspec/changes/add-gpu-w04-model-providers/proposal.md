## Why

The same retry can recover one provider but allocate a second GPU on another.

## What Changes

- UAR provider adapters. Implement SideHop and RunPod contracts against local HTTP fixtures with separate pricing, stop semantics, timeout and retry behavior.
- Track [W04](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/582) against the W00 revision without altering installed builds.

## Impact

Prometheus-AGS/universal-agent-runtime at `56a489a658952d9592b73a21756570a776778909`. Prerequisites — W01. [W01](https://github.com/Prometheus-AGS/llm-supabase-rs/issues/1)
This is a planning delta. No authority to provision, deploy or publish is embedded here.
