-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox
-- ext: proc, api

-- GnuPG can write plaintext before it reports a decryption failure.
local t = ned.test
if t.windows then return end
t.scheme "emacs"
local fake = t.file("bin/gpg", [[#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) test "$2" = -; output=yes; shift ;;
    --decrypt) decrypt=yes ;;
    --status-fd=2) status=yes ;;
    --max-output) test "$2" -gt 0; limit=yes; shift ;;
    --) shift; break ;;
  esac
  shift
done
: "${output:?}" "${decrypt:?}" "${status:?}" "${limit:?}"
test "$#" = 1
case "$1" in
  /*/"my note.GpG") printf 'private note\n' ;;
  */broken.gpg)
    echo partial-secret
    echo '[GNUPG:] DECRYPTION_OKAY' >&2
    echo partial-secret >&2
    exit 1 ;;
  */unconfirmed.gpg) echo partial-secret; exit 0 ;;
  */slow.gpg) echo partial-secret; echo ready > "$1.ready"; exec sleep 60 ;;
  *) exit 2 ;;
esac
echo '[GNUPG:] DECRYPTION_OKAY' >&2
]])
t.proc.script(fake)
t.lua(("ned.opt.env.path_prepend = { %q }"):format(fake:match("^(.*)/gpg$")))

local function read(path)
  local f = io.open(path, "rb")
  if not f then return end
  local contents = f:read("a")
  f:close()
  return contents
end

t.open(t.file("before.txt", "keep me\n"))
t.keys "C-s k e e p RET"
local new = t.lua [[ return ned.buffer.current().path ]] .. ".GpG"
local link = new:gsub("[^/]+$", "alias.txt")
t.symlink(new, link)
for _, dest in ipairs { new, link } do
  t.keys "C-x C-w"
  t.type(dest)
  t.keys "RET"
  t.settle()
  t.expect_echo_match "cannot encrypt text"
  t.eq(read(new), nil)
  t.eq(t.lua "return ned.buffer.current().name", "before.txt")
end
t.open(new)
t.settle()
t.expect_messages "cannot create encrypted"
t.eq(t.lua "return ned.buffer.current().name", "before.txt")

for _, name in ipairs { "broken.gpg", "unconfirmed.gpg" } do
  t.open(t.file(name, "bad"))
  t.ok(t.proc.wait_idle(5000), "GnuPG exited")
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", "before.txt")
  t.eq(t.buffer(name .. " (decrypted)"), nil)
  t.ok(not (t.buffer("Messages") or ""):find("partial-secret", 1, true))
end
t.expect_messages "GnuPG could not decrypt"

local slow = t.file("slow.gpg", "held")
t.open(slow)
for _ = 1, 250 do
  t.advance(10)
  if read(slow .. ".ready") then break end
  t.proc.run("sleep", "0.02")
end
t.ok(read(slow .. ".ready"), "GnuPG started")
t.interrupt()
t.settle()
t.ok(t.proc.wait_idle(5000), "quit stopped GnuPG")
t.eq(t.lua "return ned.buffer.current().name", "before.txt")
t.eq(t.buffer("slow.gpg (decrypted)"), nil)

local path = t.file("my note.GpG", "\xff\x00ciphertext")
t.open(path)
t.ok(t.proc.wait_idle(5000), "GnuPG exited")
t.settle()
local name = "my note.GpG (decrypted)"
t.expect_text(name, "private note\n")
t.eq(t.lua "return ned.buffer.current().path", nil)
t.eq(t.lua "return ned.buffer.current().kind", "gpg")
t.eq(t.lua "return ned.buffer.current().visibility", "listed")
t.eq(t.lua "return ned.buffer.current().read_only", true)
t.api.start()
local user = t.api.client()
local agent = t.api.client { class = "agent", session = 7 }
local id
for _, b in ipairs(t.api.call(user, "buffer.list", {}).buffers) do
  if b.name == name then id = b.buffer end
end
t.ok(id, "the decrypted view is listed")
t.eq(t.api.try(agent, "buffer.read", { buffer = id }).error.kind, "permission_denied")
local alias = path .. ".txt"
t.symlink(path, alias)
for _, dest in ipairs { path, alias } do
  for _, method in ipairs { "file.write", "review.propose" } do
    local answer = t.api.try(user, method, { path = dest, text = "plaintext" })
    t.eq(answer.error and answer.error.kind, "permission_denied", method .. " must not overwrite encrypted data")
    t.eq(read(path), "\xff\x00ciphertext")
  end
end
t.eq(t.lua [[ return (pcall(function() ned.buffer.current().read_only = false end)) ]], false)
t.eq(t.lua "return ned.buffer.current().read_only", true)
for _, keys in ipairs { "C-x C-q", "C-x C-s", "C-x C-w copy.txt RET", "M-x hex.mode RET" } do
  t.keys(keys)
  t.settle()
  t.expect_echo_match "Decrypted buffers are read%-only"
  t.eq(t.lua "return ned.buffer.current().name", name, keys)
  t.eq(t.lua "return ned.buffer.current().read_only", true, keys)
end
t.keys "M-x pin.set RET"
t.expect_echo_match "A pin would save decrypted text"
t.keys "C-s p r i v a t e RET"
t.eq(t.lua "return ned.view.current():selections()[1].head", 7)
t.keys "C-s C-s"
t.expect_echo_match "keep"
t.keys "C-g C-g"
t.keys "M-x search.lines RET"
t.type "note"
t.keys "RET"
t.settle()
t.expect_echo_match "Use in%-buffer search for decrypted text"
t.eq(t.buffer("Results"), nil)
-- Changing the display kind must not enable the transcript copy written by Save As.
t.lua [[ ned.buffer.current().kind = "agent" ]]
t.keys "C-x C-w copy.txt RET"
t.settle()
t.expect_echo_match "Decrypted buffers are read%-only"
t.lua [[ ned.buffer.current().kind = "gpg" ]]
t.expect_text(name, "private note\n")
t.eq(read(path), "\xff\x00ciphertext")
t.eq(read(path:match("^(.*)/") .. "/copy.txt"), nil, "no plaintext copy")
t.keys "M-x session.save RET"
t.settle()
t.eq(t.lua [[
  local saved = false
  for _, b in ipairs(ned.session.recorded().buffers) do
    if b.name == ned.buffer.current().name then return false end
    if b.name == "before.txt" then saved = true end
  end
  return saved
]], true, "only the ordinary file was recorded")

-- A recipe for the view's default mode must never receive decrypted text.
t.config [[
  ned.session.recipe("plain", {
    save = function(b)
      if b.kind == "gpg" then _G.saved_gpg = true end
      if b.kind == "gpg" or b.name == "public" then return { text = b:text() } end
    end,
    restore = function() end,
  })
]]
local captured = t.lua [[
  ned.buffer.create { name = "public", kind = "notes", text = "public note", read_only = true }
  local saved = {}
  for _, b in ipairs(ned.session.capture().buffers) do
    if b.kind == "plain" then saved[b.name] = b.data.text end
  end
  return saved
]]
t.eq(captured.public, "public note")
t.eq(t.lua "return _G.saved_gpg", nil, "the saver was never called on the decrypted view")
t.eq(captured[name], nil)
