// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ACP connections run on service tasks. The editor implements [`client::AcpClient`].

pub mod client;
pub mod conn;
pub mod decode;
pub mod intake;
pub mod limits;
pub mod log;
pub mod process;
pub mod sessions;
pub mod thread;
pub mod transport;
