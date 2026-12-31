# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# ConPTY drops CSI u, so ned sends the PSReadLine shortcuts as Win32 key events.

if (-not $global:__ned_integrated) {
  $global:__ned_integrated = $true
  $global:__ned_ran = $false
  $global:__ned_input = $env:NED_SHELL_INPUT_FILE
  $global:__ned_serial = ''
  Remove-Item Env:NED_SHELL_INPUT_FILE -ErrorAction SilentlyContinue
  $global:__ned_err = $null
  $global:__ned_prompt = $function:prompt
  $global:__ned_esc = [string][char]27
  $global:__ned_bel = [string][char]7

  # Save $? and $LASTEXITCODE first. A failed cmdlet adds an error record but can leave
  # a stale native exit code. Restore $? for the user's prompt.
  function global:prompt {
    $ok = $?
    $code = $global:LASTEXITCODE
    $e = $global:__ned_esc
    $a = $global:__ned_bel
    $marks = ''
    if ($global:__ned_ran) {
      $global:__ned_ran = $false
      $status = 0
      if (-not $ok) {
        $status = 1
        if ($code -is [int] -and $code -ne 0 -and [object]::ReferenceEquals($global:Error[0], $global:__ned_err)) {
          $status = $code
        }
      }
      # The user's prompt may run slow hooks before returning its text.
      [Console]::Write("$e]133;D;$status$a")
    }
    $loc = $ExecutionContext.SessionState.Path.CurrentLocation
    if ($loc.Provider.Name -eq 'FileSystem') {
      $dir = $loc.ProviderPath
      if (-not $dir.StartsWith('/')) { $dir = '/' + $dir }
      $marks += "$e]7;kitty-shell-cwd://$dir$a"
    }
    if (-not $global:__ned_keys -or $function:PSConsoleHostReadLine -ne $global:__ned_read_wrapper) { __ned_bind_keys }
    if (-not $ok) { Write-Error '' -ErrorAction Ignore }
    $text = ''
    if ($global:__ned_prompt) { $text = -join @(& $global:__ned_prompt) }
    if (-not $text) { $text = 'PS ' + $loc + '> ' }
    "$marks$e]133;A$a$text$e]133;B$a"
  }

  $global:__ned_marked_prompt = $function:prompt

  function global:__ned_write_input($request) {
    $line = $null
    $cursor = 0
    [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
    $parts = "$request`n" + $line.Substring(0, $cursor) + [char]0 + $line.Substring($cursor) + [char]0
    [IO.File]::WriteAllText($global:__ned_input, $parts, $global:__ned_utf8)
  }

  # Closing the editor can withdraw a preview while its key is in ConPTY.
  # Open once and let ned delete the file while we finish reading it.
  function global:__ned_read_draft($request) {
    $file = "$global:__ned_input.draft.$request"
    $share = [IO.FileShare]::Read -bor [IO.FileShare]::Delete
    $count = $global:Error.Count
    if ($count) { $oldest = $global:Error[-1] }
    try {
      $stream = [IO.File]::Open($file, [IO.FileMode]::Open, [IO.FileAccess]::Read, $share)
    } catch [IO.FileNotFoundException] {
      # PowerShell can record a wrapper around the caught exception. Remove only
      # that error and put back the oldest record if the history was full.
      if ($global:Error.Count -and [object]::ReferenceEquals(
          $global:Error[0].Exception.GetBaseException(), $_.Exception.GetBaseException())) {
        $global:Error.RemoveAt(0)
        if ($global:Error.Count -lt $count) { [void]$global:Error.Add($oldest) }
      }
      return
    }
    $reader = [IO.StreamReader]::new($stream, $global:__ned_utf8)
    try {
      return $reader.ReadToEnd()
    } finally {
      $reader.Dispose()
    }
  }

  function global:__ned_bind_keys {
    if (-not (Get-Module PSReadLine)) { return }
    $global:__ned_keys = $true
    $global:__ned_readline = $function:PSConsoleHostReadLine
    if ($global:__ned_readline) {
      function global:PSConsoleHostReadLine {
        # A theme may have replaced and drawn the prompt already. Mark input now and rewrap it.
        if ($function:prompt -ne $global:__ned_marked_prompt) {
          $global:__ned_prompt = $function:prompt
          Set-Item Function:global:prompt $global:__ned_marked_prompt
          $global:__ned_ran = $false
          [Console]::Write("$($global:__ned_esc)]133;D$($global:__ned_bel)$($global:__ned_esc)]133;B$($global:__ned_bel)")
        }
        $line = & $global:__ned_readline
        if ($line -and $line.Trim()) {
          $global:__ned_ran = $true
          $global:__ned_err = $global:Error[0]
          $mark = '133;C'
          if ($line.Length -le 1000) {
            $encoded = [Uri]::EscapeDataString($line)
            if ($encoded.Length -le 4000) { $mark += ";cmdline_url=$encoded" }
          }
          [Console]::Write("$($global:__ned_esc)]$mark$($global:__ned_bel)")
        }
        $line
      }
      $global:__ned_read_wrapper = $function:PSConsoleHostReadLine
    }
    $console = $PSVersionTable.PSEdition -eq 'Desktop' -or $IsWindows
    if (-not $console -or -not $global:__ned_input) { return }
    $global:__ned_utf8 = New-Object Text.UTF8Encoding $false

    $report = {
      $request = $global:__ned_serial
      $global:__ned_serial = ''
      if (-not $request) { return }
      __ned_write_input $request
      $items = [Microsoft.PowerShell.PSConsoleReadLine]::GetHistoryItems()
      $sb = New-Object Text.StringBuilder
      [void]$sb.Append("$request`nnul`n")
      $n = 0
      for ($i = $items.Count - 1; $i -ge 0 -and $n -lt 1000; $i--, $n++) {
        [void]$sb.Append($items[$i].CommandLine).Append([char]0)
      }
      [void]$sb.Append([char]0).Append([char]0)
      [IO.File]::WriteAllText("$global:__ned_input.history", $sb.ToString(), $global:__ned_utf8)
    }
    $set = {
      $request = $global:__ned_serial
      $global:__ned_serial = ''
      if (-not $request) { return }
      $draft = __ned_read_draft $request
      if (-not $draft) { return }
      $parts = $draft.Split([char]0)
      if ($parts.Length -ne 4 -or $parts[0] -ne [string]$request -or $parts[3].Length) { return }
      $line = $null
      $cursor = 0
      [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
      [Microsoft.PowerShell.PSConsoleReadLine]::Replace(0, $line.Length, $parts[1] + $parts[2])
      [Microsoft.PowerShell.PSConsoleReadLine]::SetCursorPosition($parts[1].Length)
      __ned_write_input $request
    }
    $modes = @(@{})
    if ((Get-PSReadLineOption).EditMode -eq 'Vi') { $modes = @(@{ ViMode = 'Insert' }, @{ ViMode = 'Command' }) }
    $digit = {
      param($key)
      $global:__ned_serial += [string]([int]$key.Key - [int][ConsoleKey]::F12)
    }
    foreach ($mode in $modes) {
      Set-PSReadLineKeyHandler @mode -Chord 'Ctrl+Alt+Shift+F11' -ScriptBlock { $global:__ned_serial = '' }
      foreach ($n in 12..21) {
        Set-PSReadLineKeyHandler @mode -Chord "Ctrl+Alt+Shift+F$n" -ScriptBlock $digit
      }
      Set-PSReadLineKeyHandler @mode -Chord 'Ctrl+Alt+Shift+F24' -ScriptBlock $report
      Set-PSReadLineKeyHandler @mode -Chord 'Ctrl+Alt+Shift+F22' -ScriptBlock $set
      Set-PSReadLineKeyHandler @mode -Chord 'Ctrl+Alt+Shift+F23' -Function AcceptLine
    }
    # These files signal input support and request console key events.
    [IO.File]::WriteAllText("$global:__ned_input.console", '', $global:__ned_utf8)
    [IO.File]::WriteAllText($global:__ned_input, '', $global:__ned_utf8)
  }
}
