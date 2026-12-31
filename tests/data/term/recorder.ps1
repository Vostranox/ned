# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
# A terminal scenario's recorder on Windows, where `stty raw -echo && exec cat > FILE` has no sh: runs the
# PowerShell script BEFORE, puts its console in raw mode (no line editing, no echo, no Ctrl+C handling;
# keys arrive as the VT sequences a Unix terminal sends), prints PREFIX, `ready` and SUFFIX, and appends
# every byte it reads to FILE. Once AFTERBYTES bytes arrive, it prints THEN. In these strings
# `\e`, `\a`, `\r` and `\n` stand for ESC, BEL, CR and LF.
param([string]$File, [string]$Prefix = "", [string]$Before = "", [int]$AfterBytes = 0, [string]$Then = "", [string]$Suffix = "")
if ($Before) { Invoke-Expression $Before }
function Unescape([string]$text) {
  $text.Replace('\e', [string][char]27).Replace('\a', [string][char]7).Replace('\r', "`r").Replace('\n', "`n")
}
Add-Type -Namespace NedTest -Name Console -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int which);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr handle, uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleCP(uint page);
[DllImport("kernel32.dll")] public static extern bool SetConsoleOutputCP(uint page);
[DllImport("kernel32.dll")] public static extern bool ReadFile(IntPtr handle, byte[] buffer, uint size, out uint read, IntPtr overlapped);
'@
$in = [NedTest.Console]::GetStdHandle(-10)
$out = [NedTest.Console]::GetStdHandle(-11)
[void][NedTest.Console]::SetConsoleCP(65001)
[void][NedTest.Console]::SetConsoleOutputCP(65001)
# ENABLE_VIRTUAL_TERMINAL_INPUT alone: raw input as VT sequences.
[void][NedTest.Console]::SetConsoleMode($in, 0x200)
$mode = 0
[void][NedTest.Console]::GetConsoleMode($out, [ref]$mode)
# ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING: the prefix's escapes reach the terminal.
[void][NedTest.Console]::SetConsoleMode($out, $mode -bor 0x5)
[Console]::Out.Write((Unescape $Prefix) + "ready" + (Unescape $Suffix))
[Console]::Out.Flush()
$sink = [IO.File]::Open($File, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
$buffer = New-Object byte[] 4096
$read = [uint32]0
$total = 0
while ([NedTest.Console]::ReadFile($in, $buffer, 4096, [ref]$read, [IntPtr]::Zero) -and $read -gt 0) {
  $sink.Write($buffer, 0, $read)
  $sink.Flush()
  if ($AfterBytes -gt 0 -and $total -lt $AfterBytes -and $total + $read -ge $AfterBytes) {
    [Console]::Out.Write((Unescape $Then))
    [Console]::Out.Flush()
  }
  $total += $read
}
