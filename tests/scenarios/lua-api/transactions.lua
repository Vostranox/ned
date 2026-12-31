-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Transactions and temporary writable scopes forbid yielding and undo their own edits on failure.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("test.yield", {
    doc = "Sleep inside a transaction.",
    run = function(cx)
      cx.buffer:insert(0, "kept ")
      local done, e = pcall(cx.buffer.transaction, cx.buffer, function(b)
        b:insert(0, "undone ")
        ned.sleep(10)
      end)
      result = { done = done, kind = e.kind, message = e.message, text = cx.buffer:text() }
    end,
  })
  ned.command.define("test.coyield", {
    doc = "Yield and fail inside transactions.",
    run = function(cx)
      local _, e = pcall(cx.buffer.transaction, cx.buffer, function() coroutine.yield() end)
      yielded = e.kind .. "|" .. e.message
      _, e = pcall(cx.buffer.transaction, cx.buffer, function() error("boom") end)
      failed = e.kind .. "|" .. e.message
    end,
  })
  ned.command.define("test.group", {
    doc = "Edit inside a transaction.",
    run = function(cx)
      grouped = cx.buffer:transaction(function(b)
        b:insert(b:len(), "one ")
        b:insert(b:len(), "two")
        return "done"
      end)
    end,
  })
  ned.command.define("test.writable", {
    doc = "Edit a read-only buffer.",
    run = function(cx)
      local ro = ned.buffer.get("ro")
      refused = pcall(ro.insert, ro, 0, "no ")
      ro:with_writable(function(b) b:insert(0, "yes ") end)
      after = pcall(ro.insert, ro, 0, "again ")
      ro:with_writable(function(b)
        b:transaction(function(inner) inner:insert(0, "inner ") end)
        b:insert(0, "outer ")
      end)
    end,
  })
  ned.keymap.set("global", "<f5>", "test.yield")
  ned.keymap.set("global", "<f6>", "test.group")
  ned.keymap.set("global", "<f7>", "test.writable")
  ned.keymap.set("global", "<f8>", "test.coyield")
  ned.command.define("test.nested_rollback", {
    doc = "Fail after a nested transaction.",
    run = function(cx)
      nested = pcall(cx.buffer.transaction, cx.buffer, function(b)
        b:insert(0, "A")
        b:transaction(function(inner) inner:insert(0, "N") end)
        b:insert(0, "B")
        error("the outer section fails")
      end)
    end,
  })
  ned.keymap.set("global", "<f9>", "test.nested_rollback")
]]
t.ok(ok, err)

t.keys "<f5>"
t.eq(t.lua "return result.done", false)
t.eq(t.lua "return result.kind", "internal")
t.eq(t.lua "return result.message", "async call inside transaction")
t.eq(t.lua "return result.text", "kept ", "the failed transaction's edits are undone, the command's stay")
t.expect_text("scratch", "kept ")

t.keys "<f8>"
t.eq(t.lua "return yielded", "internal|async call inside transaction", "a yield is refused as an async call")
local failed = t.lua "return failed"
t.ok(failed:find("^internal|init%.lua:%d+: boom$"), "the message alone, without mlua's prefix or a traceback: " .. failed)

t.keys "<f6>"
t.eq(t.lua "return grouped", "done", "fn's results are returned")
t.expect_text("scratch", "kept one two")
t.lua "ned.buffer.current():undo(1)"
t.expect_text("scratch", "kept ", "the command and its transaction are one undo node")
t.keys "<f9>"
t.eq(t.lua "return nested", false)
t.expect_text("scratch", "kept ", "a failing section takes back the edits of the sections nested in it")

t.lua [[ned.buffer.create{ name = "ro", text = "text", read_only = true }]]
t.keys "<f7>"
t.eq(t.lua "return refused", false)
t.eq(t.lua "return after", false, "the buffer is read-only again after the section")
t.expect_text("ro", "outer inner yes text", "a transaction nested in the section leaves it writable")
