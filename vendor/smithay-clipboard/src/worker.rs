use std::io::{Error, ErrorKind, Result};
use std::sync::mpsc::Sender;

use sctk::reexports::calloop::channel::Channel;
use sctk::reexports::calloop::{channel, EventLoop};
use sctk::reexports::calloop_wayland_source::WaylandSource;
use sctk::reexports::client::globals::registry_queue_init;
use sctk::reexports::client::Connection;

use crate::state::{SelectionTarget, State};
use crate::Selection;

/// Spawn a clipboard worker, which dispatches its own `EventQueue` and handles
/// clipboard requests.
pub fn spawn(
    name: String,
    display: Connection,
    rx_chan: Channel<Command>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            worker_impl(display, rx_chan);
        })
        .ok()
}

/// Clipboard worker thread command.
pub enum Command {
    /// Store data to a clipboard.
    Store(String),
    /// Store data to a primary selection.
    StorePrimary(String),
    /// Load data from a clipboard, replying on the load's own channel.
    Load(Sender<Result<Selection>>),
    LoadImage(Sender<Result<Selection>>),
    /// Load primary selection, replying on the load's own channel.
    LoadPrimary(Sender<Result<Selection>>),
    /// What the clipboard still holds, replying on the query's own channel.
    Owned(Sender<Option<String>>),
    /// What the primary selection still holds, replying on the query's own channel.
    OwnedPrimary(Sender<Option<String>>),
    /// Whether the clipboard is still held, replying on the query's own channel.
    Holds(Sender<bool>),
    /// Whether the primary selection is still held, replying on the query's own channel.
    HoldsPrimary(Sender<bool>),
    /// Shutdown the worker.
    Exit,
}

/// Handle clipboard requests.
fn worker_impl(connection: Connection, rx_chan: Channel<Command>) {
    let (globals, event_queue) = match registry_queue_init(&connection) {
        Ok(data) => data,
        Err(_) => return,
    };

    let mut event_loop = EventLoop::<State>::try_new().unwrap();
    let loop_handle = event_loop.handle();

    let mut state = match State::new(&globals, &event_queue.handle(), loop_handle.clone()) {
        Some(state) => state,
        None => return,
    };

    loop_handle
        .insert_source(rx_chan, |event, _, state| {
            if let channel::Event::Msg(event) = event {
                match event {
                    Command::StorePrimary(contents) => {
                        state.store_selection(SelectionTarget::Primary, contents);
                    },
                    Command::Store(contents) => {
                        state.store_selection(SelectionTarget::Clipboard, contents);
                    },
                    Command::Load(reply) if state.data_device_manager_state.is_some() => {
                        let _ = reply.send(state.load_selection(SelectionTarget::Clipboard, false));
                    },
                    Command::LoadPrimary(reply) if state.data_device_manager_state.is_some() => {
                        let _ = reply.send(state.load_selection(SelectionTarget::Primary, false));
                    },
                    Command::LoadImage(reply) if state.data_device_manager_state.is_some() => {
                        let _ = reply.send(state.load_selection(SelectionTarget::Clipboard, true));
                    },
                    Command::Load(reply) | Command::LoadPrimary(reply) | Command::LoadImage(reply) => {
                        let _ = reply.send(Err(Error::new(
                            ErrorKind::Other,
                            "requested selection is not supported",
                        )));
                    },
                    Command::Owned(reply) => {
                        let _ = reply.send(state.owned_selection(SelectionTarget::Clipboard));
                    },
                    Command::OwnedPrimary(reply) => {
                        let _ = reply.send(state.owned_selection(SelectionTarget::Primary));
                    },
                    Command::Holds(reply) => {
                        let _ = reply.send(state.holds_selection(SelectionTarget::Clipboard));
                    },
                    Command::HoldsPrimary(reply) => {
                        let _ = reply.send(state.holds_selection(SelectionTarget::Primary));
                    },
                    Command::Exit => state.exit = true,
                }
            }
        })
        .unwrap();

    WaylandSource::new(connection, event_queue).insert(loop_handle).unwrap();

    loop {
        if event_loop.dispatch(None, &mut state).is_err() || state.exit {
            break;
        }
    }
}
