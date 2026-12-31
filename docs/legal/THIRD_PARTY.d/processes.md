# Child processes

## herdr (Apache-2.0)

Source: https://github.com/herdrdev/herdr, commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3. Modified: herdr's
PTY I/O actor (its src/pty/actor/unix.rs) as one actor for PTY and pipe jobs, with reads of up to 64 KiB handed
on in 16 KiB slices, replies ahead of input and bounded, and a drain once the process ended, without live
handoff or input submissions. ned extends herdr's pane environment scrub list (its src/pane.rs) to remove
markers of the outer terminal, multiplexer, agent session and editor.

- `crates/ned-platform/src/pty/actor_unix.rs`
- `crates/ned-proc/src/env/scrub.rs`
