// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core caches early options in `early.json`. Cached values apply only where
//! `settings.toml` is unchanged, and never with `-Q` or `--safe`.
//! Live options can resize an unmaximized window before its first draw. Its class is fixed.
