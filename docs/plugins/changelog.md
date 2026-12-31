<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Plugin API changes

Use `ned.api_version` for the running version and `ned.has(feature)` to check a feature.
Declare supported versions in [the manifest](06-packaging-and-tests.md).

## 1.0

- `side-windows` places panels with `ned.display_buffer` or `ned.popup.match`.
- `list-click` adds click handlers to `ned.list.define`.
- `pkg-dir` loads local packages with `ned.pkg.add`.
- `dir-entries` exposes directory rows through `ned.dir.entries` and `ned.dir.entry_at`.

See `runtime/lua/meta/ned.lua` for signatures.
