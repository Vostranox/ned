---
name: ned
description: "Use the ned editor that hosts this terminal: show the user a file or location, read the user's
  selection or unsaved buffers, get diagnostics, present a list of findings, or post a notification. Use
  only when INSIDE_NED is set. Not for ordinary file edits."
---

# ned

ned is the editor that runs this terminal. Before any ned command, check:

    test -n "${INSIDE_NED:-}"

If the check fails, say you are not running inside ned and stop.

`ned` (on PATH, or "$NED_BIN") talks to the editor instance that hosts you. Learn the installed CLI with
`ned --help`. Commands print JSON: read fields from it, never guess ids. Positions in the JSON are 0-based
lines and UTF-16 columns (as LSP counts them); `+LINE:COL` and `path:line:col` lines count from 1, as
compilers print them.

Use it to:
- show the user where something is: `ned open +42:5 src/auth.rs` (does not take focus away from the user);
- see what the user is looking at: `ned selection`;
- read unsaved work: `ned buffers --modified`, then `ned read PATH` (the text may differ from the file on
  disk; note the `revision`);
- check errors without building: `ned diagnostics --path PATH`;
- present findings as a list the user can step through: `ned locations --title "Review"` with one
  `path:line:col: message` per line on standard input;
- notify when the user asked to be told: `ned notify "tests pass" --body "…"`.

Rules:
- `permission_denied` or `user_rejected` means the user said no: do not retry the same action, ask instead.
- Never use `ned --eval`; it is not available to agents.
- Do not close buffers or terminals you did not create.
- Do not open more than a few files per answer; prefer `ned locations` for many places.
