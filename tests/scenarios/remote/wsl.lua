-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- WSL share paths support completion, directory listings, file watches and tools in the distribution.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
local distro = os.getenv("NED_TEST_WSL_DISTRO")
if t.lua [[ return ned.os ]] ~= "windows" or not distro or distro == "" then
  print("remote/wsl: needs Windows and NED_TEST_WSL_DISTRO")
  return
end
t.resize(120, 34)

local function wsl(line)
  return t.proc.run("wsl.exe", "-d", distro, "--exec", "/bin/sh", "-c", line)
end

local scratch = "/tmp/wsl-dir-scenario-" .. tostring(os.time())
t.eq(wsl("mkdir -p " .. scratch .. " && cd " .. scratch .. " && printf 'one\\n' > a.txt"
  .. " && chmod 0640 a.txt && chgrp \"$(id -gn)\" a.txt && ln a.txt hard && ln -s a.txt link"
  .. " && TZ=UTC0 touch -t 202010101200 a.txt").code, 0)

-- Use ping for the delay because Windows has no sleep command.
local function wait_for(ready, what, tries)
  for _ = 1, tries or 120 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("ping.exe", "-n", "1", "-w", "250", "192.0.2.1")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function shows(text)
  return t.screen():find(text, 1, true) ~= nil
end

local ok, err = pcall(function()
  for _, layout in ipairs({ "inline", "float" }) do
    for _, share in ipairs({ "//wsl.localhost/", [[\\wsl$\]] }) do
      t.lua(([[ ned.opt.prompt.layout = %q ]]):format(layout))
      t.keys "C-x C-f"
      t.type(share .. distro:sub(1, 2))
      wait_for(function()
        return shows(distro .. "/")
      end, layout .. " " .. share .. ": the distributions")
      for _ = 1, 2 do
        t.keys "DEL"
      end
      t.type(distro .. scratch .. "/a.")
      wait_for(function()
        return shows "a.txt"
      end, layout .. ": the distribution's files")
      t.keys "C-g"
    end
  end

  local function input()
    return t.lua "local s = ned.picker.session() return s and s.input or ''"
  end
  local function never_shows(text, what)
    for _ = 1, 16 do
      t.settle()
      t.ok(not shows(text), what .. "\n" .. t.screen())
      t.proc.run("ping.exe", "-n", "1", "-w", "250", "192.0.2.1")
    end
  end
  for _, layout in ipairs({ "inline", "list", "float" }) do
    t.lua(([[ ned.opt.prompt.layout = %q ]]):format(layout))
    t.keys "C-x C-f"
    t.type "/ws"
    wait_for(function()
      return shows "wsl:"
    end, layout .. ": the wsl method at the root")
    t.keys "TAB"
    t.eq(input(), "/wsl:", layout .. ": the method completed")
    t.type(distro:sub(1, 2))
    wait_for(function()
      return shows(distro .. ":")
    end, layout .. ": the distributions after /wsl:")
    t.keys "C-g"
  end
  t.keys "C-x C-f"
  t.type "C:/ws"
  never_shows("wsl:", "a drive's root offers no method")
  t.keys "C-g"
  t.lua(([[ ned.opt.wsl.hidden_distros = { %q } ]]):format(distro:upper()))
  for _, start in ipairs({ "/wsl:", "//wsl.localhost/", [[\\wsl$\]] }) do
    t.keys "C-x C-f"
    t.type(start .. distro:sub(1, 2))
    never_shows(distro, start .. ": the hidden distribution")
    t.keys "C-g"
  end
  t.lua [[ ned.opt.wsl.hidden_distros = {} ]]
  t.lua [[ ned.opt.prompt.layout = "float" ]]

  t.keys "C-x C-f"
  t.type("//wsl.localhost/" .. distro .. scratch .. "/")
  t.keys "RET"
  wait_for(function()
    return t.lua "return ned.view.current().buffer.mode" == "dir" and shows "link -> a.txt"
  end, "the distribution's directory rows")
  local owner = wsl("id -un").stdout:match("(%S+)")
  local group = wsl("id -gn").stdout:match("(%S+)")
  local day = tonumber(os.date("%d", 1602331200))
  local row = assert(t.screen():match("([^\n]*%.rw%-r%-%-%-%-%-[^\n]*a%.txt[^\n]*)"), t.screen())
  local size, user, grp, dd, month, year = row:match("%.rw%-r%-%-%-%-%- +(%d+) +(%S+) +(%S+) +(%d+) +(%a+) +(%d+)")
  t.eq(size, "4", row)
  t.eq(user, owner, row)
  t.eq(grp, group, row)
  t.eq(tonumber(dd), day, row)
  t.eq(month, "Oct", row)
  t.eq(year, "2020", row)
  t.ok(t.screen():match("lrwxrwxrwx +%- +[^\n]*link %-> a%.txt"), t.screen())

  t.keys "C-x C-f"
  t.type("//wsl.localhost/" .. distro .. scratch .. "/a.txt")
  t.keys "RET"
  wait_for(function()
    return t.buffer "a.txt" == "one\n"
  end, "the file")
  t.eq(wsl("printf 'two\\n' > " .. scratch .. "/a.txt").code, 0)
  wait_for(function()
    return t.buffer "a.txt" == "two\n"
  end, "the change made inside the distribution", 40)

  t.eq(wsl("cd " .. scratch .. " && printf 'first\\n' > v1 && printf 'second\\n' > v2 && ln -s v1 current").code, 0)
  t.keys "C-x C-f"
  t.type("//wsl.localhost/" .. distro .. scratch .. "/current")
  t.keys "RET"
  wait_for(function()
    return t.buffer "current" == "first\n"
  end, "the file the link names")
  t.eq(wsl("ln -sfn v2 " .. scratch .. "/current").code, 0)
  wait_for(function()
    return t.buffer "current" == "second\n"
  end, "the other file the link names now", 40)

  local function has(tool)
    return wsl("command -v " .. tool).code == 0
  end
  if has "git" and (has "fd" or has "fdfind") and has "rg" then
    t.lua [[ ned.opt.git.program = "C:/Program Files/Git/bin/git.exe" ]]
    local repo = scratch .. "/repo"
    t.eq(wsl("mkdir -p " .. repo .. " && cd " .. repo .. " && printf 'fn main() {}\\n' > main.rs"
      .. " && git init -q && git add . && git -c user.name=t -c user.email=t@t commit -qm first"
      .. " && printf 'fn other() {}\\n' >> main.rs && printf 'new\\n' > fresh.txt").code, 0)
    t.keys "C-x C-f"
    t.type("//wsl.localhost/" .. distro .. repo .. "/main.rs")
    t.keys "RET"
    wait_for(function()
      return t.lua "return ned.buffer.current().name" == "main.rs"
    end, "the repository's file")
    t.keys "M-x"
    t.type "git.status"
    t.keys "RET"
    wait_for(function()
      return t.lua "return ned.buffer.current().mode" == "git-status" and shows "Untracked files"
        and shows "Unstaged changes" and shows "master first"
    end, "the status buffer")
    t.keys "q"
    t.keys "M-x"
    t.type "file.find_project"
    t.keys "RET"
    t.type "fresh"
    wait_for(function()
      return shows "fresh.txt"
    end, "the project's files")
    t.keys "C-g"
    t.keys "M-x"
    t.type "grep.project"
    t.keys "RET"
    -- A slow WSL root lookup can outlast the input timeout and send early keys to main.rs.
    wait_for(function()
      return t.lua "local s = ned.picker.session() return s and s.picker" == "grep"
    end, "the project grep prompt")
    t.type "other"
    wait_for(function()
      t.expect_text("main.rs", "fn main() {}\nfn other() {}\n")
      return t.lua "local s = ned.picker.session() return s and s.current" == "main.rs:2:fn other() {}"
    end, "the search hit in main.rs")
    t.eq(input(), "other", "the whole query reached grep")
    t.keys "C-g"

    t.eq(wsl("printf 'fn caller() { other(); }\\n' > " .. repo .. "/caller.rs").code, 0)
    t.lua [[
      ned.opt.symbol.show = "buffer"
      local v = ned.view.current()
      v:set_selections({ v.buffer:pos { line = 2, col = 4 } })
    ]]
    t.keys "M-/"
    wait_for(function()
      return (t.buffer("references") or ""):find("1: fn caller() { other(); }", 1, true)
    end, "the reference in the distribution")
  else
    print("remote/wsl: no git, fd or rg in " .. distro .. ": the project's jobs are not tried")
  end
end)
wsl("rm -rf " .. scratch)
if not ok then
  error(err)
end
