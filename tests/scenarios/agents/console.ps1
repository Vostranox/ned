# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
# The caller sets $Log.
Add-Type -Namespace NedTest -Name Console -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int which);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr handle, uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleCP(uint page);
[DllImport("kernel32.dll")] public static extern bool ReadFile(IntPtr handle, byte[] buffer, uint size, out uint read, IntPtr overlapped);
'@
$in = [NedTest.Console]::GetStdHandle(-10)
$out = [NedTest.Console]::GetStdHandle(-11)
[void][NedTest.Console]::SetConsoleCP(65001)
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false
$saved = 0
[void][NedTest.Console]::GetConsoleMode($in, [ref]$saved)
[void][NedTest.Console]::SetConsoleMode($in, 0x200)
$mode = 0
[void][NedTest.Console]::GetConsoleMode($out, [ref]$mode)
[void][NedTest.Console]::SetConsoleMode($out, ($mode -bor 0x5))

function Write-Log([byte[]]$data, [int]$count) {
  $sink = [IO.File]::Open($Log, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
  $sink.Write($data, 0, $count)
  $sink.Close()
}

function Write-LogText([string]$text) {
  $bytes = [Text.Encoding]::UTF8.GetBytes($text)
  Write-Log $bytes $bytes.Length
}

# Read Unicode console input without going through the console's code page.
function Read-Keys {
  $data = New-Object Text.StringBuilder
  do { [void]$data.Append([Console]::ReadKey($true).KeyChar) } while ([Console]::KeyAvailable)
  return $data.ToString()
}

$ESC = [string][char]27
