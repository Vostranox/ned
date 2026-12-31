// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::io;
use std::sync::Arc;
use std::time::Duration;

use super::outbox::Queue;
use super::{Shared, TaskEnd};
use crate::error::CloseReason;
use crate::framing::{FrameError, FrameWrite};

/// A remote that stops reading must not keep the writer alive indefinitely.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Bound flush latency even if the queue never empties.
const BATCH: usize = 256;

pub(super) async fn run<W: FrameWrite + 'static>(shared: Arc<Shared>, mut writer: W, mut queue: Queue) {
    let _end = TaskEnd(Arc::clone(&shared));
    let grace = async {
        shared.stop.cancelled().await;
        tokio::time::sleep(CLOSE_GRACE).await;
    };
    let written = tokio::select! {
        written = write(&shared, &mut writer, &mut queue) => written,
        () = grace => Err(FrameError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "the remote took nothing for 5 s while the connection closed",
        ))),
    };
    if let Err(error) = written {
        let reason = CloseReason::from(error);
        let _ = shared.write_error.set(reason.clone());
        shared.close_with(reason);
        *shared.overflow.lock() = Default::default();
    }
}

async fn write<W: FrameWrite>(shared: &Shared, writer: &mut W, queue: &mut Queue) -> Result<(), FrameError> {
    loop {
        let next = tokio::select! {
            biased;
            next = queue.recv() => next,
            () = shared.stop.cancelled() => None,
        };
        let Some(first) = next else {
            break;
        };
        writer.write_frame(&first.frame).await?;
        // Its room in the queue is free once the frame is in the writer.
        drop(first);
        for _ in 1..BATCH {
            let Some(queued) = queue.try_recv() else {
                break;
            };
            writer.write_frame(&queued.frame).await?;
        }
        writer.flush().await?;
    }
    queue.close();
    while let Some(queued) = queue.recv().await {
        writer.write_frame(&queued.frame).await?;
    }
    // Closing and draining the channel also accounts for outstanding reservations.
    let overflow = std::mem::take(&mut *shared.overflow.lock());
    for (frame, _) in overflow.frames {
        writer.write_frame(&frame).await?;
    }
    writer.shutdown().await
}
