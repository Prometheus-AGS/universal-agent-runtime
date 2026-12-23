## Why

The operator must be able to cancel one request and trust that the final bill matches actual effects.

## What Changes

- UAR controller and operator interface. Integrate the fake worker, bounded queue, streaming, cancellation, idle race, orphan recovery, residual storage and cost display.
- Track [W05](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/583) against the W00 revision without altering installed builds.

## Impact

Prometheus-AGS/universal-agent-runtime at `56a489a658952d9592b73a21756570a776778909`. Prerequisites — W01, W02, W04. [W01](https://github.com/Prometheus-AGS/llm-supabase-rs/issues/1) · [W02](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/581) · [W04](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/582)
This is a planning delta. No authority to provision, deploy or publish is embedded here.
