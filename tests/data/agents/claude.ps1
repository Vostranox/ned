# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
# The scripted stand-in for Claude Code's terminal UI on Windows, which has no python3 by default: the
# same screens and keys as `claude` beside it (read its documentation), in Windows PowerShell, its console
# set as cbreak sets a terminal (no line input, no echo, keys as VT sequences). Only `diff PATH` is left
# out: the IDE scenarios run the Python stand-in.
param()
Add-Type -Namespace NedTest -Name Console -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int which);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr handle, uint mode);
[DllImport("kernel32.dll")] public static extern bool SetConsoleCP(uint page);
'@
$in = [NedTest.Console]::GetStdHandle(-10)
$out = [NedTest.Console]::GetStdHandle(-11)
[void][NedTest.Console]::SetConsoleCP(65001)
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false
$saved = 0
[void][NedTest.Console]::GetConsoleMode($in, [ref]$saved)
# ENABLE_LINE_INPUT, ENABLE_ECHO_INPUT and ENABLE_PROCESSED_INPUT off, ENABLE_VIRTUAL_TERMINAL_INPUT on.
[void][NedTest.Console]::SetConsoleMode($in, ($saved -band -bnot 0x7) -bor 0x200)
$mode = 0
[void][NedTest.Console]::GetConsoleMode($out, [ref]$mode)
[void][NedTest.Console]::SetConsoleMode($out, $mode -bor 0x5)

$ESC = [string][char]27
$RULE = [string][char]0x2500 * 40
$Session = [guid]::NewGuid().ToString()

function Out-Text([string]$text) { [Console]::Out.Write($text); [Console]::Out.Flush() }

function Show([string]$title, [string[]]$lines) {
  Out-Text ("$ESC]0;$title$([char]7)$ESC[2J$ESC[H" + ($lines -join "`n") + "`n")
}

function Idle([string]$note) {
  Show "$([char]0x2733) Claude Code" @("$([char]0x25CF) $note", "", $RULE, "$([char]0x276F) ", $RULE, "  ? for shortcuts")
}

function Working([string]$prompt, [int]$seconds) {
  Show "$([char]0x280B) Claude Code" @("$([char]0x25CF) $prompt", "",
    "$([char]0x273B) Thinking$([char]0x2026) (${seconds}s $([char]0x00B7) esc to interrupt)", "", $RULE, "$([char]0x276F) ", $RULE)
}

function Dialog {
  Show "$([char]0x2733) Claude Code" @(" Bash command", "", "   rm -rf build", "", " Do you want to proceed?",
    " $([char]0x276F) 1. Yes", "   2. No", "", " Esc to cancel")
}

# The keys that arrive within `timeout` seconds (a negative one waits for ever), bracketed paste markers
# dropped; $null when none came.
function Keys([double]$timeout) {
  $end = [DateTime]::UtcNow.AddSeconds($timeout)
  while (-not [Console]::KeyAvailable) {
    if ($timeout -ge 0 -and [DateTime]::UtcNow -ge $end) { return $null }
    Start-Sleep -Milliseconds 10
  }
  $data = New-Object Text.StringBuilder
  while ([Console]::KeyAvailable) { [void]$data.Append([Console]::ReadKey($true).KeyChar) }
  return $data.ToString().Replace("$ESC[200~", "").Replace("$ESC[201~", "")
}

# The answer to the dialog: $true for yes, $false for no.
function Answer {
  while ($true) {
    $got = Keys -1
    if ($null -eq $got) { continue }
    if ($got.Contains("1")) { return $true }
    if ($got.Contains("2") -or $got.Contains($ESC)) { return $false }
  }
}

# Runs Claude's hook `event` through the thin client, as the plugin bundle's hooks do.
function Hook([string]$event, [hashtable]$fields = @{}) {
  if (-not $env:NED_CLI) { return }
  $payload = @{ session_id = $Session; cwd = (Get-Location).Path; hook_event_name = $event } + $fields
  $payload | ConvertTo-Json -Compress | & $env:NED_CLI hook claude $event *> $null
}

function Turn([string]$prompt) {
  $seconds = 1
  if ($prompt -match '\b(\d+)s\b') { $seconds = [int]$Matches[1] }
  $asks = $prompt.Contains("ask")
  $start = [DateTime]::UtcNow
  Working $prompt $seconds
  while (([DateTime]::UtcNow - $start).TotalSeconds -lt $seconds) {
    $got = Keys 0.05
    if ($got -and $got.Contains($ESC)) { return "Interrupted." }
    if ($asks -and ([DateTime]::UtcNow - $start).TotalSeconds -ge $seconds / 2) {
      $asks = $false
      Dialog
      if (-not (Answer)) { return "Declined." }
      Working $prompt $seconds
    }
  }
  return "Done: $prompt"
}

$code = 0
try {
  Idle "Ready."
  $line = ""
  :read while ($true) {
    $got = Keys -1
    if ($null -eq $got) { continue }
    foreach ($char in $got.ToCharArray()) {
      if ($char -eq "`r" -or $char -eq "`n") {
        $prompt = $line.Trim()
        $line = ""
        if ($prompt -eq "exit") { break read }
        if ($prompt -eq "fail") { $code = 3; break read }
        if ($prompt) {
          Hook "UserPromptSubmit" @{ prompt = $prompt }
          $note = Turn $prompt
          Hook "Stop"
          Idle $note
        }
      } elseif ($char -eq $ESC) {
        $line = ""
      } else {
        $line += $char
      }
    }
  }
} finally {
  [void][NedTest.Console]::SetConsoleMode($in, $saved)
}
exit $code
