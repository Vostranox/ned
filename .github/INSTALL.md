<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2027 Vostranox -->

# Run ned from a release

Extract the whole archive. Keep the programs and their supporting files together.
All 21 built-in grammars work offline without a compiler. Additional language
packs may need Git and a compiler.

## Verify the download

Download the matching `.sha256` file from the same release. Compare its first
field with the SHA-256 hash of the archive. Replace the file name below with
the one you downloaded.

| System | Command |
| --- | --- |
| Linux | `sha256sum ned.tar.zst` |
| Windows (PowerShell) | `Get-FileHash ned.zip` |
| macOS | `shasum -a 256 ned.zip` |

The archive includes `SHA256SUMS` for individual files and
`THIRD_PARTY-LICENSES.md` for third-party licences.

## Windows

Open `ned-editor.exe` in the extracted folder. The build is unsigned. If
SmartScreen appears, verify the download and confirm that you trust the
source before choosing **More info** → **Run anyway**.

To add ned to **Open with**, the Start menu and your `PATH`, run
`.\ned --register` in PowerShell from the extracted folder. No admin rights
are needed. Run `.\ned --unregister` to undo these changes.

## macOS 13 or later

Drag `ned.app` to **Applications** and open it. The app is signed ad hoc
and hasn't been notarized. If macOS blocks it, verify the download and
confirm that you trust the source before proceeding.

- **macOS 15 or later** — Go to **System Settings** → **Privacy & Security** → **Open Anyway**.
- **macOS 13 or 14** — Right-click `ned.app`, choose **Open** and confirm.

To use `ned` from a terminal, run `server.link_cli` in the editor.

## Linux

Run `./bin/ned` from the extracted directory. The Linux build requires glibc
2.39 or later, fontconfig, a Vulkan driver and Wayland or X11.
To check the extracted files, run `sha256sum -c SHA256SUMS`.

For an app launcher and **Open With**, run `sh install.sh` in the extracted
folder. This optional step requires GNU `cp`, GNU `sed` and `desktop-file-utils`.
It replaces existing ned links in `~/.local/bin` and leaves their targets alone.
Add that directory to your `PATH` to run `ned` from a terminal.
