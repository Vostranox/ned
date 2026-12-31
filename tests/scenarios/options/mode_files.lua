-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- File globs override built-in mode detection, including on the first visit to a trusted project.

local t = ned.test
t.scheme "ned-adv360"

local function mode_of(path)
  t.open(path)
  t.settle()
  return t.lua(("return ned.buffer.get(%q).mode"):format(path:match("[^/]+$")))
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

t.file("build.sh.in", 'echo "$srcdir"\n')
t.eq(mode_of "build.sh.in", "bash", "a shell template takes priority over a folded BUILD.* match")
t.lua [[ ned.filetype.add { glob = "setup.sh", mode = "text" } ]]
t.file("setup.sh.in", 'echo "$srcdir"\n')
t.eq(mode_of "setup.sh.in", "text", "other templates still use rules for the stripped filename")
t.file("plain.h", "int x;\n")
t.eq(mode_of "plain.h", "c", "a C header is C by default")

t.lua [[ ned.opt.mode.files = { ["*.h"] = "cpp", ["*.conf"] = "no-such-mode", ["*.tool"] = "cpp" } ]]
t.eq(t.lua "return ned.buffer.current().mode", "c", "the open buffer keeps its mode")
t.file("other.h", "int y;\n")
t.eq(mode_of "other.h", "cpp", "the option names the mode of a new visit")
t.file("Notes.H", "int z;\n")
t.eq(mode_of "Notes.H", "cpp", "ignoring case after the exact match, as auto-mode-case-fold")
t.file("cookie.h", "/* -*- mode: c -*- */\nint w;\n")
t.eq(mode_of "cookie.h", "c", "the file's own cookie wins")
t.file("x.conf", "a = 1\n")
t.ok(mode_of "x.conf" ~= "no-such-mode", "an unknown mode leaves the file to the built-in detection")
t.file("plain.tool", "int t;\n")
t.eq(mode_of "plain.tool", "cpp", "a glob of the global value")
t.file("build.tool", "#!/usr/bin/env python3\nprint(1)\n")
t.eq(mode_of "build.tool", "python", "the `#!` interpreter comes before the global value, as in Emacs")

t.file("proj/.project", "")
local dir = t.file("proj/inner.h", "int v;\n"):match("^(.*)/inner%.h$")
t.lua(([[ ned.option.set("mode.files", { ["*.h"] = "c" }, { project = %q }) ]]):format(dir))
t.eq(mode_of(dir .. "/inner.h"), "c", "the project's value")
local outer = t.file("outer.h", "int u;\n")
t.eq(mode_of(outer), "cpp", "the global value outside the project")

local fresh = t.file("fresh/.project", ""):match("^(.*)/%.project$")
t.lua(([[ ned.option.set("mode.files", { ["*.h"] = "c" }, { project = %q }) ]]):format(fresh))
t.eq(mode_of(t.file("fresh/src/lib/deep.h", "int d;\n")), "c", "the project's value below its root")
t.eq(mode_of(t.file("fresh/src/lib/again.h", "int a;\n")), "c", "and for the next file there")
local script = t.file("fresh/tools/run.h", "#!/usr/bin/env python3\nprint(2)\n")
t.eq(mode_of(script), "c", "the project's value comes before the interpreter")

t.file("trusted/.project", "")
t.file("trusted/.ned/project.toml", 'format = 1\n\n[options]\n"mode.files" = { "*.h" = "c" }\n')
local early = t.file("trusted/early.h", "int e;\n")
local root = early:match("^(.*)/early%.h$")
local function untrusted()
  return t.lua(("local p = ned.project.info(%q) return p and #p.untrusted"):format(root))
end
t.eq(mode_of(early), "cpp", "untrusted: the global value")
wait_for(function() return untrusted() == 1 end, "the project's untrusted settings")
wait_for(function() return t.screen():find("Trust .ned/project.toml of trusted?", 1, true) end, "the question")
t.keys "M-y"
t.eq(untrusted(), 0, "trusted")
local below = t.file("trusted/src/lib/below.h", "int b;\n")
t.eq(mode_of(below), "c", "the trusted project's value below its root")
t.eq(mode_of(early), "cpp", "the buffer visited before the trust keeps its mode")
