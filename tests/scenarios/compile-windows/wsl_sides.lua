-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Commands in a WSL folder use the configured shell and map paths back to the same files.

local t = ned.test
t.scheme "ned-adv360"

local function in_folder(dir, distro, scratch)
  dir = (dir or ""):gsub("\\", "/")
  if dir:sub(-#scratch) ~= scratch then return false end
  local prefix = dir:sub(1, -#scratch - 1):lower()
  return prefix == "//wsl.localhost/" .. distro:lower() or prefix == "/wsl:" .. distro:lower() .. ":"
end

local mixed = "/tmp/wslsides.Ab12CD34ef"
for _, prefix in ipairs { [[\\WSL.localhost\Debian]], "/wsl:Debian:" } do
  t.ok(in_folder(prefix .. mixed, "debian", mixed), "the distribution name ignores case")
  t.ok(not in_folder(prefix .. mixed:lower(), "debian", mixed), "the Linux path keeps its case")
end

local distro = os.getenv("NED_TEST_WSL_DISTRO")
if t.lua [[ return ned.os ]] ~= "windows" or not distro or distro == "" then
  print("compile-windows/wsl_sides: needs Windows and NED_TEST_WSL_DISTRO")
  return
end
t.resize(150, 40)

local function wsl(line)
  return t.proc.run("wsl.exe", "-d", distro, "--exec", "/bin/sh", "-c", line)
end

local temp = wsl("mktemp -d /tmp/wslsides.AbXXXXXXXXXX")
t.eq(temp.code, 0, "created a private distribution folder")
local scratch = assert(temp.stdout:match("(/tmp/wslsides%.%w+)%s*$"))
t.eq(wsl("printf 'int main(void) { return x; }\\n' > " .. scratch .. "/bad.c").code, 0)
local folder = "/wsl:" .. distro .. ":" .. scratch
local backslashed = scratch:gsub("/", "\\")

-- Use ping for the delay because Windows has no sleep command.
local function net_use()
  return (t.proc.run("net.exe", "use").stdout or ""):gsub("\r", "")
end

local function wait_for(ready, what, tries)
  for _ = 1, tries or 240 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("ping.exe", "-n", "1", "-w", "250", "192.0.2.1")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function compilation()
  for _, name in ipairs(t.lua [[ local n = {} for _, b in ipairs(ned.buffer.list()) do n[#n + 1] = b.name end return n ]]) do
    if name:find("^compile") then
      return t.buffer(name) or ""
    end
  end
  return ""
end

local function compile(command)
  t.lua(([[ ned.compile.run { command = %q, cwd = %q } ]]):format(command, folder))
  local text
  wait_for(function()
    text = compilation()
    return text:find(command, 1, true) and text:find("\nCompilation ", 1, true)
  end, "the compilation of " .. command)
  return text
end

local function newest_terminal(after)
  local name
  wait_for(function()
    name = t.lua [[ local l = ned.terminal.list(); return #l > 0 and l[#l]:buffer().name or nil ]]
    return name and name ~= after
  end, "a new terminal")
  return name
end

local function check_git_wrapper(before)
  if wsl("command -v git").code ~= 0 then
    print("compile-windows/wsl_sides: no git in " .. distro .. ", skipping the Git wrapper check")
    return
  end
  local repo = scratch .. "/worktree"
  t.eq(wsl("git init -q " .. repo .. " && echo new > " .. repo .. "/here.txt").code, 0)
  local share = "//wsl.localhost/" .. distro .. repo
  local wrapper = t.proc.script(t.file("share-git", ":"), "before_git")
  t.ok(wrapper:match("%.cmd$"), wrapper)
  -- Windows Git can see a different owner for the worktree created inside WSL.
  for _, program in ipairs { wrapper, (wrapper:gsub("%.cmd$", "")) } do
    t.lua(([[
      root, status = nil, nil
      ned.spawn(function()
        local opts = { cwd = %q }
        root = ned.job.run({ %q, "-c", "safe.directory=*", "rev-parse", "--show-toplevel" }, opts)
        status = ned.job.run({ %q, "-c", "safe.directory=*", "status", "--porcelain" }, opts)
      end)
    ]]):format(share, program, program))
    wait_for(function() return t.lua "return status ~= nil" end, program)
    t.eq(t.lua "return root.code", 0, t.lua "return root.stderr")
    local top = t.lua "return root.stdout"
    t.eq(top:gsub("\\", "/"):gsub("%s+$", ""):sub(-#repo), repo, top)
    t.eq(t.lua "return status.code", 0, t.lua "return status.stderr")
    t.eq(t.lua "return status.stdout", "?? here.txt\n")
  end
  wait_for(function() return net_use() == before end, "the Git wrapper's drive letter to go")
end

local ok, err = pcall(function()
  local before = net_use()
  check_git_wrapper(before)

  local text = compile("echo %CD%")
  t.ok(text:find("\n%u:" .. backslashed:gsub("%p", "%%%0") .. "\n"), "cmd runs in the folder (a drive letter): " .. text)
  t.ok(text:find("Compilation finished", 1, true), text)
  t.ok(not text:find("not found", 1, true), "no path to cmd handed to sh: " .. text)
  text = compile("dir /b")
  t.ok(text:find("\nbad.c", 1, true), "dir lists the WSL folder: " .. text)
  text = compile("wsl -d " .. distro .. " pwd")
  t.ok(text:find("\n" .. scratch .. "\n", 1, true), "wsl -d starts in the folder's Linux path: " .. text)
  t.ok(not text:find("WSL's default", 1, true), "no hint when the line names the distribution: " .. text)
  local listing = (t.proc.run("wsl.exe", "-l", "-v").stdout or ""):gsub("%z", "")
  local default = listing:match("%*%s*(%S+)") or ""
  if default:lower() ~= distro:lower() then
    text = compile("wsl pwd")
    t.eq(text:match("^[^\n]*"),
      ("wsl runs %s (WSL's default); this folder is in %s: use wsl -d %s"):format(default, distro, distro),
      "the first line points out the default: " .. text)
    t.ok(text:find("'wsl pwd'", 1, true) and not text:find("\n" .. scratch .. "\n", 1, true),
      "the line ran as typed, in the default: " .. text)
  else
    text = compile("wsl pwd")
    t.ok(text:find("\n" .. scratch .. "\n", 1, true), "the default's folder: plain wsl starts there: " .. text)
  end
  -- PowerShell starts in the share, so wsl.exe needs no --cd.
  t.lua [[ ned.opt.shell.program = "powershell.exe" ]]
  text = compile("wsl -d " .. distro .. " pwd")
  t.lua [[ ned.opt.shell.program = "" ]]
  t.ok(text:find("\n" .. scratch .. "\n", 1, true), "PowerShell: wsl -d starts in the folder: " .. text)
  text = compile("wsl -d " .. distro .. " sh -c \"echo $PWD/bad.c:1:29: error: x undeclared; exit 1\"")
  t.ok(text:find("exited abnormally with code 1", 1, true), text)
  t.keys "M-g n"
  wait_for(function()
    return t.lua "return ned.view.current().buffer.name" == "bad.c"
  end, "the Linux path's link")
  local path = t.lua "return ned.view.current().buffer.path"
  t.eq(path:gsub("\\", "/"), folder .. "/bad.c", "the link leads to the WSL file")
  t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
  text = compile("echo %CD%\\bad.c(1): error C2065: 'x': undeclared identifier& exit 1")
  t.ok(text:find("exited abnormally with code 1", 1, true), text)
  t.keys "M-g n"
  wait_for(function()
    return t.lua "return ned.view.current().buffer.name" == "bad.c"
  end, "the drive letter's link")
  path = t.lua "return ned.view.current().buffer.path"
  t.eq(path:gsub("\\", "/"), folder .. "/bad.c", "the letter's link leads to the WSL file")
  t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
  t.eq(net_use(), before, "the letters went with their jobs")
  -- A killed cmd cannot release its mapped drive.
  t.lua(([[ ned.compile.run { command = "echo started& ping -n 60 127.0.0.1", cwd = %q } ]]):format(folder))
  wait_for(function()
    return compilation():find("\nPinging", 1, true) ~= nil
  end, "the long compile")
  t.lua [[ ned.spawn(function() ned.command.run("compile.kill") end) ]]
  wait_for(function()
    return compilation():find("\nCompilation ", 1, true) ~= nil
  end, "the stopped compile")
  wait_for(function()
    return net_use() == before
  end, "the stopped compile's letter to go (" .. net_use() .. ")", 40)
  text = compile("nosuchcommand-xyz")
  t.ok(text:find("is not recognized", 1, true) and text:find("exited abnormally", 1, true),
    "a failing command says so: " .. text)

  t.lua [[ ned.opt.wsl.run_inside = { "git", "search", "lsp", "index", "compile", "shell", "terminal" } ]]
  text = compile("pwd && echo inside-$((6*7))")
  t.ok(text:find("\n" .. scratch .. "\ninside-42\n", 1, true), "the distribution's sh: " .. text)
  t.ok(text:find("Compilation finished", 1, true), text)
  t.lua [[ ned.opt.wsl.run_inside = { "git", "search", "lsp", "index" } ]]

  if t.term.engine() ~= "ghostty" then
    print("compile-windows/wsl_sides: this build has no terminal engine")
    return
  end
  t.lua(([[ ned.spawn(function() ned.command.run("shell.async_run", { { command = "echo shell-at %%CD%%", cwd = %q } }) end) ]]):format(folder))
  local shell = newest_terminal()
  t.ok(t.term.wait_screen(shell, backslashed, 30000), "the async shell runs on Windows in the folder")
  if default:lower() ~= distro:lower() then
    t.lua(([[ ned.spawn(function() ned.command.run("shell.async_run", { { command = "wsl echo shell-wsl", cwd = %q } }) end) ]]):format(folder))
    shell = newest_terminal(shell)
    wait_for(function()
      return t.screen():find("this folder is in " .. distro .. ": use wsl -d " .. distro, 1, true) ~= nil
    end, "the async shell's hint in the echo area")
  end
  t.lua [[ ned.opt.wsl.run_inside = { "shell" } ]]
  t.lua(([[ ned.spawn(function() ned.command.run("shell.async_run", { { command = "echo inside-shell $(pwd)", cwd = %q } }) end) ]]):format(folder))
  shell = newest_terminal()
  t.ok(t.term.wait_screen(shell, "inside-shell " .. scratch, 30000), "moved inside: the distribution's sh")

  t.lua [[ ned.opt.terminal.shell = "cmd.exe" ]]
  local cmd_term = t.lua(([[ return ned.terminal.open { cwd = %q, placement = "window" }:buffer().name ]]):format(folder))
  t.ok(t.term.wait_screen(cmd_term, backslashed .. ">", 30000), "cmd in the folder")
  wait_for(function()
    local dir = t.lua(([[ for _, b in ipairs(ned.buffer.list()) do if b.name == %q then return b.dir end end ]]):format(cmd_term))
    return in_folder(dir, distro, scratch)
  end, "cmd's folder as the share names it")
  t.lua(([[ for _, b in ipairs(ned.buffer.list()) do if b.name == %q then ned.spawn(function() b:kill() end) end end ]]):format(cmd_term))
  t.lua [[ ned.opt.terminal.shell = "" ]]
  wait_for(function()
    return net_use() == before
  end, "the cmd terminal's letter to go", 40)

  t.lua [[ ned.opt.wsl.run_inside = { "git", "search", "lsp", "index" } ]]
  local term = t.lua(([[ return ned.terminal.open { cwd = %q, placement = "window" }:buffer().name ]]):format(folder))
  t.ok(t.term.wait_screen(term, "PS ", 30000) or t.term.wait_screen(term, ">", 1000), "Windows' shell starts")
  t.type "echo \"at $((Get-Location).Path)\""
  t.keys "RET"
  t.ok(t.term.wait_screen(term, "wsl.localhost\\" .. distro .. backslashed, 30000), "Windows' shell in the share")
  t.lua [[ ned.opt.wsl.run_inside = { "terminal" } ]]
  term = t.lua(([[ return ned.terminal.open { cwd = %q, placement = "window" }:buffer().name ]]):format(folder))
  t.type "echo at-$(pwd)"
  t.keys "RET"
  t.ok(t.term.wait_screen(term, "at-" .. scratch, 30000), "moved inside: the login shell in the folder")
  t.lua [[ ned.opt.wsl.run_inside = { "git", "search", "lsp", "index" } ]]

  local function visit_folder()
    t.lua(([[ ned.spawn(function() ned.dir.open(%q) end) ]]):format(folder))
    wait_for(function()
      return t.lua [[ return ned.window.current().buffer.mode ]] == "dir" and t.screen():find("bad.c", 1, true) ~= nil
    end, "the folder's listing")
  end

  t.lua(("ned.opt.terminal.shell = %q"):format(t.command_line { t.git_bash() }))
  for _, side in ipairs { "windows", "distro" } do
    visit_folder()
    t.lua("ned.opt.wsl.run_inside = " .. (side == "windows" and "{}" or "{ 'terminal' }"))
    local previous = newest_terminal()
    t.lua [[ ned.spawn(function() ned.command.run("terminal.new_here") end) ]]
    term = newest_terminal(previous)
    t.type [[sh -c 'case $(uname -s) in Linux) side=distro;; *) side=windows;; esac; test -f bad.c && echo running-$side-here']]
    t.keys "RET"
    t.ok(t.term.wait_screen(term, "running-" .. side .. "-here", 30000), "new_here in the WSL folder on " .. side)
  end
  t.lua [[ ned.opt.terminal.shell = ""; ned.opt.wsl.run_inside = { "git", "search", "lsp", "index" } ]]

  visit_folder()
  local before = t.lua [[ local l = ned.terminal.list(); return #l > 0 and l[#l]:buffer().name or nil ]]
  t.lua [[ ned.spawn(function() ned.command.run("terminal.new_wsl") end) ]]
  wait_for(function()
    return t.screen():find("WSL distribution", 1, true) ~= nil
  end, "the distributions' prompt")
  t.keys "RET"
  term = newest_terminal(before)
  t.type "echo wsl-at-$(pwd)"
  t.keys "RET"
  t.ok(t.term.wait_screen(term, "wsl-at-" .. scratch, 30000), "the distribution's shell in the folder")
end)
wsl("rm -rf " .. scratch)
if not ok then
  error(err, 0)
end
