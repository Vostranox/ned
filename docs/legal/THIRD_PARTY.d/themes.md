# Theme palettes

The bundled themes are ned's own files, palettes over ned's `neutral` base. Each takes the colours
of a published theme, and only its colours: no file, face mapping or code of those projects is copied.
The colours were read from each project's published palette and checked against the ports in Helix's
runtime/themes directory (commit ba40e547, read-only reference). Their notices follow.

## Solarized (MIT)

Source: https://github.com/altercation/solarized, Copyright (c) 2011 Ethan Schoonover. Used: the sixteen
colours and their terminal assignment.

- `runtime/themes/solarized-dark.toml`
- `runtime/themes/solarized-light.toml`

## Dracula (MIT)

Source: https://github.com/dracula/dracula-theme, Copyright (c) 2016 Dracula Theme. Used: the palette and
the terminal colours of its specification.

- `runtime/themes/dracula.toml`

## gruvbox (MIT)

Source: https://github.com/morhetz/gruvbox, Copyright (c) 2017 Pavel Pertsev. Used: the medium-contrast
dark and light palettes and their terminal colours.

- `runtime/themes/gruvbox-dark.toml`
- `runtime/themes/gruvbox-light.toml`

## Nord (MIT)

Source: https://github.com/nordtheme/nord, Copyright (c) 2016-present Sven Greb. Used: nord0–nord15, the
brighter comment colour, and the terminal colours of its ports.

- `runtime/themes/nord.toml`

## Catppuccin (MIT)

Source: https://github.com/catppuccin/catppuccin, Copyright (c) 2021 Catppuccin. Used: the Mocha and Latte
palettes, the style guide's syntax colours and the terminal colours.

- `runtime/themes/catppuccin-mocha.toml`
- `runtime/themes/catppuccin-latte.toml`

## Tokyo Night (MIT)

Source: https://github.com/enkia/tokyo-night-vscode-theme, Copyright (c) 2018-present Enkia; the terminal
colours as https://github.com/folke/tokyonight.nvim (Apache-2.0) gives them. Used: the Night palette.

- `runtime/themes/tokyo-night.toml`

## Atom One Dark (MIT)

Source: https://github.com/atom/atom (its packages one-dark-syntax and one-dark-ui), Copyright (c) 2016
GitHub Inc. Used: the syntax and interface colours.

- `runtime/themes/one-dark.toml`

## GitHub's VS Code themes (MIT)

Source: https://github.com/primer/github-vscode-theme and its Primer primitives, Copyright (c) 2020 GitHub
Inc. Used: the Dark Default and Light Default colours.

- `runtime/themes/github-dark.toml`
- `runtime/themes/github-light.toml`

## The Modus themes (GPL-3.0-or-later)

Source: https://github.com/protesilaos/modus-themes (also part of GNU Emacs), Copyright (C) 2019-2026
Free Software Foundation, Inc. Used: the Operandi and Vivendi palettes and their semantic mapping; ned is
GPL-3.0-or-later as they are.

- `runtime/themes/modus-operandi.toml`
- `runtime/themes/modus-vivendi.toml`
