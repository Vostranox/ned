# Test oracles

Each suite holds reference output, capture scripts and a `PROVENANCE.toml` with the
source versions, dates and commands needed to regenerate it. Run `cargo xtask golden --list`
to check the records. Language vectors live in `tests/vectors/lang/`.

## Emacs captures

The captures use GNU Emacs 32.0.50 on Linux x86_64 (Wayland), with `/home/me/bin/emacs`
linked to `/home/me/opt/emacs/bin/emacs-32.0.50`. The configuration pins are `be09a38`
(2026-10-14), `ee91d77` (2026-10-19) and `c8f3f09` (keymap and jump, 2026-10-26).

Use `git archive` to copy the revision named in the suite's `PROVENANCE.toml`.
Copy `elpa/`, `etc/` and, for tree-sitter modes, `var/treesit/` as needed.
Run the recorded commands with `HOME` set to a scratch directory.
Never load or write the original `~/.emacs.d`.

## Publishing captures

Replace home and project paths, hostnames, tokens and session IDs with examples.
Preserve byte offsets and terminal cell widths.

Keep only short protocol frames from proprietary Claude Code in `ide/`. The agent
screen in `term/` comes from the scripted `tests/data/agents/claude`.
