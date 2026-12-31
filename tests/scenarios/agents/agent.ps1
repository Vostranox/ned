# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
param([string]$Log, [string]$Greeting)
. "$PSScriptRoot/console.ps1"

function Edit {
  if (-not $env:EDITOR) { Write-LogText "EDITED:<no `$EDITOR>`n"; return }
  $path = Join-Path ([IO.Path]::GetTempPath()) ("agent-prompt-" + [guid]::NewGuid().ToString("N") + ".md")
  [IO.File]::WriteAllBytes($path, [byte[]]@())
  $words = $env:EDITOR -split ' '
  $rest = @($words | Select-Object -Skip 1) + $path
  & $words[0] @rest
  $text = [IO.File]::ReadAllBytes($path)
  Write-LogText "EDITED:"
  Write-Log $text $text.Length
  Write-LogText "`n"
  if (-not (Test-Path -LiteralPath ($Log + ".hide"))) {
    [Console]::Out.Write("$ESC[2J$ESC[H$([char]0x25CF) Ready.`r`n`r`n$([char]0x276F) " + [Text.Encoding]::UTF8.GetString($text))
    [Console]::Out.Flush()
  }
  Remove-Item -LiteralPath $path
}

try {
  if ($Greeting) {
    $ErrorActionPreference = 'Stop'
    [Console]::Out.Write($Greeting)
    [Console]::Out.Flush()
    # The empty file tells the test the terminal is raw.
    Write-LogText ""
    while ($true) { Write-LogText (Read-Keys) }
  }
  [Console]::Out.Write("$ESC[?2004h$ESC]0;agent$([char]7)$ESC[2J$ESC[H$([char]0x25CF) Ready.`r`n`r`n$([char]0x276F) `r`n")
  [Console]::Out.Flush()
  $buffer = New-Object byte[] 4096
  $read = [uint32]0
  $line = New-Object Collections.Generic.List[byte]
  while ([NedTest.Console]::ReadFile($in, $buffer, $buffer.Length, [ref]$read, [IntPtr]::Zero) -and $read -gt 0) {
    Write-Log $buffer $read
    for ($i = 0; $i -lt $read; $i++) {
      $byte = $buffer[$i]
      if ($byte -eq 0x07) {
        Edit
      } elseif ($byte -eq 0x0D -or $byte -eq 0x0A) {
        if ([Text.Encoding]::UTF8.GetString($line.ToArray()).Trim() -eq "exit") { exit 0 }
        $line.Clear()
      } else {
        $line.Add($byte)
      }
    }
  }
} finally {
  [void][NedTest.Console]::SetConsoleMode($in, $saved)
}
exit 0
