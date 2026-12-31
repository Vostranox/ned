// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only the instance holding `startup.lock` writes `startup.json`, so no merge is needed.
//! A rename without fsync suffices because the marker only has to survive a process crash.
