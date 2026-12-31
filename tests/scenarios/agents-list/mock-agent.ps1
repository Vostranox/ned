# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
# Only Enter outside a bracketed paste submits the draft.
param()
$ErrorActionPreference = 'Stop'
trap { [Console]::Error.WriteLine($_.ToString()); exit 2 }

$cli = $args[0]
$startup = 3.5
$drops = 0
for ($i = 1; $i -lt $args.Count; $i++) {
  switch ($args[$i]) {
    '--log'           { $i++; $Log = $args[$i] }
    '--wait-for'      { $i++; $gate = $args[$i] }
    '--startup'       { $i++; $startup = [double]$args[$i] }
    '--drop'          { $i++; $drops = [int]$args[$i] }
    '--still'         { $still = $true }
    '--die'           { $die = $true }
    '--plain'         { $plain = $true }
    '--ignore-submit' { $ignore = $true }
    '--replace-draft' { $replace = $true }
    default           { throw "Unknown argument $_" }
  }
}
. "$PSScriptRoot/../agents/console.ps1"

function Record([string]$via, [string]$text) {
  $json = ConvertTo-Json -InputObject $text -Compress
  Write-LogText ('{"cli": "' + $cli + '", "via": "' + $via + '", "text": ' + $json + "}`n")
}

function Show([string]$title, [string[]]$lines) {
  $head = if ($title) { "$ESC]0;$title$([char]7)" }
  [Console]::Out.Write("$head$ESC[2J$ESC[H" + ($lines -join "`r`n") + "`r`n")
  [Console]::Out.Flush()
}

$rule = [string][char]0x2500 * 40
$enter = [char]0x23CE
$note = "Ready."
$draft = ""
function Idle {
  $text = $draft.Replace("`n", " $enter ")
  switch ($cli) {
    claude {
      Show "$([char]0x2733) Claude Code" @("$([char]0x25CF) $note", "",
        $rule, "$([char]0x276F) $text", $rule, "  ? for shortcuts")
    }
    codex {
      Show "codex" @("$([char]0x2022) $note", "", "$([char]0x203A) $text", "",
        "  $enter send   $([char]0x21E7)$enter newline")
    }
    opencode {
      Show "" @("  $note", "", "$([char]0x2503) $text", "$([char]0x2503)", "  enter send   ctrl+p commands")
    }
    default  { throw "Unknown agent $cli" }
  }
}

function Startup {
  if ($startup -le 0) { return }
  Show "" @("Starting $cli...")
  while ($gate -and -not [IO.File]::Exists($gate)) {
    if ([Console]::KeyAvailable) { Record "dropped" (Read-Keys) }
    Start-Sleep -Milliseconds 10
  }
  $timer = [Diagnostics.Stopwatch]::StartNew()
  $tick = 0
  while ($timer.Elapsed.TotalSeconds -lt $startup) {
    if (-not $still -and $timer.ElapsedMilliseconds -ge 100 * ($tick + 1)) {
      $tick++
      Show "" @("Starting $cli... ($tick)")
    }
    if ([Console]::KeyAvailable) { Record "dropped" (Read-Keys) }
    Start-Sleep -Milliseconds 10
  }
}

function Turn([string]$prompt) {
  $first = $prompt.Split("`n")[0]
  $spinner = [char]0x280B
  switch ($cli) {
    claude {
      Show "$spinner Claude Code" @("> $first", "",
        "$([char]0x273B) Thinking$([char]0x2026) (1s $([char]0x00B7) esc to interrupt)", "",
        $rule, "$([char]0x276F) ", $rule)
    }
    codex {
      Show "$spinner codex" @("$([char]0x203A) $first", "",
        "$([char]0x2022) Working (1s $([char]0x2022) esc to interrupt)")
    }
    opencode { Show "" @("$([char]0x2503) $first", "", "  working   esc to interrupt") }
  }
  $timer = [Diagnostics.Stopwatch]::StartNew()
  $queued = ""
  while ($timer.Elapsed.TotalSeconds -lt 1) {
    if ([Console]::KeyAvailable) {
      $keys = Read-Keys
      Record "queued" $keys
      $queued += $keys
    }
    Start-Sleep -Milliseconds 10
  }
  return $queued
}

try {
  Startup
  if ($die) { exit 1 }
  if (-not $plain) { [Console]::Out.Write("$ESC[?2004h") }
  Idle
  $begin = "$ESC[200~"
  $end = "$ESC[201~"
  $ordinal = [StringComparison]::Ordinal
  $pending = ""
  while ($true) {
    # ConPTY can split either paste marker across reads.
    $pending += Read-Keys
    while ($pending.Length) {
      if ($pending.StartsWith($begin, $ordinal)) {
        $at = $pending.IndexOf($end, $ordinal)
        if ($at -lt 0) { break }
        $text = $pending.Substring($begin.Length, $at - $begin.Length).Replace("`r`n", "`n").Replace("`r", "`n")
        $pending = $pending.Substring($at + $end.Length)
        if ($drops -gt 0) {
          $drops--
          Record "dropped" $text
        } else {
          $draft += $text
        }
        continue
      }
      if ($begin.StartsWith($pending, $ordinal)) { break }
      $key = $pending[0]
      $pending = $pending.Substring(1)
      if ($key -eq $ESC) {
        $draft = ""
      } elseif ($key -eq [char]8 -or $key -eq [char]127) {
        if ($draft.Length) {
          $last = [Globalization.StringInfo]::ParseCombiningCharacters($draft)[-1]
          $draft = $draft.Remove($last)
        }
      } elseif ($key -eq "`r" -or $key -eq "`n") {
        $prompt = $draft.Trim()
        $draft = ""
        if (-not $prompt) { continue }
        if ($prompt -eq "exit") { exit 0 }
        if ($ignore) {
          Record "ignored" $prompt
          if ($replace) {
            $note = "Previous: $prompt"
            $draft = $prompt.Substring(0, [Math]::Min(16, $prompt.Length)) + " my new draft"
          }
        } else {
          Record "typed" $prompt
          $pending += Turn $prompt
          $note = "Done: " + $prompt.Split("`n")[0]
        }
      } else {
        $draft += $key
      }
    }
    Idle
  }
} finally {
  [void][NedTest.Console]::SetConsoleMode($in, $saved)
}
