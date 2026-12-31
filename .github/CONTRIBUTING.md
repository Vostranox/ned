<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Contributing

Bug reports and small pull requests are welcome. Open an issue before you start on anything larger, so that we
agree on it first.

- `README.md` says how to build ned. The tests also need `rg`, `fd`, `eza` and `bsdtar` (`libarchive-tools` on
  Ubuntu). The PDF scene in `cargo xtask png --all` needs Poppler (`poppler-utils` on Ubuntu). On Linux,
  `cargo xtask doctor` checks the rest.
- Follow [the update guide](UPDATING.md) to change a dependency, refresh test data or prepare a release.
- Run `cargo xtask ci` before you open a pull request, and add a test for what you fix.
- Keep a pull request to one change, and say what it changes for the user.
- Your code is released under ned's licence, GPL-3.0-or-later. If you took code from another project, say which one.

Report security problems privately, as `SECURITY.md` says.
