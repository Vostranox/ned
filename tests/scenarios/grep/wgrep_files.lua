-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc

-- Grep edits reuse buffers reached through symlinks and isolate errors to the affected rows.

local t = ned.test
t.area_keys()
local real = t.file("real/s.rs", "alpha\nbeta\ngamma\n")
local root = real:gsub("/real/s%.rs$", "")
local read_only = t.file("ro.rs", "alpha\n")
local top = t.file("top.rs", "top\n")
local split = t.file("real/split.rs", "alpha\ntag\ntag\n")
local format = t.file("format.rs", "alpha\ntag\ntag\n")
t.file("stale.rs", "fresh\n")
t.symlink(root .. "/real", root .. "/link", true)
t.eq(t.proc.run("/bin/chmod", "0444", read_only).code, 0)
local ok, err = t.config [[
  function define_rg(rows)
    local candidates = {}
    for i, text in ipairs(rows) do candidates[i] = { text = text } end
    ned.picker.define {
      name = "grep", prompt = "Rg: ", sort = "store",
      source = ned.source.static { name = "grep", category = "location", items = candidates },
    }
  end
  ned.command.define("test.rg", {
    doc = "Search with the rg picker.",
    run = function() ned.picker.open("grep") end,
  })
  ned.keymap.set("global", "<f5>", "test.rg")
  ned.keymap.set("prompt", "M-a", "prompt.export")
]]
t.ok(ok, err)

local function export(input, rows)
  t.lua(("define_rg { %s }"):format(table.concat(
    (function()
      local quoted = {}
      for i, row in ipairs(rows) do quoted[i] = ("%q"):format(row) end
      return quoted
    end)(),
    ", "
  )))
  t.keys "<f5>"
  t.type(input)
  t.keys "M-a"
  t.settle()
  t.keys "M-a"
  t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
end

local function before(needle)
  t.lua(([[
    local text = ned.buffer.current():text()
    ned.view.current():set_selections({ text:find(%q, 1, true) - 1 })
  ]]):format(needle))
end

local function on_disk(path)
  local read_ok, read_err = t.config(([[local f = io.open(%q, "rb"); on_disk = f:read("a"); f:close()]]):format(path))
  t.ok(read_ok, read_err)
  return t.lua "return on_disk"
end

local function buffers(prefix)
  return t.lua(([[
    local names = {}
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:sub(1, %d) == %q then names[#names + 1] = b.name end
    end
    table.sort(names)
    return table.concat(names, " ")
  ]]):format(#prefix, prefix))
end

t.open "real/s.rs"
t.lua [[ned.buffer.get("s.rs"):insert(11, "Z")]]
t.expect_text("s.rs", "alpha\nbeta\nZgamma\n")
t.open(top)
export("s", { "link/s.rs:1:alpha", "real/s.rs:2:beta", "link/s.rs:3:Zgamma" })
before "alpha"
t.type "X"
before "beta"
t.type "Y"
before "Zgamma"
t.type "W"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 3 edits"
t.eq(buffers "s.rs", "s.rs", "one buffer visits the file")
t.expect_text("s.rs", "Xalpha\nYbeta\nWZgamma\n")
t.eq(on_disk(real), "Xalpha\nYbeta\nWZgamma\n", "the user's buffer was saved")

export("rs:1", { "ro.rs:1:alpha", "gone/deep/x.rs:1:alpha", "top.rs:1:top", "stale.rs:1:stale" })
before "alpha"
t.type "X"
before "alpha\ntop"
t.type "Y"
before "top\n"
t.type "V"
before "stale\n"
t.type "W"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 1 edits, 3 refused"
t.expect_messages "ro.rs is not writable"
t.expect_messages "gone/deep/x.rs no longer exists"
t.expect_messages "stale.rs:1: the line changed since the search"
t.eq(on_disk(read_only), "alpha\n", "the read-only file is untouched")
t.eq(on_disk(top), "Vtop\n")
t.eq(buffers "ro.rs" .. buffers "x.rs" .. buffers "stale.rs", "", "no buffer stays")
t.eq(t.proc.run("/bin/test", "-e", root .. "/gone").code, 1, "no directory was made for the gone file")
t.eq(t.lua [[
  local marks = ned.decor.namespace("list-edit"):get(ned.buffer.get("grep: rs:1"))
  return #marks
]], 3, "the refused rows are marked")

export("top", { "top.rs:1:Vtop", "tools/bin/publish:1:echo top" })
before "Vtop"
t.type "U"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 1 edits"
t.eq(on_disk(top), "UVtop\n")

local function split_alpha()
  t.lua [[
    local b = ned.buffer.current()
    b:insert(b:text():find("alpha", 1, true), "\n")
  ]]
  t.keys "C-c C-c"
  t.settle()
  t.expect_echo "Applied 1 edits"
end

export("split", { "real/split.rs:1:alpha", "link/split.rs:3:tag" })
split_alpha()
t.ok(t.buffer("grep: split"):find("link/split.rs:4:tag", 1, true) ~= nil)
t.keys "M-a"
before "tag"
t.type "last "
t.keys "C-c C-c"
t.settle()
t.eq(on_disk(split), "a\nlpha\ntag\nlast tag\n", "the untouched alias follows the split")

t.lua [[
  ned.on("buffer.pre_save", function(ev)
    if ev.buffer.name == "format.rs" and ev.buffer:text():sub(1, 2) == "a\n" then
      ev.buffer:delete(1, 2)
    end
  end)
]]
export("rs", { "format.rs:1:alpha", "format.rs:2:tag", "top.rs:1:UVtop" })
split_alpha()
t.eq(on_disk(format), "alpha\ntag\ntag\n", "the formatter rejoined the line")
t.keys "M-a"
before "tag"
t.type "first "
before "UVtop"
t.type "ok "
t.keys "C-c C-c"
t.settle()
t.eq(on_disk(format), "alpha\nfirst tag\ntag\n", "the first duplicate follows the formatter's join")
t.eq(on_disk(top), "ok UVtop\n", "the other file remains editable")

-- A matching line does not authorize writing another file under the same name.
for _, name in ipairs { "alias", "replaced" } do
  local path = name .. ".rs"
  local old = t.file("old/" .. path, "same\noriginal\n")
  local new = t.file("new/" .. path, "same\nreplacement\n")
  local good = t.file(name .. "-good.rs", "safe\n")
  local shown = name == "alias" and "via/" or "old/"
  if name == "alias" then t.symlink(root .. "/old", root .. "/via", true) end
  t.open(top)
  export(name, { shown .. path .. ":1:same", name .. "-good.rs:1:safe" })
  before "same"
  t.type "X"
  before "safe"
  t.type "V"
  if name == "alias" then
    assert(os.remove(root .. "/via"))
    t.symlink(root .. "/new", root .. "/via", true)
  else
    assert(os.rename(old, old .. ".bak"))
    assert(os.rename(new, old))
    new, old = old, old .. ".bak"
  end
  t.keys "C-c C-c"
  t.settle()
  t.expect_echo "Applied 1 edits, 1 refused"
  t.expect_messages(path .. " changed since the search")
  t.eq(on_disk(old), "same\noriginal\n")
  t.eq(on_disk(new), "same\nreplacement\n")
  t.eq(on_disk(good), "Vsafe\n")
end

-- Command output uses the same protections as a picker export.
t.open(top)
t.proc.posix_shell()
local raw = t.file("raw.rs", "same\noriginal\n")
local next_file = t.file("next.rs", "same\nreplacement\n")
local safe = t.file("stable.rs", "safe\n")
-- Walking up from the linked directory reaches elsewhere, not the project root.
local decoy = t.file("walk.rs", "across\nroot\n")
local actual = t.file("elsewhere/walk.rs", "across\nother\n")
t.file("elsewhere/child/marker", "")
t.symlink(root .. "/elsewhere/child", root .. "/through", true)
t.open(decoy)
t.open(top)
t.lua [[
  raw_hits = ned.compile.run {
    command = "echo raw.rs:1:same; echo through/../walk.rs:1:across; echo real/../stable.rs:1:safe",
    mode = "results", buffer = "raw hits",
  }
]]
t.ok(t.proc.wait_idle(5000))
t.settle()
t.lua [[ned.view.current():set_buffer(raw_hits:buffer())]]
before "across\n"
t.keys "RET"
t.settle()
t.expect_echo_match "does not resolve to the normalized file"
t.eq(t.lua "return ned.buffer.current().name", "raw hits", "an open file cannot bypass the path check")
t.keys "M-a"
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
before "same\n"
t.type "X"
before "across\n"
t.type "Y"
before "safe\n"
t.type "V"
assert(os.rename(next_file, raw))
t.keys "C-c C-c"
t.settle()
t.eq(on_disk(raw), "same\nreplacement\n")
t.eq(on_disk(decoy), "across\nroot\n")
t.eq(on_disk(actual), "across\nother\n")
t.eq(on_disk(safe), "Vsafe\n")
t.expect_echo "Applied 1 edits, 2 refused"
t.expect_messages "through/../walk.rs does not resolve to the normalized file"

-- Renumbering local hits must leave unrelated hosts alone.
if t.ssh_runs("/ssh:testhost:/srv/host.rs") then
  local ssh = t.file("bin/ssh", [[#!/bin/sh
echo contacted > "$0.log"
exit 1
]])
  t.proc.script(ssh)
  t.lua(("ned.opt.env.path_prepend = { %q }"):format(ssh:match("^(.*)/ssh$")))
  t.open(top)
  t.file("host.rs", "alpha\n")
  export("host", { "host.rs:1:alpha", "/ssh:testhost:/srv/host.rs:1:other" })
  split_alpha()
  t.eq(t.proc.run("/bin/test", "-e", ssh .. ".log").code, 1, "no connection to another host")
  t.eq(t.lua [[return ned.list.items(ned.buffer.current()):count()]], 2)
end

-- Cancelling a save keeps untouched search hits usable.
local pending = t.file("cancel.rs", "alpha\nlast\n")
local other = t.file("cancel-other.rs", "unrelated\n")
local stale = t.file("cancel-stale.rs", "same\nold\n")
t.open(top)
t.lua [[
  ned.on("buffer.pre_save", function(ev)
    if ev.buffer.name == "cancel.rs" then
      saving_cancel = true
      ned.sleep(60000)
    end
  end)
]]
export("cancel", {
  "cancel.rs:1:alpha", "cancel.rs:2:last", "cancel-other.rs:1:unrelated", "cancel-stale.rs:1:same",
})
before "alpha"
t.type "first "
t.keys "C-c C-c"
for _ = 1, 200 do
  t.advance(10)
  if t.lua "return saving_cancel" then break end
end
t.ok(t.lua "return saving_cancel", "waiting for the save hook")
t.interrupt()
t.settle()
t.eq(on_disk(pending), "alpha\nlast\n")
t.expect_text("cancel.rs", "first alpha\nlast\n")
t.expect_echo "Applied 1 edits, 1 not saved"
-- A later edit still has to match the file that was searched.
assert(os.rename(t.file("replacement.rs", "same\nnew\n"), stale))
t.keys "M-a"
before "same\n"
t.type "X"
t.keys "C-c C-c"
t.settle()
t.expect_echo "Applied 0 edits, 1 refused"
t.expect_messages "cancel%-stale%.rs changed since the search"
t.eq(on_disk(stale), "same\nnew\n")
before "unrelated"
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.buffer.current().path", other, t.screen())
