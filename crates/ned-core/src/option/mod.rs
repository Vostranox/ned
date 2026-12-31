// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve options from view, buffer, `.editorconfig`, project mode section, mode (most derived first),
//! project, frame, then global.
//! Appliers run only when the effective value changes. Await `AsyncCx::set_option` for their result.

pub mod def;
pub mod editing;
pub mod editorconfig;
pub mod literal;
pub mod provenance;
pub mod scope;
pub mod store;

use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};

pub use self::def::{
    AUTO, Auto, DefaultValue, IntUnit, Opt, OptFlags, OptType, OptValue, OptionDef, OrFalse, ScopeMask,
};
pub use self::editing::{INDENT_TABS, TAB_WIDTH};
pub use self::provenance::{Provenance, Source};
pub use self::scope::{OptScope, OptionCell};
pub use self::store::{Pending, Rollback, SetRequest, frame_opt, opt};
pub use crate::declare_options;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OptionError {
    #[error("unknown option `{0}`")]
    Unknown(Arc<str>),
    #[error("{name}: {message}")]
    Invalid { name: Arc<str>, message: Arc<str> },
    #[error("{0} cannot be set at that scope")]
    Scope(Arc<str>),
    /// The applier failed; the old value was restored.
    #[error("{name}: {message}")]
    Applier { name: Arc<str>, message: Arc<str> },
}

impl Kinded for OptionError {
    fn kind(&self) -> ErrorKind {
        match self {
            OptionError::Unknown(_) => ErrorKind::NotFound,
            OptionError::Invalid { .. } | OptionError::Scope(_) => ErrorKind::InvalidArgument,
            OptionError::Applier { .. } => ErrorKind::User,
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
