//! ned cross-target API probe.
//!
//! Never run; it exists so that `cargo check --target <triple>` type-checks the exact
//! platform-specific calls ned needs on Linux, macOS and Windows.

use std::path::Path;

mod platform;

fn main() {
    if std::env::args().count() > 99 {
        let _ = common();
        let _ = platform::window_attributes(winit::window::Window::default_attributes());
        let _ = platform::fallback_font_path("JetBrainsMono Nerd Font Mono", "日", Some("ja"));
        #[cfg(any(target_os = "macos", windows))]
        let _ = platform::event_loop();
    }
}

fn common() -> anyhow::Result<()> {
    // Trash: macOS must not use the Finder/AppleScript default (TCC prompt, sound, slow).
    #[allow(unused_mut)]
    let mut trash_ctx = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        trash_ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    trash_ctx.delete(Path::new("/nonexistent"))?;

    // Clipboard (X11/macOS/Windows; Wayland uses smithay-clipboard in ned).
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_text("ned")?;
    #[cfg(windows)]
    {
        use arboard::SetExtWindows;
        clipboard.set().exclude_from_history().text("secret")?;
    }
    #[cfg(target_os = "macos")]
    {
        use arboard::SetExtApple;
        clipboard.set().exclude_from_history().text("secret")?;
    }

    // File watching: inotify / FSEvents / ReadDirectoryChangesW.
    use notify::Watcher;
    let mut watcher = notify::recommended_watcher(|_res: notify::Result<notify::Event>| {})?;
    watcher.watch(Path::new("."), notify::RecursiveMode::Recursive)?;
    println!("watcher kind: {:?}", notify::RecommendedWatcher::kind());

    // Directories.
    let _ = (dirs::config_dir(), dirs::cache_dir(), dirs::state_dir(), dirs::runtime_dir());
    {
        use etcetera::BaseStrategy;
        let base = etcetera::choose_base_strategy()?;
        let _ = (base.config_dir(), base.cache_dir(), base.state_dir());
    }

    // PTY: portable-pty (ConPTY on Windows) and alacritty_terminal's own tty.
    let pty = portable_pty::native_pty_system();
    let pair = pty.openpty(portable_pty::PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 })?;
    let mut cmd = portable_pty::CommandBuilder::new_default_prog();
    cmd.env("TERM", "xterm-256color");
    let _child = pair.slave.spawn_command(cmd)?;
    let opts = alacritty_terminal::tty::Options::default();
    let size = alacritty_terminal::event::WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 20 };
    let _tty = alacritty_terminal::tty::new(&opts, size, 0)?;

    // Single-instance server name (Unix socket / Windows named pipe).
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        let _name = "ned-server.sock".to_ns_name::<GenericNamespaced>()?;
    }

    // URLs and files.
    open::that_detached("https://example.com")?;

    // Scripting and syntax (C code built per target).
    let lua = mlua::Lua::new();
    lua.load("return _VERSION").exec()?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;

    // Async process control with whole-tree kill.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(spawn_tree())?;
    Ok(())
}

async fn spawn_tree() -> std::io::Result<()> {
    use process_wrap::tokio::{CommandWrap, KillOnDrop};
    let mut cmd = CommandWrap::with_new("git", |c| {
        c.arg("status");
    });
    #[cfg(unix)]
    cmd.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        // A GUI process must pass CREATE_NO_WINDOW or every console child flashes a console.
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.wrap(process_wrap::tokio::JobObject);
        cmd.wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW),
        ));
    }
    cmd.wrap(KillOnDrop);
    let mut child = cmd.spawn()?;
    Box::into_pin(child.kill()).await?;
    Ok(())
}
