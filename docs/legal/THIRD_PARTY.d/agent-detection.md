# Agent detection

## herdr (Apache-2.0)

Source: https://github.com/herdrdev/herdr, commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
The manifests derive from herdr's src/detect/manifests/*.toml. The file headers identify ned's modified
rules for waiting reasons, active prompts, busy indicators and turn failure, and its `[reply]` tables.

- `runtime/agents/manifests/*.toml`

ned's detection engine follows the semantics of herdr's src/detect/manifest.rs (regions, gates, priorities,
skips and the validation limits), src/detect/mod.rs (process identification by argv and
herdr's table of agents) and src/pane/agent_detection.rs (the start-up grace and the held turn end); the
code is written anew (no code copied), with unmatched screens treated as insufficient evidence.

- `crates/ned-agents/src/detect/regions.rs`
- `crates/ned-agents/src/detect/gates.rs`
- `crates/ned-agents/src/detect/manifest.rs`
- `crates/ned-agents/src/detect/identify.rs`
- `crates/ned-agents/src/detect/hysteresis.rs`
