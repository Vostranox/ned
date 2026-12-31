-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Repeat groups follow the effective bindings and expire after the configured timeout.
-- ext: pointer

local t = ned.test
t.area_keys()

local ok, err = t.config [[
hits, grown, shrunk = 0, 0, 0
ned.keys.set("global", "C-M-s", function() hits = hits + 1 end, { repeats = true })
local function grow() grown = grown + 1 end
local function shrink() shrunk = shrunk + 1 end
ned.command.define("user.grow", { doc = "Grow by ten.", run = function() grown = grown + 10 end })
ned.keys.set("global", "<f5>", grow)
ned.keys.set("global", "C-c -", shrink)
ned.keys.repeats { ["<f6>"] = grow, ["<f7>"] = shrink, ["<f8>"] = "user.grow" }
ned.keys.repeats { ["N"] = ned.cmd.locus.next }
ned.keys.set("global", "C-=", ned.cmd.ui.text_scale_adjust, { repeats = false })
ned.keys.set("global", "C-+", ned.cmd.ui.text_scale_adjust)
ned.keys.set("global", "C-x ,", ned.cmd.locus.next, { repeats = false })
other = 0
ned.keys.set("global", "<f9>", function() other = other + 1 end)
]]
t.ok(ok, tostring(err))

t.eq(t.lua [[return ned.keymap.get("global", "C-M-s").repeats]], true)
t.keys "C-M-s"
t.expect_echo "Repeat with s"
t.keys "s s"
t.eq(t.lua "return hits", 3, "C-M-s s s")
t.keys "<f9>"
t.eq(t.lua "return other", 1, "another key runs its own command")
t.ok(not (t.echo() or ""):find("Repeat", 1, true), "the repeat ended")

t.keys "<f5>"
t.expect_echo "Repeat with <f6>, <f7>, <f8>"
t.keys "<f6> <f7> <f8> <f6>"
t.eq(t.lua "return grown", 13)
t.eq(t.lua "return shrunk", 1)
t.keys "<f9> <f6>"
t.eq(t.lua "return other", 2, "another key runs its own command")
t.eq(t.lua "return grown", 13, "and ends the group")
t.keys "C-c - <f6>"
t.eq(t.lua "return shrunk", 2)
t.eq(t.lua "return grown", 14, "C-c - starts the same group")
t.keys "C-g <f6>"
t.eq(t.lua "return grown", 14, "C-g ended it")

t.keys "M-x user.grow RET"
t.ok(not (t.echo() or ""):find("Repeat", 1, true), "no repeat after M-x")
t.eq(t.lua "return grown", 24)
t.keys "<f6>"
t.eq(t.lua "return grown", 24, "no group after M-x")

-- Text scaling also starts its group by name. In insert state only the key that ends it types text.
t.lua [[ ned.modal.enter("insert") ]]
t.keys "M-x ui.text_scale_adjust RET"
t.expect_echo "Text scale 110% [Repeat with +, -, 0, =]"
t.keys "- -"
t.expect_echo "Text scale 90% [Repeat with +, -, 0, =]"
t.keys "0"
t.expect_echo "Text scale 100% [Repeat with +, -, 0, =]"
t.keys "x"
t.expect_text("scratch", "x")
t.expect_echo(nil)

local function runs(keys)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(keys))
end
t.keys "M-g p"
t.eq(runs "n", "locus.next", "M-g p: the key files' group")
t.eq(runs "M-p", "locus.previous")
t.keys "C-g M-g n"
t.eq(runs "N", "locus.next", "M-g n: init.lua's group")
t.ok(runs "p" ~= "locus.previous", "which holds N alone")
t.keys "C-g C-x ,"
t.ok(runs "n" ~= "locus.next", "C-x , starts no repeat")

t.keys "C-="
t.expect_echo "Text scale 110%"
t.keys "C-+"
t.expect_echo "Text scale 120% [Repeat with +, -, 0, =]"
t.keys "0"

t.keys "C-h k C-M-s"
local page = t.buffer "Help" or ""
t.ok(page:find("Then `s` runs it again", 1, true), page)
t.keys "C-h k <f5>"
page = t.buffer "Help" or ""
t.ok(page:find("its repeat group's keys work alone, set in init.lua:8: `<f6>`", 1, true), page)

local sheet = t.lua "return ned.keys.reference()"
t.ok(sheet:find("## Repeat groups", 1, true), sheet)
t.ok(sheet:find("### After `locus.next`\n", 1, true), sheet)
t.ok(sheet:find("### After `locus.previous`\n", 1, true), "the key files' group keeps locus.previous")
t.ok(sheet:find("| `*` | `git.hunk_show (no repeat)` |", 1, true), "the peeks end the gutter's repeat")

t.lua [[ ned.option.set("keys.repeat_timeout", 2) ]]
t.keys "C-M-s"
t.advance(1000)
t.keys "s"
t.eq(t.lua "return hits", 5, "within two seconds")
t.advance(2500)
t.expect_echo(nil)
t.lua [[ ned.option.reset("keys.repeat_timeout") ]]

-- A command that finishes late must leave the newer repeat in place.
t.lua [[
  wait_ms = 600
  ned.command.define("test.wait", {
    doc = "Record completion after a delay.",
    run = function() late = false; ned.sleep(wait_ms); late = true end,
  })
  ned.keys.set("global", "<f10>", "test.wait", { repeats = "s" })
]]
t.keys "<f10>"
t.advance(250)
t.keys "C-M-s"
t.eq(t.lua "return hits", 6, "the newer command ran while the first was waiting")
t.eq(t.lua "return late", false)
t.advance(350)
t.eq(t.lua "return late", true)
t.keys "s"
t.eq(t.lua "return hits", 7, "the newer repeat still owns s")

-- An ordinary click moves focus without adding a command to history.
t.keys "C-x 1"
t.open(t.file("left.txt", "left\n"))
t.keys "C-x 3 C-x o"
t.open(t.file("right.txt", "right\n"))
t.keys "C-x o"

-- A click settles the clock twice, advancing up to a minute each time.
-- Keep the command pending through both steps and check the order explicitly.
t.lua "wait_ms = 3 * 60 * 1000"
local function finish_wait()
  t.eq(t.lua "return late", false, "input arrived while the command was waiting")
  t.advance(t.lua "return wait_ms")
  t.eq(t.lua "return late", true, "the delayed command finished")
end

t.keys "<f10>"
t.advance(250)
t.click { buffer = "right.txt", row = 0, col = 4 }
t.eq(t.lua "return ned.buffer.current().name", "right.txt")
finish_wait()
t.ok(runs "s" ~= "test.wait", "a late repeat cannot capture the clicked window's next key")

local frame = t.lua "return ned.frame.current().id"
t.keys "<f10>"
t.advance(250)
t.ext("pointer", "focus", frame, false)
t.ext("pointer", "focus", frame, true)
finish_wait()
t.ok(runs "s" ~= "test.wait", "leaving the frame also ends the pending repeat")

-- The command is still repeatable, but a click during the repeat leaves its final key free.
t.keys "C-x z"
t.advance(250)
t.click { buffer = "right.txt", row = 0, col = 1 }
finish_wait()
t.ok(runs "z" ~= "command.repeat", "the click superseded the repeat's final key")

t.lua [[
  ned.keys.set("global", "<f11>", function() ned.window.list()[1]:select() end, { repeats = "s" })
]]
t.keys "<f11>"
t.eq(t.lua "return ned.buffer.current().name", "left.txt")
t.expect_echo "Repeat with s"
