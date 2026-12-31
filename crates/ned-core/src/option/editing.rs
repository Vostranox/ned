// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// The columns between tab stops.
    pub TAB_WIDTH: u32 = "editing.tab_width", default 4, scopes GLOBAL | MODE | BUFFER, flags SAFE,
        type OptType::Int { min: 1, max: 1000 };
    /// Whether indentation inserts TABs.
    pub INDENT_TABS: bool = "indent.tabs", default false, scopes GLOBAL | MODE | BUFFER, flags SAFE;
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
