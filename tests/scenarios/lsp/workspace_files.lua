-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Workspace edits apply file operations in order and refuse conflicts before making changes.

local t = ned.test
t.scheme "ned-adv360"
t.resize(80, 24)

local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function asks_to_proceed()
  local prompt = t.screen():gsub("\n", "")
  return prompt:find("Proceed?", 1, true) ~= nil or prompt:find("Apply %d+ operations from the server") ~= nil
end

t.file(".project", "")
local main = t.file("src/main.rs", "fn main() {}\n")
local taken = t.file("src/taken.rs", "// taken\n")
local moved = main:gsub("main%.rs$", "moved.rs")
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { %q } }
          ned.lsp.enable(true) ]]):format(t.lsp.server()))
t.open "src/main.rs"
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the server")

local function uri(path)
  return "file://" .. (path:find("^/") and "" or "/") .. path
end
local function ask_rename(from, to)
  t.lua(([[ _G.answer = nil
    ned.spawn(function()
      _G.answer = ned.lsp.request(ned.buffer.current(), "ned-test/ask", { method = "workspace/applyEdit",
        params = { edit = { documentChanges = { { kind = "rename", oldUri = %q, newUri = %q } } } } })
    end) ]]):format(uri(from), uri(to)))
end

local function confirm_summary(operations, meanwhile)
  wait_for(function() return t.lua 'return ned.view.current().role == "prompt"' end, "the confirmation")
  local question = t.lua "return ned.buffer.current():text()"
  if t.windows then question = question:gsub("\\", "/") end
  t.eq(question, "The server wants to: " .. operations .. ". Proceed? (M-y or M-n) ")
  local shown = t.screen():gsub("\n", "")
  t.ok(shown:find("The server wants to: rename", 1, true) or shown:find("Proceed?", 1, true),
    "the confirmation is visible")
  if meanwhile then meanwhile() end
  t.keys "M-y"
end

local function served(uri)
  t.lua(([[ _G.served = nil
    ned.spawn(function()
      local text = ned.lsp.request(ned.buffer.current(), "ned-test/documentText", { uri = %q })
      _G.served = type(text) == "string" and text or "none"
    end) ]]):format(uri))
  wait_for(function() return t.lua "return _G.served ~= nil" end, "the document text")
  return t.lua "return _G.served"
end

local function read(path)
  local f = io.open(path)
  if not f then
    return nil
  end
  local text = f:read("a")
  f:close()
  return text
end

ask_rename(main, taken)
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the refusal")
t.eq(t.lua "return _G.answer.result.applied", false, "onto an existing file: refused")
t.eq(read(taken), "// taken\n", "which stays")
t.eq(read(main), "fn main() {}\n")

t.keys "t"
ask_rename(main, moved)
wait_for(asks_to_proceed, "the confirmation in Insert")
t.keys "ESC"
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the cancelled rename")
t.eq(t.lua "return _G.answer.result.applied", false)
t.eq(t.lua "return ned.modal.current(ned.buffer.current())", "insert")
t.keys "ESC"

ask_rename(main, moved)
confirm_summary(("rename %s to %s"):format(main, moved))
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the answer")
t.eq(t.lua "return _G.answer.result.applied", true)
t.eq(t.lua "return ned.buffer.current().path", moved, "the buffer visits the new name")
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the attachment under the new name")
t.eq(served(uri(moved)), "fn main() {}\n", "the server has the document under its new URI")
t.eq(served(uri(main)), "none", "and no longer under the old one")

local first = t.file("src/first.txt", "first\n")
local finished = first .. ".done"
local missing = first .. ".missing"
local function ask_ordered(second)
  t.lua(([[ _G.answer = nil
    ned.spawn(function()
      _G.answer = ned.lsp.request(ned.buffer.current(), "ned-test/ask", { method = "workspace/applyEdit",
        params = { edit = { documentChanges = {
          { kind = "rename", oldUri = %q, newUri = %q },
          { kind = %q, uri = %q },
          { kind = "delete", uri = %q }
        } } } })
    end) ]]):format(uri(first), uri(finished), second, uri(missing), uri(taken)))
end
ask_ordered "delete"
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the refusal of a delete of nothing")
t.eq(t.lua "return _G.answer.result.applied", false)
t.eq(t.lua "return _G.answer.result.failedChange", 1)
t.eq(read(first), "first\n", "nothing was done")

ask_ordered "create"
confirm_summary(("rename %s to %s, create %s, delete %s"):format(first, finished, missing, taken), function()
  t.file("src/first.txt.missing", "appeared")
end)
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the refusal of a name taken meanwhile")
local result = t.lua "return _G.answer.result"
t.eq(result.applied, false)
t.eq(result.failedChange, 1, "the second change is at fault")
t.ok(result.failureReason:find("exists by now", 1, true), result.failureReason)
t.ok(result.failureReason:find("No changes applied", 1, true), result.failureReason)
t.eq(read(first), "first\n")
t.eq(read(finished), nil)
t.eq(read(missing), "appeared")
t.eq(read(taken), "// taken\n")

local function request(ops, field)
  t.lua(([[ _G.answer = nil
    ned.spawn(function()
      _G.answer = ned.lsp.request(ned.buffer.current(), "ned-test/ask", { method = "workspace/applyEdit",
        params = { edit = { %s = { %s } } } })
    end) ]]):format(field or "documentChanges", ops))
end

local function refuse(ops, why)
  request(ops)
  wait_for(function() return t.lua "return _G.answer ~= nil" end, "the refusal")
  local result = t.lua "return _G.answer.result"
  t.eq(result.applied, false)
  t.ok(result.failureReason:find(why, 1, true), result.failureReason)
end

local function confirm(ops, detail, absent)
  request(ops)
  wait_for(asks_to_proceed, "the file plan")
  local prompt = t.screen():gsub("\n", "")
  if detail then t.ok(prompt:find(detail, 1, true), prompt) end
  if absent then t.ok(not prompt:find(absent, 1, true), prompt) end
  t.keys "M-y"
  wait_for(function() return t.lua "return _G.answer ~= nil" end, "the edit response")
  return t.lua "return _G.answer.result"
end

local a = t.file("src/a.txt", "original")
local b = a .. ".new"
local move = ('{ kind = "rename", oldUri = %q, newUri = %q }'):format(uri(a), uri(b))
local create = '{ kind = "create", uri = %q }'
local empty = '{ kind = "create", uri = %q, options = { overwrite = true } }'
local twin = a .. ".twin"
t.eq(t.proc.run("ln", a, twin).code, 0)
refuse(empty:format(uri(a)), "which exists")
refuse(move .. ", " .. create:format(uri(b)), "in two file operations")
t.eq(read(a), "original")
t.ok(confirm(move, "rename", "skipped").applied)
t.eq(read(b), "original")
t.eq(read(twin), "original", "both names keep their text")
t.eq(read(a), nil)

local created = moved .. ".new/first"
t.ok(confirm(create:format(uri(created))).applied)
t.eq(read(created), "")
local deeper = moved .. ".newer/sub/first"
t.ok(confirm(('{ kind = "rename", oldUri = %q, newUri = %q }'):format(uri(created), uri(deeper))).applied)
t.eq(read(deeper), "")

local placeholder = moved .. ".empty/.temp"
local both = create .. ', { kind = "delete", uri = %q }'
t.ok(confirm(both:format(uri(placeholder), uri(placeholder)), "create the directory").applied)
t.eq(read(placeholder), nil)
t.file("src/moved.rs.empty/.temp", "keep this")
t.ok(confirm(both:format(uri(placeholder), uri(placeholder)), "create the directory").applied)
t.eq(read(placeholder), "keep this")
t.ok(confirm(create:format(uri(moved .. ".empty/file"))).applied)

local link = b .. ".link"
t.symlink("not-created", link)
local skip = ('{ kind = "rename", oldUri = %q, newUri = %q, options = { ignoreIfExists = true } }')
t.ok(confirm(skip:format(uri(b), uri(link)), "skipped").applied)
t.eq(read(b), "original")
request(('{ kind = "create", uri = %q }'):format(uri(link)))
wait_for(function() return t.lua "return _G.answer ~= nil" end, "refusal to replace the link")
t.eq(t.lua "return _G.answer.result.applied", false)
t.file("src/not-created", "still linked")
t.eq(read(link), "still linked")

ask_rename(b, a)
wait_for(asks_to_proceed, "an unoccupied destination")
t.file("src/a.txt", "appeared")
t.keys "M-y"
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the exclusive rename")
t.eq(t.lua "return _G.answer.result.applied", false)
t.eq(read(a), "appeared")
t.eq(read(b), "original")

local delete = ('{ kind = "delete", uri = %q }'):format(uri(b))
request(delete .. ', { kind = "create", uri = ' .. string.format("%q", uri(a .. "/child")) .. ' }')
wait_for(function() return t.lua "return _G.answer ~= nil" end, "a failed target lookup")
t.eq(t.lua "return _G.answer.result.applied", false)
t.eq(read(b), "original")

t.lua [[ ned.opt.file.auto_revert = false ]]
local function create_and_insert(path)
  return create:format(uri(path)) .. (', { textDocument = { uri = %q }, edits = { { newText = "new", range = { '
    .. 'start = { line = 0, character = 0 }, ["end"] = { line = 0, character = 0 } } } } }'):format(uri(path))
end
local empty_one = moved:gsub("moved%.rs$", "empty.txt")
t.open(empty_one)
t.open(moved)
local applied = confirm(create_and_insert(empty_one))
t.ok(applied.applied, applied.failureReason)
t.eq(read(empty_one), "")
t.eq(t.buffer("empty.txt"), "new", "the insertion is unsaved")

local typed = moved:gsub("moved%.rs$", "typed.txt")
t.open(typed)
t.lua [[ ned.buffer.current():insert(0, "mine") ]]
t.open(moved)
refuse(create_and_insert(typed), "is open")
t.eq(read(typed), nil)
t.eq(t.buffer("typed.txt"), "mine")

local alias = moved:gsub("moved%.rs$", "other.rs")
t.symlink("moved.rs", alias)
local replace = [[{ { newText = "long_name", range = {
  start = { line = 0, character = 3 }, ["end"] = { line = 0, character = 7 }
} } }]]
local new = moved .. ".newfile"
local edit = '{ textDocument = { uri = %q }, edits = %s }'
local invalid = [[{ { newText = "new", range = {
  start = { line = 0, character = 0 }, ["end"] = { line = 1, character = 0 }
} } }]]
local refused = confirm(table.concat({
  edit:format(uri(moved), replace), ('{ kind = "delete", uri = %q }'):format(uri(taken)),
  create:format(uri(new)), edit:format(uri(new), invalid)
}, ", "))
t.eq(refused.applied, false)
t.eq(refused.failedChange, 3)
t.eq(t.buffer("moved.rs"), "fn main() {}\n")
t.eq(read(taken), "// taken\n", "a malformed edit after create prevents the earlier deletion")
t.eq(read(new), nil)

request(("[%q] = %s, [%q] = %s"):format(uri(moved), replace, uri(alias), replace), "changes")
wait_for(asks_to_proceed, "edits through two names")
t.keys "M-y"
wait_for(function() return t.lua "return _G.answer ~= nil" end, "the alias check")
t.eq(t.lua "return _G.answer.result.applied", false)
t.eq(t.buffer("moved.rs"), "fn main() {}\n", "unordered aliases leave the buffer intact")
