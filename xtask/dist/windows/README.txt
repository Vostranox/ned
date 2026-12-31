ned on Windows
==============

Unpack the zip anywhere and start ned-editor.exe. No installation is needed.

To add ned to "Open with", the Explorer context menu, the Start menu and
your Path, run this command in the unpacked folder.

    .\ned --register

This affects only your account. Add --dry-run to preview the changes.
Open a new console to use ned. Register again if you move the folder.

Use ned.exe for console output and exit codes, for example ned --check-config.
The command ned FILE opens FILE in the running editor or starts it.

To remove a registered copy, run .\ned --unregister before deleting the folder.

The examples folder contains key schemes, settings and plugins. SHA256SUMS
lists file checksums. THIRD_PARTY-LICENSES.md contains third-party licences.
