<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Plugin API changes

`ned.api_version` is the Lua API version, independent of the editor release.
Declare the versions you support in [the manifest](06-packaging-and-tests.md).
Use `ned.has(feature)` to check for optional features in the running build.

Minor versions add to the API. Before a breaking change, ned deprecates the old
form for at least one minor version and lists the change here.

## 1.0

- `side-windows` places panels with `ned.display_buffer` or `ned.popup.match`.
- `list-click` adds click handlers to `ned.list.define`.
- `pkg-dir` loads local packages with `ned.pkg.add`.
- `dir-entries` exposes directory rows through `ned.dir.entries` and `ned.dir.entry_at`
  in builds with directory support.

See `runtime/lua/meta/ned.lua` for signatures.
