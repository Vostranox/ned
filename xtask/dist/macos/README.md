# ned on macOS 13 or later

Unzip the archive. To check the files, run `shasum -a 256 -c SHA256SUMS` in the unpacked folder.
Drag `ned.app` to Applications. It contains the editor (`ned-editor`) and command-line client (`ned`).

The app isn't notarized, so macOS asks for permission the first time you open it.

- On macOS 13 or 14, right-click `ned.app`, choose **Open**, then **Open** again.
- On macOS 15 or later, open `ned.app`, then choose **Open Anyway** in
  **System Settings → Privacy & Security**.

You can also run `xattr -dr com.apple.quarantine /Applications/ned.app` in Terminal.

To use `ned FILE` in Terminal, run `server.link_cli` in ned after moving the app.
Choose `~/.local/bin` or another folder and add it to your `PATH` if needed.
Run `server.unlink_cli` to remove the link.

`examples/` contains key schemes, settings and plugins.
