## Zed's icons, measured

Source: https://github.com/zed-industries/zed, assets/icons/file.svg, chevron_right.svg, chevron_down.svg,
check.svg, x.svg and assets/icons/file_icons/folder.svg and folder_open.svg, commit
784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Lucide's icons, ISC). A design followed, no code taken: the
folder, open folder, file, chevron, check and cross outlines redrawn on ned's coverage canvas on a
quarter-unit grid after those icons' proportions and stroke width.

- `crates/ned-render/src/sprite/icons.rs`

## Zed's project panel, measured (GPL-3.0-or-later)

Source: https://github.com/zed-industries/zed, commit 784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright
2022-2026 Zed Industries, Inc.): crates/project_panel/src/project_panel.rs (`render_entry`: the focused
row's outline, the hover and marked bands, the chevron and icon slots), crates/ui/src/components/list/
list_item.rs (the row's height and padding, the gaps), crates/ui/src/components/icon.rs (the icon sizes)
and assets/settings/default.json (`project_panel.indent_size`, `entry_spacing`). Modified: the row height,
padding, indent step, icon size, the focused row's outline, the hover band and the indent guides measured
and reimplemented for ned's side panels, not copied.

- `crates/ned-core/src/view/side/style.rs`
- `crates/ned-dir/src/look.rs`
- `crates/ned-agents/src/live_panel.rs`
