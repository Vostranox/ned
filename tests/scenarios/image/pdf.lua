-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- PDF navigation combines scrolling, page turns, zoom and text search and remembers the last page.

local t = ned.test
t.area_keys()

local function have(tool)
  return t.proc.run("sh", "-c", "command -v " .. tool).code == 0
end
if not (have("pdftoppm") and have("pdfinfo") and have("pdftotext")) then
  return
end

local function pdf(lines, box)
  box = box or "0 0 144 36"
  local out, kids = { "%PDF-1.4\n", "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n" }, {}
  for i = 1, #lines do
    kids[#kids + 1] = ("%d 0 R"):format(2 + 2 * i - 1)
  end
  out[#out + 1] = ("2 0 obj << /Type /Pages /Kids [%s] /Count %d >> endobj\n"):format(table.concat(kids, " "), #lines)
  for i, line in ipairs(lines) do
    local page, content = 2 + 2 * i - 1, 2 + 2 * i
    local stream = ("0.9 0.9 1 rg 0 0 144 36 re f 0 g BT /F1 12 Tf 8 12 Td (%s) Tj ET"):format(line)
    out[#out + 1] = ("%d 0 obj << /Type /Page /Parent 2 0 R /MediaBox [%s] /Contents %d 0 R"):format(page, box, content)
    out[#out + 1] = " /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >> endobj\n"
    out[#out + 1] = ("%d 0 obj << /Length %d >> stream\n%s\nendstream endobj\n"):format(content, #stream, stream)
  end
  out[#out + 1] = "trailer << /Root 1 0 R >>\n%%EOF\n"
  return table.concat(out)
end
local book = t.file("docs/book.pdf", pdf { "page one", "page two", "the needle" })
local other = t.file("docs/other.pdf", pdf { "only page" })
local tall = t.file("docs/tall.pdf", pdf({ "tall one", "tall two" }, "0 0 36 144"))

local function line()
  return t.lua "return ned.modeline.format()"
end

local function bound(k)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(k))
end

local function echoes(expected, why)
  for _ = 1, 300 do
    t.settle()
    if (t.echo() or ""):find(expected, 1, true) then
      break
    end
    t.proc.run("sleep", "0.02")
  end
  t.ok((t.echo() or ""):find(expected, 1, true), (why or expected) .. ": " .. (t.echo() or ""))
end

local function shows(expected, why)
  for _ = 1, 300 do
    t.settle()
    if line():find(expected, 1, true) then
      break
    end
    t.proc.run("sleep", "0.02")
  end
  t.ok(line():find(expected, 1, true), (why or expected) .. ": " .. line())
end

local function decoded()
  for _ = 1, 300 do
    t.settle()
    local done = t.lua [[
      local fold = ned.decor.namespace("image"):get(ned.buffer.current())[1]
      return fold ~= nil and fold.data == true
    ]]
    if done then
      return true
    end
    t.proc.run("sleep", "0.02")
  end
  return false
end

t.open(book)
t.settle()
t.eq(t.lua "return ned.buffer.current().mode", "pdf")
local echo = t.echo() or ""
t.ok(not echo:find("shows raw", 1, true), "a PDF's visit does not say its bytes show raw: " .. echo)
shows("Page 1/3 · fit width", "the first page, fitted to the width, the count from pdfinfo")
t.ok(decoded(), "the page shows as a picture")
t.ok(not t.screen():find("endobj", 1, true), "the bytes are folded away")
t.eq(t.echo() or "", "", "the rendering notice leaves with the page shown")
t.ok(t.lua "return ned.buffer.current().read_only", "PDF buffers are read-only")
t.ok(not line():find("%d+:%d+"), "a picture's mode line says no line and column: " .. line())

t.keys "n"
shows("Page 2/3")
t.keys "n"
shows("Page 3/3")
t.keys "n"
t.ok((t.echo() or ""):find("Last page", 1, true), "no page after the last: " .. (t.echo() or ""))
t.keys "p"
shows("Page 2/3")
t.keys "M-<"
shows("Page 1/3")
t.keys "M->"
shows("Page 3/3")
t.keys "M-g g 2 RET"
shows("Page 2/3", "go to a page by its number")
t.keys "P"
shows("Page 2/3 · fit page")
t.keys "S-SPC"
shows("Page 1/3 · fit page")
t.keys "n"
shows("Page 2/3 · fit page")
t.keys "<down>"
shows("Page 3/3 · fit page")
t.keys "C-p"
shows("Page 2/3 · fit page")
t.keys "W +"
shows("Page 2/3 · 120%")
t.keys "-"
shows("Page 2/3 · fit width", "back to the width")

t.open(t.file("docs/portrait.pdf", pdf({ "portrait" }, "0 0 100 150")))
shows("Page 1/1 · fit width")
t.ok(decoded(), "the portrait page shows")
t.keys "P"
shows("Page 1/1 · fit page")
t.keys "-"
shows("%", "zoomed out")
local percent = tonumber(line():match "Page 1/1 · (%d+)%%")
t.ok(percent and percent < 60, "smaller than the whole page: " .. line())
t.open(book)
shows("Page 2/3")

t.keys "M-<"
shows("Page 1/3")
t.keys "C-s"
t.type "needle"
t.keys "RET"
shows("Page 3/3", "the needle's page")
t.ok((t.echo() or ""):find("page 3/3: the needle", 1, true), "its line: " .. (t.echo() or ""))
t.eq(bound "C-r", "pdf.search_backward", "the search lasts")
t.keys "C-r"
echoes("Wrapped", "the only hit again, from the other end")
t.keys(t.documented_key("pdf-search", "pdf.search_end"))
t.settle()
t.ok(bound "RET" ~= "pdf.search_end", "RET ends the search")

local hits = t.file("docs/hits.pdf", pdf { "a needle and a needle", "nothing here", "the needle" })
t.open(hits)
shows("Page 1/3")
t.ok(decoded(), "the page with two hits shows")
t.keys "C-s"
t.type "needle"
t.keys "RET"
echoes("page 1/3: a needle and a needle", "the first hit")
t.eq(bound "RET", "pdf.search_end", "the search lasts")
t.keys "C-s"
t.settle()
shows("Page 1/3", "the second hit is on the same page")
t.keys "C-s"
shows("Page 3/3", "then the next page with a hit")
echoes("page 3/3: the needle")
t.keys "C-s"
shows("Page 1/3", "past the last hit: from the first page")
echoes("Wrapped: page 1/3")
t.keys "C-r"
shows("Page 3/3", "back past the first hit: the last page")
t.keys "n"
t.settle()
t.ok(bound "RET" ~= "pdf.search_end", "another key ends the search")
t.ok((t.echo() or ""):find("Last page", 1, true), "and does its own job: " .. (t.echo() or ""))
t.keys "C-s RET"
echoes("page 3/3: the needle", "a new search asks, the last string its default, from the page shown")
t.keys "C-g"
t.settle()
t.ok(bound "RET" ~= "pdf.search_end", "C-g ends the search")

local notes = t.file("docs/notes.txt", "some notes\n")
t.open(notes)
t.lua [[ ned.spawn(function() ned.command.run("window.split_below") end) ]]
t.settle()
t.open(hits)
t.ok(decoded(), "the PDF shows above the notes")
t.keys "C-s RET"
echoes("the needle")
t.eq(bound "RET", "pdf.search_end", "the search lasts")
t.click { buffer = "notes.txt", row = 0, col = 2 }
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")
t.eq(bound "C-s", "search.forward", "C-s searches the text window")
t.keys "C-s"
t.keys "C-g"
t.click { buffer = "hits.pdf", row = 0, col = 2 }
t.settle()
t.ok(bound "RET" ~= "pdf.search_end", "the PDF's search ended, its page clean")
t.lua [[ ned.spawn(function() ned.command.run("window.delete_others") end) ]]
t.settle()
t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
t.settle()
t.open(book)

t.keys "M-g g 2 RET"
shows("Page 2/3")
t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
t.settle()
t.ok(t.lua "return ned.buffer.current().mode" ~= "pdf", "the PDF's buffer is gone")
t.open(book)
shows("Page 2/3", "the page it was left at")

t.open(tall)
shows("Page 1/2", "a tall page")
t.ok(decoded(), "the tall page shows")
t.keys "SPC"
t.proc.run("sleep", "0.3")
t.settle()
t.ok(line():find("Page 1/2", 1, true), "the first `SPC` scrolls the page: " .. line())
for _ = 1, 10 do
  t.keys "SPC"
  t.settle()
  if line():find("Page 2/2", 1, true) then
    break
  end
end
shows("Page 2/2", "at the page's end `SPC` turns it")
t.keys "DEL"
shows("Page 1/2", "`DEL` at a page's top goes back")
t.keys "DEL"
shows("Page 1/2", "to the previous page's end, which scrolls up first")

t.keys "M-<"
shows("Page 1/2")
t.ok(decoded(), "the tall page shows again")
t.lua "ned.opt.mouse.wheel_scroll_lines = 10"
t.ext("pointer", "notch", 1)
t.settle()
t.ok(line():find("Page 1/2", 1, true), "a notch scrolls the page: " .. line())
for _ = 1, 40 do
  t.ext("pointer", "notch", 1)
  t.settle()
  if line():find("Page 2/2", 1, true) then
    break
  end
end
shows("Page 2/2", "past the page's end the wheel turns it")
t.ext("pointer", "notch", -1)
shows("Page 1/2", "at the next page's top the wheel goes back")
t.ext("pointer", "notch", -1)
t.settle()
t.ok(line():find("Page 1/2", 1, true), "to the previous page's end, which scrolls up first: " .. line())
t.lua "ned.opt.mouse.wheel_scroll_lines = 3"

-- Install both tools at the configured paths after the first attempt.
local missing = t.proc.script(t.file("poppler/render", '#!/bin/sh\nexec pdftoppm "$@"\n'))
assert(os.rename(missing, missing .. ".away"))
t.lua(("ned.opt.pdf.program = %q"):format(missing))
t.open(t.file("docs/installed.pdf", pdf { "first", "last" }))
echoes("install poppler")
t.ok(t.proc.wait_idle(3000), "both tools were missing")
t.settle()
assert(os.rename(missing .. ".away", missing))
t.proc.script(t.file("poppler/pdfinfo", '#!/bin/sh\necho "Pages: 2"\n'))
t.keys "M->"
shows("Page 1/2", "the count and renderer recover at the same paths")
t.keys "M->"
shows("Page 2/2")

-- A failed count leaves the first page usable. Asking for the end retries it.
local renderer = t.proc.script(t.file("bin/render", '#!/bin/sh\nexec pdftoppm "$@"\n'))
t.proc.script(t.file("bin/pdfinfo", '#!/bin/sh\necho "count failed" >&2\nexit 1\n'))
t.lua(("ned.opt.pdf.program = %q"):format(renderer))
t.open(t.file("docs/retry.pdf", pdf { "first", "last" }))
shows("Page 1/?")
t.ok(t.proc.wait_idle(3000), "the failed count finished")
t.proc.script(t.file("bin/pdfinfo", '#!/bin/sh\necho "Pages: 2"\n'))
t.keys "M->"
echoes("count failed")
shows("Page 1/2")
t.keys "M->"
shows("Page 2/2")

-- Reloading a hidden PDF stops its old count. Only showing it again starts a new one.
t.proc.script(t.file("bin/pdfinfo", '#!/bin/sh\nexec tail -f "$0" >/dev/null\n'))
local hidden = t.file("docs/hidden.pdf", pdf { "old" })
t.open(hidden)
shows("Page 1/?")
t.ok(table.concat(t.proc.jobs(), " "):find("pdfinfo", 1, true), "the page count is still running")
t.open(notes)
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "notes.txt")
local replacement = pdf { "new", "second" }
t.file("docs/hidden.pdf", replacement)
t.ext("watch", "inject", hidden, "modified")
t.settle()
t.expect_text("hidden.pdf", replacement)
t.ok(t.proc.wait_idle(3000), "the hidden PDF stopped counting")
t.lua [[ ned.opt.pdf.program = "pdftoppm" ]]
t.open(hidden)
shows("Page 1/2", "the new count when the PDF is shown again")

t.lua [[ ned.opt.pdf.program = "/nonexistent/pdftoppm" ]]
t.open(other)
for _ = 1, 300 do
  t.settle()
  if t.screen():find("install poppler", 1, true) then
    break
  end
  t.proc.run("sleep", "0.02")
end
t.ok(t.screen():match("^[^\n]*install poppler"), "the window's first row says how to install poppler: " .. t.screen())
t.lua [[ ned.opt.pdf.program = "pdftoppm" ]]
shows("Page 1/1", "the page once the program is found")

t.scheme "ned-adv360"
t.open(tall)
shows("Page 1/2", "the tall PDF in the Adv360 scheme")
local function runs(k)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(k))
end
t.keys "C-+"
shows("Page 1/2 · 120%", "the text scale's key zooms the page")
t.keys "+"
shows("Page 1/2 · 144%", "and repeats")
t.keys "-"
shows("Page 1/2 · 120%")
t.keys "0"
shows("Page 1/2 · fit width", "0 fits the width again")
t.keys "P n"
shows("Page 2/2 · fit page")
t.keys "<backspace>"
shows("Page 1/2 · fit page", "the local binding takes precedence over deletion")
for key, command in pairs {
  ["C-a"] = "pdf.next_line",
  ["C-e"] = "pdf.previous_line",
  ["("] = "pdf.scroll_up",
  [")"] = "pdf.scroll_down",
  n = "pdf.next_page",
  ["C-v"] = "pdf.scroll_up",
} do
  t.eq(runs(key), command, "the Adv360 scheme's " .. key)
end
