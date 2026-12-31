-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua [[ require("ned.git.menus")["git.bisect"].detail = 7 ]]
r.git("tag", "first")
for i = 2, 7 do
  r.commit("Change " .. i, { ["a.txt"] = i .. "\n" })
end
local script = r.wrap [[
case " $* " in
  *" bisect visualize "*|*" --graph "*|*" log "*" --reverse "*)
    if test -f "$0.hold"; then
      : > "$0.entered"
      while test -f "$0.hold"; do sleep .02; done
    fi
    case " $* " in *" --reverse "*) echo "fatal: reverse failed" >&2; exit 1 ;; esac ;;
esac
]]
local function during_read(key, check)
  t.file(script .. ".hold", "")
  t.keys(key)
  r.eventually(function()
    local file = io.open(script .. ".entered")
    if file then file:close(); return true end
  end, "Git started the read")
  t.settle()
  local screen = t.screen()
  if check then check() end
  assert(os.remove(script .. ".hold"))
  r.idle()
  assert(os.remove(script .. ".entered"))
  return screen
end

r.git("tag", "main", "first")
r.write("a.txt", "local edit\n")
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "y c"
r.idle()
t.keys "y r"
r.idle()
t.type "all"
t.keys "RET"
r.idle()
local refs = t.buffer("refs: repo")
t.ok(refs:find("@ heads/main%s+0 "), refs)
t.keys "q"
r.idle()
local recent = assert(t.buffer("repo"):find("Recent commits", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(recent - 1))
t.keys "B - n B"
r.answer("bad", "")
r.shows("Good revision")
t.type "first"
r.idle()
local pending = during_read("RET")
t.ok(not pending:find("invoked", 1, true), pending)
r.shows("revisions left")
local candidate = r.git("rev-parse", "BISECT_HEAD")
t.eq(r.read("a.txt"), "local edit\n")
t.keys "B m"
r.shows("Mark BISECT_HEAD (" .. candidate:sub(1, 7) .. ")")
t.keys "o"
r.idle()
t.ok(r.git("bisect", "log"):find("git bisect good " .. candidate, 1, true))
t.keys "B r"
r.shows("Reset bisect?")
t.keys "y"
r.idle()
r.git("tag", "-d", "main")
r.git("restore", "a.txt")

t.keys "l l"
r.idle()
t.keys "L - n - n"
t.type "2"
t.keys "RET g"
r.idle()
t.ok(not t.buffer("log: repo"):find("Change 5", 1, true))

-- A dismissed menu in the locked log must not supply arguments to the new log.
t.keys "L C-q"
r.run "git.toggle_buffer_lock"
r.idle()
local locked = t.lua "return ned.buffer.current().name"
local function open_three()
  t.keys "l - n - n"
  t.type "3"
  t.keys "RET l"
  r.idle()
end
open_three()
r.run "git.log_refresh_buffer"
r.idle()
local log = t.buffer("log: repo")
t.ok(log:find("Change 5", 1, true) and not log:find("Change 4", 1, true), log)

local function toggle_to(name)
  t.keys "L - F"
  t.type "Change 7"
  t.keys "RET b"
  r.idle()
  t.eq(t.lua("return ned.buffer.current().name"), name)
  t.eq(t.lua("return #ned.menu.args()"), 0, "pending filters close with the replaced log")
end
toggle_to(locked)
t.ok(not t.buffer(locked):find("Change 5", 1, true))
open_three()
t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(locked))
toggle_to("log: repo")
t.ok(t.buffer("log: repo"):find("Change 5", 1, true))

t.keys "L - n g"
r.idle()
t.ok(t.buffer("log: repo"):find("Change 4", 1, true), t.screen())

t.keys "L - g C-x C-s"
r.echoes("Saved Log refresh")
t.keys "C-q L"
t.ok(t.lua [[return table.concat(ned.menu.args()):find("--graph", 1, true) ~= nil]], t.screen())
local graph = during_read("g")
t.ok(graph:find("Change 7", 1, true), graph)
t.ok(t.buffer("log: repo"):find("Change 7", 1, true))

-- Both commits edit the same line. The older patch must come first even if a
-- requested reverse order has not replaced these rows.
local function series(newer)
  local rows = t.buffer("log: repo")
  local mark = assert(rows:find("Change " .. newer, 1, true)) - 1
  local head = assert(rows:find("Change " .. (newer - 1), mark + 1, true))
  t.lua(("ned.view.current():set_selections({{head = %d, mark = %d}}, {region = 'active'})"):format(head, mark))
  t.keys "W c c"
  r.eventually(function()
    return r.read("0001-Change-" .. (newer - 1) .. ".patch") and r.read("0002-Change-" .. newer .. ".patch")
  end, "patches follow dependency order")
end
during_read("l - r l", function() series(7) end)
r.shows("reverse failed")
series(5)
r.idle()
