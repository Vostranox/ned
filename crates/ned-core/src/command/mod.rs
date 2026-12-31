// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod args;
pub mod def;
pub mod dispatch;
pub mod history;
pub mod invocation;
pub mod kbd_macro;
pub mod lazy;
pub mod lookup;
pub mod lossage;
pub mod place;

pub use self::args::{
    ArgResolver, ArgSpec, ArgValue, Args, Choice, ChoicePreview, Initial, MANY_SEPARATOR, SourceSpec,
    cancellable, resolve_injecting, split_many,
};
pub use self::def::{
    CmdError, CmdFlags, CmdOutcome, CmdResult, CommandDef, CommandKind, DelSel, Handler, Outcome,
};
pub use self::dispatch::{
    CommandEnd, DispatchHooks, InvocationObserver, LossageSink, MacroSink, PostInvocationHook, PrefixSource,
};
pub use self::history::CommandLoop;
pub use self::invocation::{Invocation, InvokeOrigin, Prefix};
pub use self::lazy::LazyPackage;
pub use self::lookup::look_up;
pub use self::place::{CommandContext, CommandPlace, CommandQuery, StaticPlace};
use crate::registry::{RegisterError, Registrar};

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
