## Why

A Pod stop may leave storage charges after inference has ended.

## What Changes

- RunPod adapter and Flint. Launch the native candidate with explicit provider deadline, verify a model, stream and terminate.
- Track [W07](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/584) against the W00 revision without altering installed builds.

## Impact

Prometheus-AGS/universal-agent-runtime at `56a489a658952d9592b73a21756570a776778909`. Prerequisites — W02, W04, W06. [W02](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/581) · [W04](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/582) · [W06](https://github.com/GQAdonis/headscale/issues/14)
This is a planning delta. No authority to provision, deploy or publish is embedded here.
