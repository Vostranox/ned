// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `measure` times a key press to the first visible change via `zwlr_screencopy_manager_v1`.
//! Compare pixels because sway reports damage after every key, even for an unchanged window.
//! Time the press on the same monotonic clock as the compositor's `ready` timestamp.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use ned_display::{KeyInput, Mods};
use ned_platform::proc::wire::SharedMemory;

use super::{Args, Body, DISPLAY, Keyboard, WL_DISPLAY_ERROR, encode, evdev, refusal};

const SHM_CREATE_POOL: u16 = 0;
const POOL_CREATE_BUFFER: u16 = 0;

const MANAGER_CAPTURE_OUTPUT: u16 = 0;
const FRAME_COPY: u16 = 0;
const FRAME_DESTROY: u16 = 1;
const FRAME_COPY_WITH_DAMAGE: u16 = 2;

const FRAME_BUFFER: u16 = 0;
const FRAME_READY: u16 = 2;
const FRAME_FAILED: u16 = 3;
const FRAME_DAMAGE: u16 = 4;
const FRAME_BUFFER_DONE: u16 = 6;

/// `buffer_done` requires version 3.
const MANAGER_VERSION: u32 = 3;

/// One deadline from the press covers all reads, requests and the presentation timestamp.
const FRAME_WAIT: Duration = Duration::from_secs(2);

pub(super) struct Screencopy {
    manager: u32,
    output: u32,
    shm: u32,
    copies: Option<Copies>,
}

struct Copies {
    buffer: u32,
    /// The buffer's memory, kept open while the compositor may write to it.
    memory: SharedMemory,
    shown: Vec<u8>,
    copied: Vec<u8>,
}

#[derive(Clone, Copy)]
struct BufferSpec {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

/// `Buffer(None)` means the compositor offered only other buffer types.
enum Offer {
    Buffer(Option<BufferSpec>),
    Refused,
}

/// Monotonic presentation time and optional damage rows, or `None` if the copy failed.
type Copied = Option<(Duration, Option<(u32, u32)>)>;

impl Keyboard {
    pub(super) fn measure(&mut self, spec: &str) -> io::Result<()> {
        let presses = KeyInput::try_spec(spec).map_err(|e| io::Error::other(e.to_string()))?;
        for press in presses {
            let code = evdev(&press.code)
                .ok_or_else(|| io::Error::other(format!("no evdev key for `{}`", press.code)))?;
            let line = self.measure_key(code, press.mods)?;
            println!("{line}");
        }
        Ok(())
    }

    /// Release the key even if timing fails, preserving the first error.
    fn measure_key(&mut self, code: u32, mods: Mods) -> io::Result<String> {
        // Refresh the baseline so a late frame from the previous key cannot count here.
        let baseline = match self.arm(FRAME_COPY, Instant::now() + FRAME_WAIT)? {
            Some(frame) => self.copied(frame, Instant::now() + FRAME_WAIT)?,
            None => None,
        };
        if baseline.is_none() {
            // Still type the key, but a stale baseline would give a false latency.
            self.tap(code, mods)?;
            return Ok(LOST.to_owned());
        }
        self.changed()?;
        let Some(frame) = self.arm(FRAME_COPY_WITH_DAMAGE, Instant::now() + FRAME_WAIT)? else {
            self.tap(code, mods)?;
            return Ok(LOST.to_owned());
        };
        let (pressed, started) = (now()?, Instant::now());
        self.press(code, mods)?;
        let timed = self.time_change(frame, pressed, started + FRAME_WAIT);
        thread::sleep((self.pace / 2).saturating_sub(started.elapsed()));
        let released = self.release(code, mods);
        thread::sleep(self.pace / 2);
        let line = timed?;
        released?;
        Ok(line)
    }

    fn time_change(&mut self, mut frame: u32, pressed: Duration, deadline: Instant) -> io::Result<String> {
        loop {
            let Some((at, rows)) = self.copied(frame, deadline)? else {
                return Ok(LOST.to_owned());
            };
            // A change presented before the press only moves the baseline.
            if self.changed()? && at >= pressed {
                return Ok(latency_line(at - pressed, rows));
            }
            match self.arm(FRAME_COPY_WITH_DAMAGE, deadline)? {
                Some(next) if Instant::now() < deadline => frame = next,
                Some(next) => {
                    self.send(next, FRAME_DESTROY, &Args::new())?;
                    return Ok(LOST.to_owned());
                }
                None => return Ok(LOST.to_owned()),
            }
        }
    }

    fn arm(&mut self, copy: u16, deadline: Instant) -> io::Result<Option<u32>> {
        let copier = self.screencopy()?;
        let (manager, output) = (copier.manager, copier.output);
        let frame = self.new_id();
        let args = Args::new().uint(frame).uint(0).uint(output);
        self.send(manager, MANAGER_CAPTURE_OUTPUT, &args)?;
        let Some(Offer::Buffer(wanted)) = self.within(deadline, |this| this.await_buffer(frame))? else {
            self.send(frame, FRAME_DESTROY, &Args::new())?;
            return Ok(None);
        };
        let buffer = match self.frames.as_ref().and_then(|copier| copier.copies.as_ref()) {
            Some(copies) => copies.buffer,
            None => {
                let wanted =
                    wanted.ok_or_else(|| io::Error::other("the output offers no shared-memory buffer"))?;
                self.create_buffer(wanted)?
            }
        };
        self.send(frame, copy, &Args::new().uint(buffer))?;
        Ok(Some(frame))
    }

    fn await_buffer(&mut self, frame: u32) -> io::Result<Offer> {
        let mut wanted = None;
        loop {
            let (object, opcode, body) = self.event()?;
            match (object, opcode) {
                (DISPLAY, WL_DISPLAY_ERROR) => return Err(refusal(&body)),
                (object, FRAME_BUFFER) if object == frame && wanted.is_none() => {
                    wanted = buffer_spec(&body);
                }
                (object, FRAME_BUFFER_DONE) if object == frame => return Ok(Offer::Buffer(wanted)),
                (object, FRAME_FAILED) if object == frame => return Ok(Offer::Refused),
                _ => {}
            }
        }
    }

    fn copied(&mut self, frame: u32, deadline: Instant) -> io::Result<Copied> {
        let copied = self.within(deadline, |this| this.await_ready(frame))?.flatten();
        self.send(frame, FRAME_DESTROY, &Args::new())?;
        Ok(copied)
    }

    fn await_ready(&mut self, frame: u32) -> io::Result<Copied> {
        let mut rows: Option<(u32, u32)> = None;
        loop {
            let (object, opcode, body) = self.event()?;
            match (object, opcode) {
                (DISPLAY, WL_DISPLAY_ERROR) => return Err(refusal(&body)),
                (object, FRAME_DAMAGE) if object == frame => {
                    let mut body = Body(&body);
                    if let (Some(_x), Some(y), Some(_width), Some(height)) =
                        (body.uint(), body.uint(), body.uint(), body.uint())
                    {
                        let (top, bottom) = rows.unwrap_or((y, y + height));
                        rows = Some((top.min(y), bottom.max(y + height)));
                    }
                }
                (object, FRAME_READY) if object == frame => {
                    let mut body = Body(&body);
                    let (Some(high), Some(low), Some(nanos)) = (body.uint(), body.uint(), body.uint()) else {
                        return Err(io::Error::other("a malformed ready event"));
                    };
                    let secs = (u64::from(high) << 32) | u64::from(low);
                    return Ok(Some((Duration::new(secs, nanos), rows)));
                }
                (object, FRAME_FAILED) if object == frame => return Ok(None),
                _ => {}
            }
        }
    }

    fn changed(&mut self) -> io::Result<bool> {
        let copies = self
            .frames
            .as_mut()
            .and_then(|copier| copier.copies.as_mut())
            .ok_or_else(|| io::Error::other("no frame was copied"))?;
        copies.memory.read_exact_at(&mut copies.copied, 0)?;
        let changed = copies.copied != copies.shown;
        if changed {
            std::mem::swap(&mut copies.copied, &mut copies.shown);
        }
        Ok(changed)
    }

    fn screencopy(&mut self) -> io::Result<&Screencopy> {
        if self.frames.is_none() {
            let find = |interface: &str| {
                self.globals
                    .iter()
                    .find(|g| g.interface == interface)
                    .map(|g| (g.name, g.version))
                    .ok_or_else(|| io::Error::other(format!("the compositor has no {interface}")))
            };
            let (manager, version) = find("zwlr_screencopy_manager_v1")?;
            if version < MANAGER_VERSION {
                return Err(io::Error::other(format!(
                    "zwlr_screencopy_manager_v1 {version} is too old (the probe needs {MANAGER_VERSION})"
                )));
            }
            let ((output, _), (shm, _)) = (find("wl_output")?, find("wl_shm")?);
            let frames = Screencopy {
                manager: self.bind(manager, "zwlr_screencopy_manager_v1", MANAGER_VERSION)?,
                output: self.bind(output, "wl_output", 1)?,
                shm: self.bind(shm, "wl_shm", 1)?,
                copies: None,
            };
            self.frames = Some(frames);
        }
        self.frames
            .as_ref()
            .ok_or_else(|| io::Error::other("no screencopy"))
    }

    fn create_buffer(&mut self, spec: BufferSpec) -> io::Result<u32> {
        let shm = self.screencopy()?.shm;
        let size = spec
            .stride
            .checked_mul(spec.height)
            .ok_or_else(|| io::Error::other("the output's buffer is too large"))?;
        let len = usize::try_from(size).map_err(io::Error::other)?;
        let memory = SharedMemory::new("ned-vkbd-frame", &vec![0; len])?;
        let pool = self.new_id();
        let message = encode(shm, SHM_CREATE_POOL, &Args::new().uint(pool).uint(size));
        self.socket.send_with_memory(&message, &memory)?;
        let buffer = self.new_id();
        let args = Args::new()
            .uint(buffer)
            .uint(0)
            .uint(spec.width)
            .uint(spec.height)
            .uint(spec.stride)
            .uint(spec.format);
        self.send(pool, POOL_CREATE_BUFFER, &args)?;
        if let Some(frames) = self.frames.as_mut() {
            frames.copies = Some(Copies {
                buffer,
                memory,
                shown: vec![0; len],
                copied: vec![0; len],
            });
        }
        Ok(buffer)
    }
}

fn buffer_spec(body: &[u8]) -> Option<BufferSpec> {
    let mut body = Body(body);
    Some(BufferSpec {
        format: body.uint()?,
        width: body.uint()?,
        height: body.uint()?,
        stride: body.uint()?,
    })
}

const LOST: &str = "latency lost";

fn latency_line(latency: Duration, rows: Option<(u32, u32)>) -> String {
    if latency > FRAME_WAIT {
        return LOST.to_owned();
    }
    let rows = rows.map_or_else(|| "-".to_owned(), |(top, bottom)| format!("{top}-{bottom}"));
    format!("latency {} {rows}", latency.as_micros())
}

/// The monotonic clock's time, the clock of the compositor's presentation timestamps.
fn now() -> io::Result<Duration> {
    ned_platform::monotonic_time().ok_or_else(|| io::Error::other("no monotonic clock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::tests::{Requests, requests, stand_in};
    use super::super::{WL_CALLBACK_DONE, WL_DISPLAY_SYNC};

    const MANAGER: u32 = 4;
    const OUTPUT: u32 = 5;
    const SHM: u32 = 6;

    const KEY_A: u32 = 30;

    fn measured_with_refusal_after(name: &str, offered: usize) -> Option<(String, Requests)> {
        let mut stand_in = stand_in(name)?;
        stand_in.keyboard.frames = Some(Screencopy {
            manager: MANAGER,
            output: OUTPUT,
            shm: SHM,
            copies: None,
        });
        let mut compositor = stand_in.compositor.try_clone().expect("the stand-in's end");
        let served = thread::spawn(move || {
            let (mut captures, mut frames) = (0, Vec::new());
            requests(&mut compositor, |object, opcode, body| {
                let arg = Body(body).uint().unwrap_or_default();
                match (object, opcode) {
                    (MANAGER, MANAGER_CAPTURE_OUTPUT) => {
                        frames.push(arg);
                        captures += 1;
                        if captures > offered {
                            return encode(arg, FRAME_FAILED, &Args::new());
                        }
                        let spec = Args::new().uint(0).uint(1).uint(1).uint(4);
                        let mut events = encode(arg, FRAME_BUFFER, &spec);
                        events.extend(encode(arg, FRAME_BUFFER_DONE, &Args::new()));
                        events
                    }
                    (frame, FRAME_COPY | FRAME_COPY_WITH_DAMAGE) if frames.contains(&frame) => {
                        encode(frame, FRAME_READY, &Args::new().uint(0).uint(0).uint(0))
                    }
                    (DISPLAY, WL_DISPLAY_SYNC) => encode(arg, WL_CALLBACK_DONE, &Args::new().uint(0)),
                    _ => Vec::new(),
                }
            })
        });
        let line = stand_in.keyboard.measure_key(KEY_A, Mods::empty());
        drop(stand_in);
        let seen = served.join().expect("the stand-in ends");
        Some((line.expect("a refused copy is a lost sample, not an error"), seen))
    }

    fn typed(seen: &[(u32, u16, Vec<u8>)], code: u32) -> bool {
        let state = |pressed: u32| {
            seen.iter().any(|(object, opcode, body)| {
                let mut body = Body(body);
                let (_time, key, state) = (body.uint(), body.uint(), body.uint());
                *object == 3
                    && *opcode == super::super::VKBD_KEY
                    && key == Some(code)
                    && state == Some(pressed)
            })
        };
        state(1) && state(0)
    }

    fn destroyed(seen: &[(u32, u16, Vec<u8>)]) -> Vec<(u32, bool)> {
        seen.iter()
            .filter(|(object, opcode, _)| (*object, *opcode) == (MANAGER, MANAGER_CAPTURE_OUTPUT))
            .map(|(_, _, body)| {
                let frame = Body(body).uint().unwrap_or_default();
                let gone = seen
                    .iter()
                    .any(|(object, opcode, _)| (*object, *opcode) == (frame, FRAME_DESTROY));
                (frame, gone)
            })
            .collect()
    }

    #[test]
    fn a_refused_copy_still_types_the_key_and_frees_the_frames() {
        for (name, offered) in [("refused-baseline", 0), ("refused-damage", 1)] {
            let Some((line, seen)) = measured_with_refusal_after(name, offered) else {
                return;
            };
            assert_eq!(line, LOST);
            assert!(typed(&seen, KEY_A), "the key is pressed and released: {seen:?}");
            let frames = destroyed(&seen);
            assert_eq!(frames.len(), offered + 1, "{name}: {frames:?}");
            assert!(frames.iter().all(|(_, gone)| *gone), "{name}: {frames:?}");
        }
    }
}
