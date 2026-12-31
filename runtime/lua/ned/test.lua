-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Helpers for ned.test scenarios.

local t = ...
local format, tostring, type = string.format, tostring, type

local function fail(fmt, ...)
  -- Level 3 points to the line in the scenario.
  error(format(fmt, ...), 3)
end

local function show(value)
  if type(value) == "string" then
    return format("%q", value)
  end
  return tostring(value)
end

function t.area_keys()
  local file = assert(io.open(t.root() .. "/tests/support/area-keys.lua", "rb"))
  t.file(t.lua "return ned.dirs.config" .. "/keys/area-keys.lua", file:read("a"))
  file:close()
  t.scheme "area-keys"
end

-- Show candidates beside the input, including before the first key.
function t.inline_prompts()
  t.lua [[
    ned.opt.prompt.layout = "inline"
    ned.opt.prompt.inline_reveal = "always"
  ]]
end

function t.key_example(name)
  local file = assert(io.open(t.root() .. "/examples/keys/" .. name .. ".lua", "rb"))
  local source = file:read("a")
  file:close()
  return source
end

function t.install_example_scheme(name)
  t.file(t.lua "return ned.dirs.config" .. "/keys/" .. name .. ".lua", t.key_example(name))
end

function t.guide_snippet(page, heading)
  local path = t.root() .. "/docs/guides/" .. page .. ".md"
  local file = assert(io.open(path, "r"))
  local matched, code = false, nil
  for line in file:lines() do
    if code and line == "```" then
      file:close()
      return table.concat(code, "\n") .. "\n"
    elseif code then
      code[#code + 1] = line
    elseif line:match("^## ") then
      matched = line == "## " .. heading
    elseif matched and line == "```lua" then
      code = {}
    end
  end
  file:close()
  error("Missing Lua example in " .. page .. ": " .. heading)
end

function t.documented_key(map, command)
  local reference = "\\<" .. map .. ">\\[" .. command .. "]"
  t.lua(("ned.message(%q)"):format(reference))
  local key = t.echo()
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, reference)
  return key
end

function t.expect_text(name, expected)
  local got = t.buffer(name)
  if got == nil then
    fail("no buffer named %s", show(name))
  end
  if got ~= expected then
    fail("buffer %s: expected %s, got %s", name, show(expected), show(got))
  end
end

function t.expect_echo(expected)
  local got = t.echo()
  if got ~= expected then
    fail("echo area: expected %s, got %s", show(expected), show(got))
  end
end

function t.expect_echo_match(pattern)
  local got = t.echo()
  if got == nil or not got:find(pattern) then
    fail("echo area: expected a match of %s, got %s", show(pattern), show(got))
  end
end

function t.expect_messages(pattern)
  local messages = t.buffer("Messages") or ""
  for line in messages:gmatch("[^\n]*") do
    if line:find(pattern) then
      return
    end
  end
  fail("Messages has no line matching %s:\n%s", show(pattern), messages)
end

function t.eq(got, expected, what)
  if got ~= expected then
    fail("%s: expected %s, got %s", what or "value", show(expected), show(got))
  end
end

function t.ok(condition, what)
  if not condition then
    fail("%s", what or "condition failed")
  end
end

local function on_windows()
  return package.config:sub(1, 1) == "\\"
end

local function native(path)
  return (path:gsub("/", "\\"))
end

function t.which(name)
  if on_windows() then
    local found = io.popen('where "' .. name .. '" 2>nul')
    for line in found:lines() do
      local path = line:gsub("\\", "/")
      -- System32's bash.exe launches WSL.
      if not path:lower():find("/windows/system32/bash%.exe$") then
        found:close()
        return path
      end
    end
    found:close()
    return nil
  end
  local found = io.popen("command -v '" .. name .. "' 2>/dev/null")
  local path = found:read("l")
  found:close()
  return path ~= "" and path or nil
end

function t.zoxide_fixture(dir)
  local script = t.file("bin/zoxide-fixture", [[#!/bin/sh
case "$1" in
  query)
    [ "$2" = --list ] && [ "$3" = --score ] || exit 2
    case "$#" in
      3) rows=rows ;;
      4) [ "$4" = --all ] || exit 2
         rows=rows-all ;;
      *) exit 2 ;;
    esac ;;
  add)
    [ "$#" = 2 ] || exit 2
    printf '%s\n' "$2" >> "$_ZO_DATA_DIR/added"
    exit $? ;;
  *) exit 2 ;;
esac
[ -s "$_ZO_DATA_DIR/$rows" ] || exit 1
cat "$_ZO_DATA_DIR/$rows"
]])
  local program = t.proc.script(script)
  t.lua(format([[ ned.opt.zoxide.program = %q; ned.env.set("_ZO_DATA_DIR", %q) ]], program, dir))
end

function t.optional(name)
  local path = t.which(name)
  if not path and t.lua [[ return ned.os ]] == "linux" then
    fail("%s is required on Linux", name)
  end
  return path
end

function t.git_bash()
  local root = t.proc.run("cygpath.exe", "-am", "/")
  t.eq(root.code, 0, "Git for Windows is required")
  return root.stdout:gsub("[/\r\n]+$", "") .. "/bin/bash.exe"
end

function t.line_bash()
  local bash = t.which "bash"
  if not bash then
    return nil
  end
  local version = io.popen("'" .. bash .. "' -c 'echo ${BASH_VERSINFO[0]}'")
  local major = tonumber(version:read("l") or "")
  version:close()
  -- READLINE_LINE requires Bash 4 or later.
  return major and major >= 4 and bash or nil
end

-- Start a shell early so slow disks don't delay the integration scripts.
function t.shell_scripts()
  t.lua [[ ned_test_first_shell = ned.terminal.open { name = "first", placement = "hidden" } ]]
  t.settle()
  t.lua [[ ned_test_first_shell:kill(); ned_test_first_shell = nil ]]
  t.settle()
end

function t.junction(link, target)
  local native_link = link:gsub("/", "\\")
  local native_target = target:gsub("/", "\\")
  t.eq(t.proc.run("cmd.exe", "/D", "/C", "mklink", "/J", native_link, native_target).code, 0, "junction")
end

function t.expect_eza(got, dir, dots, what, skip_dot)
  local header = "  " .. dir .. ":\n"
  if got:sub(1, #header) ~= header then
    fail("%s: expected the header %s, got %s", what, show(header), show(got))
  end
  if os.getenv("NED_SCENARIO_NO_EZA") == "1" then
    print(("%s: eza check skipped (NED_SCENARIO_NO_EZA=1)"):format(what))
    return
  end
  -- The trailing slash makes eza follow a directory symlink.
  local ok, eza = pcall(t.proc.run, "eza", dots and "-aalg" or "-alg", "--group-directories-first",
    "--no-quotes", "--color=never", dir .. "/")
  if not ok then
    fail("%s: eza is the oracle and is not on PATH (%s); set NED_SCENARIO_NO_EZA=1 to skip", what, tostring(eza))
  end
  if eza.code ~= 0 then
    fail("%s: eza exited %d: %s", what, eza.code, show(eza.stderr or ""))
  end
  local expected = header .. eza.stdout:gsub("\r\n", "\n"):gsub("([^\n]*)\n", "  %1\n")
  -- Ignore eza's extra column for extended attributes.
  local mode = "\n(  " .. ("[^\n]"):rep(10) .. ")"
  if expected:find(mode .. "@") then
    expected = expected:gsub(mode .. "[@ ]", "\n%1")
  end
  -- On Windows, eza lists `.` as the junction and ned lists its target.
  if skip_dot then
    local function drop(text)
      return (text:gsub("\n  [^\n]- %.\n", "\n", 1):gsub("\n  [^\n]- %. %-> [^\n]*\n", "\n", 1))
    end
    got, expected = drop(got), drop(expected)
  end
  if got ~= expected then
    fail("%s: expected %s, got %s", what, show(expected), show(got))
  end
end

function t.stat(path)
  t.lua(([[
    ned_test_stat = nil
    ned.spawn(function()
      local s = ned.fs.stat(%q)
      ned_test_stat = s and ("%%s %%d %%.9f %%o"):format(s.kind, s.size, s.mtime or 0, s.mode) or "none"
    end)
  ]]):format(path))
  for _ = 1, 1000 do
    t.settle()
    local got = t.lua "return ned_test_stat"
    if got == "none" then
      return nil
    elseif got then
      local kind, size, mtime, mode = got:match("^(%S+) (%d+) (%S+) (%d+)$")
      return { kind = kind, size = tonumber(size), mtime = tonumber(mtime), mode = mode }
    end
  end
  fail("ned.fs.stat(%s) gave no answer", show(path))
end

function t.mkdir(path)
  local ok
  if on_windows() then
    ok = os.execute(('if not exist "%s\\" mkdir "%s"'):format(native(path), native(path)))
  else
    ok = os.execute(("mkdir -p '%s'"):format(path))
  end
  if not ok then
    fail("mkdir %s failed", show(path))
  end
end

function t.copy_dir(from, to)
  local ok
  if on_windows() then
    ok = os.execute(('xcopy /E /I /Q /Y "%s" "%s" >nul'):format(native(from), native(to)))
  else
    t.mkdir(to:match("^(.*)/[^/]+$") or ".")
    ok = os.execute(("cp -r '%s' '%s'"):format(from, to))
  end
  if not ok then
    fail("cannot copy %s to %s", show(from), show(to))
  end
end

function t.symlink(target, link, dir)
  local ok
  if on_windows() then
    ok = os.execute(('mklink %s"%s" "%s" >nul'):format(dir and "/D " or "", native(link), native(target)))
  else
    ok = os.execute(("ln -s '%s' '%s'"):format(target, link))
  end
  if not ok then
    fail("no symbolic link %s -> %s", show(link), show(target))
  end
end

t.windows = on_windows()

function t.exe(name)
  return on_windows() and name .. ".exe" or name
end

function t.tmp()
  return (t.file("tmp/.keep", ""):match("^(.*)/%.keep$"))
end

function t.source(list)
  local parts = {}
  for i, item in ipairs(list) do
    parts[i] = format("%q", item)
  end
  return "{ " .. table.concat(parts, ", ") .. " }"
end

function t.script(sh, ps)
  if on_windows() then
    return { "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", ps }
  end
  return { "/bin/sh", "-c", sh }
end

function t.stand_in(script, ...)
  local argv
  if on_windows() then
    argv = { "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File",
      script .. ".ps1" }
  else
    argv = { "python3", "-I", script }
  end
  for _, arg in ipairs({ ... }) do
    argv[#argv + 1] = arg
  end
  return argv
end

local operators = { ["&"] = true, ["&&"] = true, ["|"] = true, ["||"] = true, [";"] = true, ["<"] = true,
  [">"] = true, [">>"] = true }

-- Quote embedded operators but leave standalone operators for the shell.
function t.command_line(argv)
  local words = {}
  for i, word in ipairs(argv) do
    if word:find("[%s\"'$`]") or word == "" or (word:find("[&|;<>()]") and not operators[word]) then
      word = on_windows() and ('"' .. word .. '"') or ("'" .. word:gsub("'", "'\\''") .. "'")
    end
    words[i] = word
  end
  return table.concat(words, " ")
end

function t.shell(prompt)
  if on_windows() then
    -- cmd needs $$ to display a literal dollar sign.
    t.lua(format("ned.env.set('PROMPT', %q)", (prompt:gsub("%$", "$$"))))
    return { "cmd.exe", "/D", "/K", "rem" }
  end
  t.lua(format("ned.env.set('PS1', %q)", prompt))
  return { "/bin/sh" }
end

function t.windows_user_shell()
  t.lua [[ ned.opt.terminal.shell = "powershell" ]]
  return ">"
end

-- The Windows recorder appends to the file. The Unix recorder truncates it.
function t.recorder(file, prefix, suffix)
  if on_windows() then
    return t.script("", t.recorder_ps(file, { prefix = prefix, suffix = suffix }))
  end
  local ready = (prefix or "") .. "ready" .. (suffix or "")
  return { "/bin/sh", "-c", format("stty raw -echo && printf '%s' && exec cat > '%s'", ready:gsub("\\e", "\\033"), file) }
end

function t.touch(path, stamp)
  local ok
  if on_windows() then
    ok = os.execute(([[powershell -NoProfile -NonInteractive -Command "(Get-Item -LiteralPath '%s').LastWriteTimeUtc = [DateTimeOffset]::FromUnixTimeSeconds(%d).UtcDateTime"]])
      :format(native(path), stamp))
  else
    ok = os.execute(("touch -t %s '%s'"):format(os.date("%Y%m%d%H%M.%S", stamp), path))
  end
  if not ok then
    fail("touch %s failed", show(path))
  end
end

function t.recorder_ps(file, opts)
  local function quoted(text)
    return "'" .. text:gsub("'", "''") .. "'"
  end
  local parts = { "&", quoted(t.root() .. "/tests/data/term/recorder.ps1"), "-File", quoted(file) }
  for _, arg in ipairs({ { "Prefix", opts.prefix }, { "Suffix", opts.suffix },
    { "Before", opts.before }, { "Then", opts["then"] } }) do
    if arg[2] then
      parts[#parts + 1] = "-" .. arg[1] .. " " .. quoted(arg[2])
    end
  end
  if opts.after_bytes then
    parts[#parts + 1] = "-AfterBytes " .. opts.after_bytes
  end
  return table.concat(parts, " ")
end

function t.processes_naming(path)
  if on_windows() then
    -- Match only the filename because paths can use either separator.
    local filter = ("Name <> 'powershell.exe' AND CommandLine LIKE '%%%s%%'"):format(path:match("[^/\\]+$"))
    local got = t.proc.run("powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
      ('@(Get-CimInstance Win32_Process -Filter "%s").Count'):format(filter))
    return tonumber((got.stdout or ""):match("%d+")) or 0
  end
  return select(2, (t.proc.run("pgrep", "-f", path).stdout or ""):gsub("%d+\n", ""))
end

function t.ssh_runs(name)
  if not on_windows() then
    return true
  end
  local why = "remote files over ssh are not supported on this platform yet"
  t.lua(format([[
    ned_test_ssh = nil
    ned.spawn(function()
      local ok, err = pcall(ned.buffer.visit, %q)
      ned_test_ssh = ok and "visited" or tostring(err)
    end)
  ]], name))
  for _ = 1, 500 do
    t.settle()
    local got = t.lua "return ned_test_ssh"
    if got then
      local said = got .. "\n" .. (t.buffer("Messages") or "")
      if not said:find(why, 1, true) then
        fail("a visit of %s on Windows: expected %s, got %s", show(name), show(why), show(said))
      end
      print(("%s: ssh runs on Unix only; on Windows ned says so"):format(name))
      return false
    end
  end
  fail("a visit of %s never ended", show(name))
end

function t.expect_root_helper_refused(helper)
  t.open(t.file("refused/secret.conf", "token = 1\n"))
  t.lua(format("ned.opt.files.root_helper = %q", helper))
  t.lua [[
    ned_test_root = nil
    ned.spawn(function()
      local ok, err = pcall(ned.command.run, "file.sudo_edit")
      ned_test_root = ok and "ran" or tostring(err)
    end)
  ]]
  local why = format("files.root_helper `%s` runs a Unix shell as root", helper)
  for _ = 1, 500 do
    t.settle()
    local got = t.lua "return ned_test_root"
    local said = (got or "") .. "\n" .. (t.echo() or "") .. "\n" .. (t.buffer("Messages") or "")
    if said:find(why, 1, true) then
      t.ok(not (t.lua "return ned.modeline.format()" or ""):find("sudo:", 1, true), "the buffer is not root's")
      print(("files.root_helper %s: a Unix shell as root; on Windows ned refuses it"):format(helper))
      return
    end
    if got then
      fail("file.sudo_edit with %s on Windows: expected %s, got %s", helper, show(why), show(said))
    end
  end
  fail("file.sudo_edit with %s never ended", helper)
end

function t.tar(bsd)
  if on_windows() then
    -- GNU tar treats a drive letter followed by a colon as a host.
    return ((os.getenv("SystemRoot") or "C:\\Windows") .. "\\System32\\tar.exe")
  end
  return bsd and "bsdtar" or "tar"
end

function t.readlink(path)
  local command
  if on_windows() then
    command = ([[powershell -NoProfile -NonInteractive -Command "(Get-Item -LiteralPath '%s' -Force).Target"]])
      :format(native(path))
  else
    command = ("readlink '%s'"):format(path)
  end
  local p = io.popen(command)
  local target = p:read("l")
  p:close()
  if on_windows() and target then
    target = target:gsub("\\", "/")
  end
  return target
end

function t.expect_stopped_within(interrupt, limit_ms)
  if not interrupt:fired() then
    fail("the %s never fired: the core was not busy", interrupt:key())
  end
  local ms = interrupt:ms()
  if ms > limit_ms then
    fail("%s stopped the core after %.1f ms (limit %d ms)", interrupt:key(), ms, limit_ms)
  end
  print(format("%s stopped the core after %.2f ms (limit %d ms)", interrupt:key(), ms, limit_ms))
end

function t.resize(cols, rows)
  t.ext("pointer", "resize", cols, rows)
end

-- Count from zero. Rows include the header and columns start at the text.
function t.click(spec)
  return t.ext("pointer", "click", spec or {})
end

function t.pointer(spec)
  spec = spec or {}
  return t.ext("pointer", spec.kind or "move", spec)
end
