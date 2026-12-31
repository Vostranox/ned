# Bundled fonts

## Symbols Nerd Font Mono (MIT; CC-BY-4.0; Apache-2.0; OFL-1.1; Unlicense; Bitstream-Vera)

Source: Nerd Fonts 3.5.1, release asset `NerdFontsSymbolsOnly.tar.xz` (https://github.com/ryanoasis/nerd-fonts,
sha256 `01172f37db8543edb102e5cb5c64101c9f4686630804d49b419aa07b23a69996`). Unmodified. Copyright (c) 2014 Ryan L
McIntyre. Bundled into `ned-render` as the last face of every fallback chain.

The glyphs come from the icon sets below, each under its own licence, in the versions the release's README
names. Nerd Fonts changed them: it scaled them to one cell, gave them other code points and redrew a few.
Their authors provide them as they are, without warranties, as each licence says. The licence texts are in
`docs/legal/LICENSES/`.

| Icon set | Author and copyright | Source | Licence |
|---|---|---|---|
| Codicons 0.0.45 | Microsoft Corporation | https://github.com/microsoft/vscode-codicons | CC-BY-4.0 |
| Devicons 2.17.0 | Copyright (c) 2015 konpa | https://github.com/devicons/devicon | MIT |
| Devicons before that fork, a few icons | Theodore Vorillas | https://github.com/vorillaz/devicons | MIT |
| Font Awesome Free 6.5.1, with the volume icon of 7.3.1 | Copyright (c) 2023 Fonticons, Inc. (https://fontawesome.com) | https://github.com/FortAwesome/Font-Awesome | CC-BY-4.0 |
| Font Awesome Extension 0.0.3 | Copyright (c) 2017 André Luiz Gava | https://github.com/AndreLZGava/font-awesome-extension | MIT |
| Font Logos 1.3.0 | Copyright (c) 2014-2026, Lukas W | https://github.com/lukas-w/font-logos | Unlicense |
| Material Design Icons, 6 October 2022 | Pictogrammers (https://pictogrammers.com) | https://github.com/Templarian/MaterialDesign-Font | Apache-2.0 |
| Octicons 18.3.0 | Copyright (c) 2023 GitHub Inc. | https://github.com/primer/octicons | MIT |
| Seti-UI 0.8.1, with icons of Nerd Fonts | Copyright (c) 2014 Jesse Weed | https://github.com/jesseweed/seti-ui | MIT |
| Pomicons 1.001 | Copyright (c) 2021, Gabriele Lana, with Reserved Font Name Pomicons; drawn by Davide Bignotti | https://github.com/gabrielelana/pomicons | OFL-1.1 |
| Powerline Extra 1.200 | Copyright (c) 2016 Ryan L McIntyre | https://github.com/ryanoasis/powerline-extra-symbols | MIT |
| Powerline Symbols | Copyright 2013 Kim Silkebækken and other contributors | https://github.com/powerline/powerline | MIT |
| Power Symbols IEC | Copyright (c) 2013 Joe Loughry | https://github.com/jloughry/Unicode | MIT |
| Weather Icons 2.0.10 | Erik Flowers; the first icons by Lukas Bischoff | https://github.com/erikflowers/weather-icons | OFL-1.1 |
| extraglyphs, from Hack 3.003 | Copyright (c) 2018 Source Foundry Authors; Copyright (c) 2003 by Bitstream, Inc. All Rights Reserved. Bitstream Vera is a trademark of Bitstream, Inc. | https://github.com/source-foundry/Hack | MIT AND Bitstream-Vera |

Nerd Fonts names MIT alone for the glyphs from Hack. Hack's own licence file adds the Bitstream Vera licence for
what Hack keeps of that font and does not say which glyphs that is, so both apply here.

- `crates/ned-render/fonts/SymbolsNerdFontMono-Regular.ttf`
- `crates/ned-render/fonts/LICENSE-SymbolsNerdFont.txt`

## JetBrains Mono Nerd Font Mono (OFL-1.1-no-RFN)

Source: Nerd Fonts 3.5.1 (https://github.com/ryanoasis/nerd-fonts) patching JetBrains Mono 2.304
(https://github.com/JetBrains/JetBrainsMono), as packaged by Arch Linux `ttf-jetbrains-mono-nerd` 3.5.1-2.
Unmodified; test data only. Copyright 2020 The JetBrains Mono Project Authors. The icon glyphs Nerd Fonts
adds are those of the sets in the table above, under the same licences.

- `tests/fonts/JetBrainsMonoNerdFontMono-*.ttf`
- `tests/fonts/OFL-JetBrainsMono.txt`

## Noto Sans Hebrew (OFL-1.1-no-RFN)

Source: https://github.com/notofonts/hebrew, version 3.001, as packaged by Arch Linux `noto-fonts`
2026.09.01-1. Unmodified; test data only. Copyright 2024 The Noto Project Authors.

- `tests/fonts/NotoSansHebrew-Regular.ttf`
- `tests/fonts/OFL-Noto.txt`

## Cantarell (OFL-1.1-no-RFN)

Source: https://gitlab.gnome.org/GNOME/cantarell-fonts, version 0.311, as packaged by Arch Linux
`cantarell-fonts` 1:0.311-1. Unmodified; test data only (a variable font). Copyright (c) 2009--2019, The
Cantarell Authors.

- `tests/fonts/variable/Cantarell-VF.otf`
- `tests/fonts/variable/OFL-Cantarell.txt`

## BIZ UDGothic (OFL-1.1-no-RFN)

Source: https://github.com/google/fonts, commit 01ac47e0b1cddbc298334c69a5dfafb0205ffa28, `ofl/bizudgothic/`
(BIZ UDGothic 1.05, https://github.com/googlefonts/morisawa-biz-ud-gothic). Modified: subset to the 24 characters
of the renderer's CJK scenes with skera 0.8.0 (the fontations subsetter); test data only. Copyright 2022 The
BIZ UDGothic Project Authors.

- `tests/fonts/fallback/BIZUDGothic-Regular-subset.ttf`
- `tests/fonts/fallback/OFL-BIZUDGothic.txt`

## Noto Color Emoji (OFL-1.1-no-RFN)

Source: https://github.com/googlefonts/noto-emoji, version 2.051 (commit e92753bfa55fd449e427d4d325f9c8c40408c74e),
as packaged by Arch Linux `noto-fonts-emoji` 1:2.051-1. Modified: subset to the emoji of the renderer's scenes
and the GSUB ligatures of their ZWJ, skin-tone, flag and keycap sequences with skera 0.8.0; test data only.
Copyright 2022 Google Inc.

- `tests/fonts/fallback/NotoColorEmoji-subset.ttf`
- `tests/fonts/fallback/OFL-NotoColorEmoji.txt`
