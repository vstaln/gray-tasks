# Notices

`src/mods/monitor.rs` (line splitting, event wrapping, rate limits) and the
verifier prompt in `src/mods/goal/audit.rs` are adapted from xAI Grok Build:
`xai-grok-tools/src/implementations/grok_build/monitor` and
`xai-grok-shell/src/session/templates/goal_verifier_prompt.md`. They were
changed for gray: unread monitor output is merged instead of dropped, and audit
verdicts are plain lines rather than JSON.

Upstream: https://github.com/xai-org/grok-build
Copyright 2023-2026 SpaceXAI
Licensed under the Apache License, Version 2.0:
https://www.apache.org/licenses/LICENSE-2.0
