// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::{BufferId, CallerId, CancelToken, CommandId, FrameId, InvocationId, PromptId, ViewId};
use ned_display::{KeyInput, KeySeq};

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Prefix {
    #[default]
    None,
    /// `prefix.universal` invoked `n` times.
    Universal(u8),
    Number(i64),
    Minus,
}

impl Prefix {
    pub fn numeric(self) -> i64 {
        match self {
            Prefix::None => 1,
            Prefix::Universal(n) => 4_i64.saturating_pow(u32::from(n)),
            Prefix::Number(n) => n,
            Prefix::Minus => -1,
        }
    }

    pub fn is_given(self) -> bool {
        self != Prefix::None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvokeOrigin {
    Key,
    /// A command chosen by name (`command.execute`).
    MetaX,
    Lua,
    Api(CallerId),
    Macro,
    Repeat,
    Menu,
    Mouse,
}

impl InvokeOrigin {
    /// Direct requests that should get feedback even when the command had nothing to do.
    pub fn is_interactive(self) -> bool {
        matches!(
            self,
            Self::Key | Self::MetaX | Self::Repeat | Self::Menu | Self::Mouse
        )
    }
}

#[derive(Clone, Debug)]
pub struct Invocation {
    /// Nested calls share the outer id.
    pub id: InvocationId,
    pub command: CommandId,
    pub frame: FrameId,
    pub view: ViewId,
    pub buffer: BufferId,
    /// The innermost prompt at entry, inherited by nested calls. It may have closed since then.
    /// Use [`placed`](crate::prompt::launch::placed) for commands chosen by name or repeated.
    pub prompt: Option<PromptId>,
    pub prefix: Prefix,
    pub keys: KeySeq,
    pub origin: InvokeOrigin,
    pub last: Option<CommandId>,
    /// Lookup found the binding only after dropping Shift.
    pub shift_translated: bool,
    /// Its quit-scoped token, detached on backgrounding. Live interrupt offers keep it hearing quits.
    pub cancel: CancelToken,
    /// The final press as delivered by the UI, inherited by nested calls for terminal encoding.
    pub press: Option<Arc<KeyInput>>,
    /// Only a typed press that neither stopped work nor ended a transient interaction can
    /// take back a waiting request ([`waits`](crate::runtime::waits)).
    pub typed: bool,
}

impl Invocation {
    /// Include the invoking window's directory for shared panels.
    pub fn directory(&self, ed: &crate::Editor) -> Option<std::path::PathBuf> {
        crate::view::directory_of(ed, self.view, self.buffer).map(std::path::Path::to_path_buf)
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
