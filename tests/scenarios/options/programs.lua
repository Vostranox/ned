-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc, watch

-- Configured executables and environment settings reach Git, language tools and archive previews.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local s = f:read("a")
  f:close()
  return s
end

local function has(text, want)
  t.ok(text:find(want, 1, true), ("no %q in\n%s"):format(want, text))
end

local windows = t.lua "return ned.os" == "windows"
local sep = windows and ";" or ":"
local function recorder(name, body)
  local log = t.file(name .. ".log", "")
  local path = t.file("bin/" .. name, ([[#!/bin/sh
{ printf 'argv:'; printf ' %%s' "$@"; printf '\n'
  printf 'PATH=%%s\nhttp_proxy=%%s\nHTTPS_PROXY=%%s\nno_proxy=%%s\n' %s "$http_proxy" %s "$no_proxy"
} >> %q
%s
]]):format(windows and '"$(cygpath -mp "$PATH")"' or '"$PATH"',
    windows and '"${HTTPS_PROXY:-$https_proxy}"' or '"$HTTPS_PROXY"', log, body or ""))
  if not body then return t.proc.script(path, "before_git"), log end
  t.proc.script(path)
  return path, log
end

local extra = t.file("extra/.keep", ""):match("^(.*)/%.keep$")
t.lua(([[
  ned.opt.net.proxy = { http = "proxy.test:3128", https = "socks5://proxy.test:1080", no_proxy = "localhost" }
  ned.opt.env.path_append = { %q }
]]):format(extra))

local git, git_log = recorder("my-git")
local home = os.getenv("HOME") or ""
local named = git
if home ~= "" and git:sub(1, #home + 1) == home .. "/" then
  named = "~" .. git:sub(#home + 1)
end
t.lua(([[ ned.opt.git.program = %q ]]):format(named))
local repo = t.git.fixture("demo")
t.open(repo .. "/a.txt")
t.keys "M-x git.status_dwim RET"
wait_for(function() return read(git_log):find("argv: .*status") end, "the recording git's status")
local ran = read(git_log)
has(ran, "http_proxy=http://proxy.test:3128\n")
has(ran, "HTTPS_PROXY=socks5://proxy.test:1080\n")
has(ran, "no_proxy=localhost\n")
t.ok(ran:find(sep .. extra:gsub("%p", "%%%0") .. "\n"), "PATH ends with env.path_append's directory\n" .. ran)
wait_for(function() return t.lua "return ned.buffer.current().mode" == "git-status" end, "the status buffer")

local old_git, old_log = recorder("old-git", [[
[ "$#" = 1 ] && [ "$1" = --version ] || exit 66
echo "git version 2.20.1"
]])
t.lua(([[ ned.opt.git.program = %q ]]):format(old_git))
t.open(repo .. "/a.txt")
t.keys "M-x git.status_dwim RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("git 2.20.1 is older than ned needs (2.39.0)", 1, true)
end, "the old Git diagnostic")
local _, calls = read(old_log):gsub("argv:", "")
t.eq(calls, 1, "only the version probe ran")
has(read(old_log), "argv: --version\n")
t.lua(([[ ned.opt.git.program = %q ]]):format(named))

local check, check_log = recorder("my-shellcheck", 'cat > /dev/null; echo "-:1:1: warning: recorded check"')
t.lua(([[ ned.opt.lsp.checker_programs = { ["sh-shellcheck"] = %q }
          ned.option.set("lsp.diagnostics", true) ]]):format(check))
t.file("script.sh", "echo hi\n")
t.open "script.sh"
wait_for(function() return read(check_log) ~= "" end, "the recording checker")
has(read(check_log), "argv: --format=gcc -\n")
wait_for(function()
  return t.lua [[ local d = ned.lsp.diagnostics.get(ned.buffer.current()) return d[1] and d[1].message ]] == "recorded check"
end, "the recorded diagnostic")
t.lua [[ ned.option.set("lsp.diagnostics", false) ]]

local server, server_log = recorder("my-pyls", "exec cat > /dev/null")
local rust, rust_log = recorder("rust-analyzer", "exec cat > /dev/null")
t.lua(([[
  ned.opt.env.path_prepend = { %q }
  ned.opt.lsp.server_programs = { python = { %q, "--stdio", "--verbose" }, rust = { "" } }
  ned.lsp.enable(true)
]]):format(rust:match("^(.*)/rust%-analyzer$"), server))
t.file("module.py", "x = 1\n")
t.open "module.py"
wait_for(function() return read(server_log) ~= "" end, "the recording server")
has(read(server_log), "argv: --stdio --verbose\n")
t.open(t.file("empty.rs", "fn main() {}\n"))
wait_for(function() return read(rust_log) ~= "" end, "an empty program falls back to rust-analyzer")
t.lua [[ ned.lsp.enable(false); ned.opt.env.path_prepend = {} ]]

local lister, lister_log = recorder("my-bsdtar", "printf 'first-member\\nsecond-member\\n'")
t.lua(([[ ned.opt.dir.archive_program = %q ]]):format(lister))
local dir = t.file("arch/pack.tar", "not really a tar\n"):match("^(.*)/pack%.tar$")
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
local listing = t.lua [[ local b = ned.window.current().buffer return b:text(0, b:len()) ]]
local at = listing:find(" pack.tar\n", 1, true)
t.ok(at, listing)
t.lua(("ned.window.current():set_selections({ %d })"):format(at))
t.keys "r"
local preview = wait_for(function()
  local text = t.buffer "preview: pack.tar"
  return text and text:find("second-member", 1, true) and text
end, "the archive's preview")
has(preview, "first-member\nsecond-member")
has((read(lister_log):gsub("\\", "/")), "argv: -tf " .. dir .. "/pack.tar\n")
