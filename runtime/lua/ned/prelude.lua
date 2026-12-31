-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Install these wrappers before packages can save the raw coroutine functions.

local ned, stopped = ...
local create, resume, yield, status = coroutine.create, coroutine.resume, coroutine.yield, coroutine.status
local close = coroutine.close
local run_on, is_pending = ned.__run_on, ned.__is_pending
local select, error, pcall, xpcall, traceback = select, error, pcall, xpcall, debug.traceback
local pack = table.pack or function(...)
  return { n = select("#", ...), ... }
end
local unpack = table.unpack or unpack

local function step(co, ...)
  return pack(run_on(co, resume, co, ...))
end

local function run(co, ...)
  local r = step(co, ...)
  -- Forward only pending calls. Ordinary yields belong to the caller.
  while r[1] and r.n == 2 and is_pending(r[2]) and status(co) == "suspended" do
    r = step(co, yield(r[2]))
  end
  return r
end

local function was_stopped(co)
  return stopped[co] ~= nil and status(co) == "dead"
end

local function tracked_close(co)
  -- Lua disabled hooks on this coroutine, so a __close handler could run forever.
  if was_stopped(co) then
    return false, stopped[co]
  end
  local r = pack(run_on(co, pcall, close, co))
  if not r[1] then
    error(r[2], 2)
  end
  return unpack(r, 2, r.n)
end

coroutine.resume = function(co, ...)
  local r = run(co, ...)
  return unpack(r, 1, r.n)
end

coroutine.wrap = function(f)
  local co = create(f)
  return function(...)
    local r = run(co, ...)
    if r[1] then
      return unpack(r, 2, r.n)
    end
    local err = r[2]
    if close and status(co) == "dead" and not was_stopped(co) then
      local ok, closing = tracked_close(co)
      if not ok then
        err = closing
      end
    end
    error(err, 2)
  end
end

if close then
  coroutine.close = tracked_close
end

-- Unwind under xpcall so __close handlers can still be interrupted.
local function task(f, ...)
  local r = pack(xpcall(f, traceback, ...))
  if not r[1] then
    error(r[2], 0)
  end
  return unpack(r, 2, r.n)
end

return task
