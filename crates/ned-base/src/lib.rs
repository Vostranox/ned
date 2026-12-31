// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared types and services independent of the editor, Lua and the OS. `ned-platform`
//! and `ned-lua` install thread priorities and interrupt signals through hooks.

pub mod batch;
pub mod budget;
pub mod cancel;
pub mod case;
pub mod clock;
pub mod cpu_pool;
pub mod error;
pub mod id;
pub mod interrupt;
pub mod pos;
pub mod reaper;
pub mod script_ref;
pub mod spawn_lock;
pub mod thread;
pub mod trace;

use std::any::Any;
use std::sync::Arc;

pub use batch::{
    BatchLimits, BatchReader, BatchSink, BatchSource, Closed, InFlight, Merge, TryPushError, batch_channel,
    batch_reader,
};
pub use budget::{SpanId, StageTimes};
pub use cancel::{CancelToken, Cancelled, QuitGen, QuitOffer};
pub use clock::{Clock, ManualClock, RealClock};
pub use cpu_pool::{CpuBudget, CpuPermit, CpuPool, PoolConfig, Prio};
pub use error::{ErrorKind, Kinded};
pub use id::{
    AnchorId, BufferId, CallerId, CommandId, DecorId, EventId, FaceId, FrameId, ItemKey, JobId, KeymapId,
    LanguageId, ModeId, NamespaceId, OptionId, PickerId, PromptId, RepoId, ServerId, SessionId, StateId,
    SubId, TaskId, TermId, TimerId, UnitId, ViewId, WireId,
};
pub use interrupt::{BusyGuard, InterruptReason, InterruptReport, InterruptState};
pub use pos::{ColumnUnit, FileLocation, Generation, InputSeq, InvocationId, Pos, Version};
pub use reaper::{Deferred, defer_drop};
pub use script_ref::{ScriptRef, ScriptSlots};
pub use thread::{Role, spawn_named};

pub type Payload = Arc<dyn Any + Send + Sync>;
