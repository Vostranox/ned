<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# OSC 133 shell recordings

`record.py` captured `bash.raw` (bash 5.3) and `zsh.raw` (zsh 5.9) in an 80×24 PTY on
2026-11-10. Record them again when ned's shell integration changes its output.

Use empty scratch directories for `HOME` and `WORK`. Give absolute paths for both
and for `SCRIPTS_DIR` (`crates/ned-term/src/shell_integration`).

- For bash, put `PROMPT_COMMAND="history -a; $PROMPT_COMMAND"` in `HOME/.bashrc`.
  Keep the semicolon and space.
- For zsh, copy `zshenv.zsh` and `ned.zsh` from `SCRIPTS_DIR` into `HOME/zdot/`.
  Rename the copy of `zshenv.zsh` to `.zshenv`.

In this directory run `python3 -I record.py SHELL SCRIPTS_DIR HOME WORK SHELL.raw`
for each shell, replacing `SHELL` with `bash` or `zsh`. Then run `cargo xtask bless term-osc`
from the repository root.
