# Pinned test fonts

These fonts are test data for PNG goldens, rendering tests and benchmarks. They stay
out of the ned binaries. `fonts.conf` uses the files in this directory. For Cantarell,
use `sans-default.conf`. For CJK and colour emoji, set `"fonts": "render.conf"` in the scene.

When replacing fonts, update this table and the notices in `docs/legal/THIRD_PARTY.d/fonts.md`.
Keep JetBrains Mono's 8 × 20 cell at 14 px (10.5 pt at scale 1 on Linux).
Review the affected PNGs on lavapipe before running `cargo xtask png --bless <area>`.

| File | Face | Version | sha256 |
|---|---|---|---|
| `JetBrainsMonoNerdFontMono-Regular.ttf` | JetBrainsMono Nerd Font Mono, Regular | JetBrains Mono 2.304, Nerd Fonts 3.5.1 | `f2a5ea6cfab397445ffab00c0370927b66d61e560a05db5db271b42006381c1a` |
| `JetBrainsMonoNerdFontMono-Bold.ttf` | JetBrainsMono Nerd Font Mono, Bold | JetBrains Mono 2.304, Nerd Fonts 3.5.1 | `bfcf9a917276ffc058867d87cbc8a5b2f1ab0f4b710e9170dc02763ccb80bd4b` |
| `JetBrainsMonoNerdFontMono-Italic.ttf` | JetBrainsMono Nerd Font Mono, Italic | JetBrains Mono 2.304, Nerd Fonts 3.5.1 | `31efd6ead98746f5b0afa1ee6dba60267ad48db36428360bee327bec10621f97` |
| `JetBrainsMonoNerdFontMono-BoldItalic.ttf` | JetBrainsMono Nerd Font Mono, Bold Italic | JetBrains Mono 2.304, Nerd Fonts 3.5.1 | `9dba502e00e35209f6ed2a151c7376c051657b067cdebbc6e52d06cb9002cf31` |
| `NotoSans-Regular.ttf` | Noto Sans, Regular | 2.015 | `478c558ea716033cd60c03438f628dfa75694dcf6b5f6d505a2f05fd2b4f3823` |
| `NotoSansHebrew-Regular.ttf` | Noto Sans Hebrew, Regular | 3.001 | `cdefaf8efd47045f6820928eba84db5bed7557539328952b5f828315485e02ee` |
| `variable/Cantarell-VF.otf` | Cantarell, variable: Thin, Light, Regular, Bold and Extra Bold instances | 0.311 | `712db58a8b471fdcf205aeae1fb1fd0555f242bf8929cc7791082cdf00d5eec2` |
| `fallback/BIZUDGothic-Regular-subset.ttf` | BIZ UDGothic, Regular, 24 characters | 1.05 | `f7669c62250b07e3d0ddc931f3f6d641fc03d673597781e7a75c92fac05bf739` |
| `fallback/NotoColorEmoji-subset.ttf` | Noto Color Emoji (CBDT), 17 code points and their sequences | 2.051 | `a9a97976d815badf7231832e9647d47d380c399f59a89aa1c01649659259642a` |

## Sources

- **JetBrains Mono Nerd Font Mono** comes from Arch Linux's `ttf-jetbrains-mono-nerd` 3.5.1-2
  (`/usr/share/fonts/TTF/`). [Nerd Fonts 3.5.1](https://github.com/ryanoasis/nerd-fonts)
  patches [JetBrains Mono 2.304](https://github.com/JetBrains/JetBrainsMono).
- [Noto Sans](https://github.com/notofonts/latin-greek-cyrillic) and
  [Noto Sans Hebrew](https://github.com/notofonts/hebrew) come from Arch Linux's
  `noto-fonts` 2026.09.01-1 (`/usr/share/fonts/noto/`).
- [Cantarell](https://gitlab.gnome.org/GNOME/cantarell-fonts) comes from Arch Linux's
  `cantarell-fonts` 1:0.311-1 (`/usr/share/fonts/cantarell/`).
- [BIZ UDGothic](https://github.com/googlefonts/morisawa-biz-ud-gothic) comes from
  [google/fonts](https://github.com/google/fonts) at commit `01ac47e0b1cddbc298334c69a5dfafb0205ffa28`.
  The SHA-256 of `ofl/bizudgothic/BIZUDGothic-Regular.ttf` is
  `709fcd41e3209fb765da750472f55ccdf925653e9fa7e1eb007cb65c8f749c75`.
- [Noto Color Emoji](https://github.com/googlefonts/noto-emoji) comes from Arch Linux's
  `noto-fonts-emoji` 1:2.051-1. The SHA-256 of `/usr/share/fonts/noto/NotoColorEmoji.ttf` is
  `72a635cb3d2f3524c51620cdde406b217204e8a6a06c6a096ff8ed4b5fd6e27b`.

## Rebuild the fallback subsets

Use the original fonts and the Fontations subsetter `skera` 0.8.0 from crates.io,
built outside the workspace with `--features cli`. Keep the resulting files in `fallback/`.

```
skera --path BIZUDGothic-Regular.ttf --output-file BIZUDGothic-Regular-subset.ttf \
      --unicodes 3001,3002,300C,300D,306E,30AD,30B9,30C6,30C8,30FC,4E2D,4EAC,5B57,6587,65E5,672C,6771,6F22,8A9E,90FD,FF11,FF12,FF21,FF22
skera --path NotoColorEmoji.ttf --output-file NotoColorEmoji-subset.ttf \
      --unicodes 1F44D,1F3FD,1F469,200D,1F4BB,1F468,1F467,1F980,2728,1F1EF,1F1F5,2764,FE0F,31,20E3,1F525,2705,1F680
```

## Licences

All six families use the SIL Open Font License 1.1 without Reserved Font Names
(`OFL-1.1-no-RFN`), as recorded by the Arch packages and the Nerd Fonts licence audit.
The Cantarell, BIZ UDGothic and Noto Color Emoji notices name no Reserved Font Names.
The two subsets are modified versions under the same licence. Include the licence
texts when redistributing the fonts. The fonts cannot be sold on their own.

| Licence file | Copyright line |
|---|---|
| `OFL-JetBrainsMono.txt` | "Copyright 2020 The JetBrains Mono Project Authors" |
| `OFL-Noto.txt` | "Copyright 2024 The Noto Project Authors" (Noto Sans Hebrew) and "Copyright 2022 The Noto Project Authors" (Noto Sans) |
| `variable/OFL-Cantarell.txt` | "Copyright (c) 2009--2019, The Cantarell Authors" (unmodified `COPYING`, including the final paragraph on separate build scripts) |
| `fallback/OFL-BIZUDGothic.txt` | "Copyright 2022 The BIZ UDGothic Project Authors" (google/fonts' `OFL.txt`, unmodified) |
| `fallback/OFL-NotoColorEmoji.txt` | "Copyright 2022 Google Inc." (the font's copyright notice over the OFL text) |

The Nerd Fonts licence audit lists separate terms for the added icons.

| Icon set | Licence |
|---|---|
| Codicons, Font Awesome | CC BY 4.0 (attribution required) |
| Material Design Icons | Apache-2.0 |
| Octicons, Devicons, Powerline Extra, IEC Power, Seti-UI | MIT |
| Font Logos | Unlicense |
| Pomicons, Weather Icons | OFL-1.1 |
