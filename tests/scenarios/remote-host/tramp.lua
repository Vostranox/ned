-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- TRAMP-style editing runs project tools on the host and maps their paths back to remote buffers.
-- ext: api, proc, term

local t = ned.test
t.scheme "ned-adv360"
if not t.ssh_runs("/ssh:testhost:/srv/notes.txt") then
  return
end
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.resize(120, 40)

local makefile = t.file("host/p/Makefile", table.concat({
  "all:",
  "\t@echo 'src/x.c:2:3: error: boom'",
  "\t@echo '$(CURDIR)/src/x.c:1:1: warning: absolute'",
  "\t@false",
  "",
}, "\n"))
local dir = makefile:match("^(.*)/Makefile$")
t.file("host/p/.project", "")
t.file("host/p/src/x.c", "int first;\nint boom;\n")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
git("init", "-q", "-b", "main")
git("config", "user.name", "Host User")
git("config", "user.email", "host@example.org")
git("add", ".")
local library = t.file("host/library/version", "base\n"):match("^(.*)/version$")
for _, args in ipairs {{"init", "-q", "-b", "main"}, {"add", "."}, {"commit", "-qm", "Library"}} do
  local out = t.git.git(library, (table.unpack or unpack)(args))
  t.eq(out.code, 0, out.stderr)
end
git("-c", "protocol.file.allow=always", "submodule", "add", "-q", library, "lib")
git("commit", "-q", "-m", "Base")
local hosthome = t.file("hosthome/.keep", ""):match("^(.*)/%.keep$")
local state = t.file("ssh/state/.keep", ""):match("^(.*)/%.keep$")
local log = state .. "/../runs.log"
local ssh = t.file("bin/ssh", [==[#!/bin/sh
batch=no; ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o) [ "$2" = BatchMode=yes ] && batch=yes; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -J|-p|-l) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${host:?}
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"
elif [ $batch = yes ]; then
  echo "refused $host" >> "$FAKE_SSH_LOG"; echo "Permission denied (publickey,password)." >&2; exit 255
else
  pw=$("$SSH_ASKPASS" "$host's password: " </dev/null) || exit 255
  [ "$pw" = "$FAKE_SSH_PASSWORD" ] || { echo "Permission denied, please try again." >&2; exit 255; }
  echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"
fi
echo "Welcome to $host"
HOME=${FAKE_SSH_HOME:?}; export HOME
# The host's login shell is the host's choice (its passwd), not this machine's $SHELL.
exec env SHELL=/bin/sh /bin/sh -c "$1"
]==])
t.eq(t.proc.run("chmod", "+x", ssh).code, 0)
local bin = ssh:match("^(.*)/ssh$")
-- Fast CI installs fd in /usr/local/bin. Find the host tools before
-- narrowing PATH for the mock SSH client.
local tools = t.file("hosttools/.keep", ""):match("^(.*)/%.keep$")
t.eq(t.proc.run("sh", "-ec", [[
for p in fd rg; do
  c=$(command -v "$p") || continue
  ln -s "$c" "$1/$p"
done
printf 'PATH="%s":$PATH\n' "$1" > "$2/.profile"
]], "sh", tools, hosthome).code, 0)

t.lua(([[
  ned.env.set("PATH", %q .. ":/usr/bin:/bin")
  ned.env.set("FAKE_SSH_LOG", %q)
  ned.env.set("FAKE_SSH_STATE", %q)
  ned.env.set("FAKE_SSH_PASSWORD", "hunter2")
  ned.env.set("FAKE_SSH_HOME", %q)
]]):format(bin, log, state, hosthome))
t.api.start()

local host = "/ssh:testhost:" .. dir
local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer "Messages" or "")
    .. "\ncurrent: " .. tostring(t.lua "return ned.buffer.current().path") .. "\n" .. t.lua [[
      local out = {}
      for _, b in ipairs(ned.buffer.list()) do out[#out + 1] = b.name .. "=" .. tostring(b.path) end
      return table.concat(out, " ")
    ]])
end

local function messages()
  return t.buffer "Messages" or ""
end

local function runs(kind)
  local out = t.proc.run("cat", log).stdout
  return select(2, out:gsub(kind .. " testhost\n", ""))
end

local function password()
  t.settle()
  t.ok(t.api.wait_screen("testhost's password", 20000), "the password is asked\n" .. t.screen())
  t.type "hunter2"
  t.keys "RET"
end

local function shown()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function compilation()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:find("^compile") then return b:text(0, b:len()) end
    end
    return ""
  ]]
end

local function current()
  return t.lua "return ned.buffer.current().path" or ""
end

local function shown_file()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == "x.c" then
        return { path = v.buffer.path, line = v.buffer:line_col(v:selections()[1].head).line }
      end
    end
    return { path = "", line = -1 }
  ]]
end

t.lua(([[ ned.dir.open(%q) ]]):format(host))
password()
wait_for(function()
  return shown():find(" Makefile\n", 1, true) ~= nil
end, "the host's listing")

local at = shown():find(" Makefile\n", 1, true)
t.lua(("ned.view.current():set_selections({ %d })"):format(at))
t.keys "!"
t.settle()
t.type "wc -l"
t.keys "RET"
wait_for(function()
  return (t.buffer "Shell Command Output" or ""):find("4 Makefile", 1, true) ~= nil
end, "dired's ! on the host")
t.lua(([[ ned.dir.open(%q) ]]):format(host))
wait_for(function()
  return shown():find(" Makefile\n", 1, true) ~= nil
end, "the host's listing")
t.lua(("ned.view.current():set_selections({ %d })"):format(shown():find(" Makefile\n", 1, true)))
t.keys "!"
t.settle()
t.type 'echo "[${LC_ALL-unset}] [$HOME] [$PATH]"'
t.keys "RET"
wait_for(function()
  return (t.buffer "Shell Command Output" or ""):find("] Makefile", 1, true) ~= nil
end, "dired's second !")
local out = t.buffer "Shell Command Output"
t.ok(out:find("[unset]", 1, true), "not ned's scripts' LC_ALL=C: " .. out)
t.ok(out:find("[" .. hosthome .. "]", 1, true), "the host's home: " .. out)
t.ok(out:find("[" .. tools .. ":", 1, true), "the PATH of the host's ~/.profile: " .. out)

-- Matching local paths expose a change of host during cd.
local build = hosthome .. "/build"
t.lua(([[ned.opt.compile.environment = { %q }]]):format("BUILD=" .. build))
for i, target in ipairs { "$BUILD", build, "~/build" } do
  local file = "target" .. i .. ".c"
  t.file("hosthome/build/" .. file, "int target;\n")
  local name = "build " .. i
  local command = "cd " .. target .. " && echo '" .. file .. ":1:1: error: target'"
  t.lua(([[ned.compile.run { command = %q, cwd = %q, buffer = %q }]]):format(command, host, name))
  wait_for(function()
    return (t.buffer(name) or ""):find("\nCompilation finished at ", 1, true)
  end, "the build in " .. target)
  t.keys ","
  wait_for(function()
    local path = t.lua(([[local b = ned.buffer.get(%q)
                         return b and b.path or ""]]):format(file))
    return path == "/ssh:testhost:" .. build .. "/" .. file or path == "/ssh:testhost:~/build/" .. file
  end, "the file on the host after cd " .. target)
end
t.lua [[ned.opt.compile.environment = {}]]

t.lua(([[ ned.compile.run { command = "make -k", cwd = %q } ]]):format(host))
wait_for(function()
  local text = compilation()
  return text:find("\nCompilation [^\n]* at [^\n]*\n$") ~= nil
end, "the compilation's end")
local out = compilation()
t.ok(out:find("src/x.c:2:3: error: boom", 1, true), out)
t.ok(not out:find("Welcome to", 1, true), "no login greeting: " .. out)
t.ok(out:find("exited abnormally with code 2", 1, true), "the host's exit status: " .. out)

t.keys ","
local first
wait_for(function()
  first = shown_file()
  return first.path == host .. "/src/x.c"
end, "the first message's file on the host")
t.keys ","
wait_for(function()
  return shown_file().line ~= first.line
end, "the second message")
t.eq(shown_file().path, host .. "/src/x.c", "an absolute name is the host's too")
t.eq(first.line - shown_file().line, 1, "line 2, then line 1")

local function search(keys, input, expected)
  t.keys(keys)
  wait_for(function() return t.lua "return ned.picker.session() ~= nil" end, "the search prompt")
  t.type(input)
  wait_for(function()
    return (t.buffer("completions") or ""):find(expected, 1, true)
  end, expected .. " in the host's search results")
end
local function on_host(program)
  return t.proc.run("test", "-x", tools .. "/" .. program).code == 0
end
local has_rg = on_host "rg"
if has_rg then
  search("M-r", "boom", "int boom")
  t.keys "C-g"
else
  print("remote-host/tramp: no rg on the host's PATH; the rg picker's part is skipped")
end
if on_host "fd" then
  search("M-s", "x.c", "x.c")
  t.keys "RET"
  wait_for(function()
    return current() == host .. "/src/x.c"
  end, "fd's file opened on the host")
else
  print("remote-host/tramp: no fd on the host's PATH; the fd picker's part is skipped")
end

if t.term.engine() ~= "ghostty" then
  print("remote-host/tramp: this build has no terminal engine; the terminal's part is skipped")
else
  local name = t.lua(([[
    return ned.terminal.open { cwd = %q, name = "remote-shell", placement = "window" }:buffer().name
  ]]):format(host))
  t.lua [[ ned.terminal.list()[1]:send_text("pwd") ]]
  t.lua [[ ned.terminal.list()[1]:send_keys("RET") ]]
  t.ok(t.term.wait_screen(name, dir, 10000), "pwd prints the host's directory\n" .. t.screen())
  t.eq(t.lua "return ned.terminal.list()[1]:buffer().dir", host, "the terminal's directory is the remote name")
  t.lua [[ ned.terminal.list()[1]:set_state("copy") ]]
  t.keys "C-x C-f"
  t.settle()
  local line = t.lua [[ return ned.buffer.current():text() ]]
  t.ok(line:find("/ssh:testhost:", 1, true), "find-file starts on the host: " .. line)
  t.keys "C-g"
  t.lua [[ ned.terminal.list()[1]:set_state("char") ]]
  -- The remote shell has no prompt marks. Clear any pending input before an automatic command.
  t.term.watch_output(name)
  t.lua [[ ned.terminal.list()[1]:send_keys("C-c") ]]
  t.ok(t.term.wait_fitted(name, 10000), "the shell redrew its prompt after the interrupt")
  local function report(name, path, mark)
    local osc7 = ([[printf '\033]7;file://%%s%%s\033\\' "%s" "%s"; echo reported-"$((%s))"]])
      :format(name, path, mark)
    t.lua(("ned.terminal.list()[1]:send_text(%q)"):format(osc7))
    t.lua [[ ned.terminal.list()[1]:send_keys("RET") ]]
  end
  t.lua(([[
    _G.remote_cd = nil
    ned.spawn(function()
      local ok, err = pcall(function() ned.terminal.list()[1]:cd(%q) end)
      _G.remote_cd = ok or tostring(err)
    end)
  ]]):format(host .. "/src"))
  wait_for(function() return t.lua "return remote_cd ~= nil" end, "the remote cd")
  t.eq(t.lua "return remote_cd", true, "the host's shell takes the remote directory")
  report("$(uname -n)", "$PWD", "6*7")
  wait_for(function()
    return t.lua "return ned.terminal.list()[1]:buffer().dir" == host .. "/src"
  end, "the terminal follows the host's directory")
  report("elsewhere.invalid", "/tmp", "6*8")
  t.ok(t.term.wait_screen(name, "reported-48", 10000), "the report went by\n" .. t.screen())
  t.settle()
  t.eq(t.lua "return ned.terminal.list()[1]:buffer().dir", host .. "/src", "another host's directory is none here")
end

local hostgit = t.file("hosttools/git", [[#!/bin/sh
case " $* " in
  *" ls-files -z --others --exclude-standard ")
    if test -f "$0.hold"; then
      : > "$0.entered"
      while test -f "$0.hold"; do sleep .02; done
    fi ;;
esac
exec /usr/bin/git "$@"
]])
t.eq(t.proc.run("chmod", "+x", hostgit).code, 0)
local hostcat = t.file("bin/cat", [[#!/bin/sh
if test "$1" = .gitmodules && test -f "$0.fail"; then
  : > "$0.entered"
  n=0
  while test -f "$0.hold" && test "$n" -lt 1000; do sleep .02; n=$((n+1)); done
  echo "module read denied" >&2
  exit 1
fi
exec /bin/cat "$@"
]])
t.eq(t.proc.run("chmod", "+x", hostcat).code, 0)
assert(io.open(hostcat .. ".hold", "wb")):close()
assert(io.open(hostcat .. ".fail", "wb")):close()
t.file("host/p/lib/version", "modified\n")
t.file("host/p/disposable/leaf", "delete me\n")
t.file("host/p/disposable/keep.tmp", "ignored\n")
local exclude = assert(io.open(dir .. "/.git/info/exclude", "a"))
exclude:write("\ndisposable/keep.tmp\n")
exclude:close()
t.file("host/p/src/x.c", "int first;\nint boom;\nint more;\n")
t.lua(([[ ned.dir.open(%q) ]]):format(host))
wait_for(function()
  return shown():find(" Makefile\n", 1, true) ~= nil
end, "the host's listing again")
t.keys "M-x git.status_dwim RET"
-- The buffer text can arrive before the header refs and the decorated rows are on screen.
local function settled_status()
  t.ok(t.git.wait(20000), "the host's status settles")
  return shown()
end
wait_for(function()
  if t.lua("return ned.buffer.current().mode") ~= "git-status" then return false end
  local entered = io.open(hostcat .. ".entered", "rb")
  if entered then entered:close() end
  local s = shown()
  return entered and s:find("^Head: +main Base\n") and s:find("Unstaged changes (2)", 1, true)
    and s:find("disposable/", 1, true) and s:find("Recent commits", 1, true)
end, "the file lists and history while the host reads .gitmodules")
assert(os.remove(hostcat .. ".hold"))
t.ok(t.git.wait(20000))
t.ok(t.screen():find(".gitmodules", 1, true) and t.screen():find("module read denied", 1, true), t.screen())
t.ok(not t.screen():find("rev-parse", 1, true), t.screen())
t.ok(shown():find("Unstaged changes (2)", 1, true) and shown():find("main Base", 1, true), shown())
assert(os.remove(hostcat .. ".fail"))
assert(io.open(hostgit .. ".hold", "wb")):close()
t.keys "g"
wait_for(function()
  local entered = io.open(hostgit .. ".entered", "rb")
  if entered then entered:close() end
  return entered and shown():find("lib  modified content", 1, true)
end, "porcelain supplies the module state while the host lists untracked directory contents")
local modules = assert(shown():find("Modules (1)", 1, true))
t.lua(("ned.view.current():set_selections({ %d })"):format(modules - 1))
t.keys "TAB"
wait_for(function() return t.screen():find("modified content", 1, true) end, "the expanded module shows its state")
local pending_dir = assert(shown():find("disposable/\n", 1, true))
t.lua(("ned.view.current():set_selections({ %d })"):format(pending_dir - 1))
t.keys "k"
wait_for(function() return t.screen():find("Checking untracked files for deletion", 1, true) end,
  "deletion waits for the directory contents")
assert(os.remove(hostgit .. ".hold"))
wait_for(function() return t.screen():find('Delete "disposable/leaf"?', 1, true) end, "the directory contents arrived")
t.keys "n"
local overview = settled_status()
t.ok(overview:find("^Head: +main Base\n"), "the host's commit: " .. overview)
local unstaged = overview:find("Unstaged changes (2)", 1, true)
t.ok(unstaged, "the host's unstaged changes: " .. overview)
t.lua(("ned.view.current():set_selections({ %d })"):format(unstaged - 1))
t.keys "TAB"
local text = settled_status()
local at_file = text:find("[^\n]*src/x%.c")
t.ok(at_file, "the host's changed file: " .. text)
t.ok(t.lua "return ned.buffer.current().dir" == host or t.lua "return ned.buffer.current().dir" == host .. "/",
  "the status buffer's directory is the remote worktree: " .. tostring(t.lua "return ned.buffer.current().dir"))
t.lua(("ned.view.current():set_selections({ %d })"):format(at_file - 1))
t.keys "TAB"
local diff = settled_status()
t.ok(diff:find("+int more;", 1, true), "the file's diff from the host: " .. diff)
t.lua(("ned.view.current():set_selections({ %d })"):format(at_file - 1))
t.keys "s"
wait_for(function() return shown():find("Staged changes (1)", 1, true) end, "the staged changes on the host")
settled_status()
t.eq(git("diff", "--cached", "--name-only"), "src/x.c\n", "the file staged on the host")

t.keys "M-2"
local untracked = settled_status()
local directory = untracked:find("\ndisposable/\n", 1, true)
t.ok(directory, "the untracked directory: " .. untracked)
t.lua(("ned.view.current():set_selections({ %d })"):format(directory))
t.keys "k"
wait_for(function() return t.screen():find('Delete "disposable/leaf"?', 1, true) ~= nil end, "one host file to delete")
t.keys "y"
wait_for(function() return not shown():find("\ndisposable/\n", 1, true) end, "the untracked row disappeared")
settled_status()
t.eq(io.open(dir .. "/disposable/leaf", "rb"), nil)
local kept = assert(io.open(dir .. "/disposable/keep.tmp", "rb"))
t.eq(kept:read("*a"), "ignored\n")
kept:close()

local function prompt_for(text)
  wait_for(function() return (t.buffer("Minibuf-1") or ""):find(text, 1, true) end, text)
end
t.keys "M-x git.init RET"
prompt_for("Create repository in:")
t.type(host)
t.keys "RET"
prompt_for("Reinitialize existing repository")
t.keys "n"
settled_status()

t.keys "M-x git.run_git_here RET"
prompt_for("Git subcommand (in /ssh:testhost:")
t.type "config ned.probe here"
t.keys "RET"
wait_for(function() return t.git.git(dir, "config", "ned.probe").stdout == "here\n" end,
  "git runs in the host's worktree")
settled_status()

t.file("host/p/debug.local", "ignored\n")
t.keys "M-x git.gitignore_topdir RET"
prompt_for("File or pattern to ignore")
t.type "*.local"
t.keys "RET"
wait_for(function() return git("diff", "--cached", "--name-only"):find(".gitignore", 1, true) end,
  "the ignore file is staged on the host")
settled_status()
t.eq(git("show", ":.gitignore"), "*.local\n")

local cc = t.file("hosttools/cc", [[#!/bin/sh
printf '#include <...> search starts here:\n %s/inc\nEnd of search list.\n' "$PWD" >&2
]])
t.eq(t.proc.run("chmod", "+x", cc).code, 0)
local paths = t.file("hosthome/source/paths.txt", makefile .. "\n#include <host_only.h>\n")
local header = t.file("hosthome/source/inc/host_only.h", "")
t.open("/ssh:testhost:" .. paths)
wait_for(function() return current() == "/ssh:testhost:" .. paths and shown():find("host_only", 1, true) end,
  "the host's file names")
for _, pair in ipairs { { "Makefile", makefile }, { "host_only", header } } do
  local at = assert(shown():find(pair[1], 1, true))
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
  t.keys "M-x file.find_at_point RET"
  prompt_for("/ssh:testhost:" .. pair[2])
  t.keys "C-g"
end

local xc = dir .. "/src/x.c"
local definition = ('{"uri":"file://%s","range":{"start":{"line":0,"character":4},"end":{"line":0,"character":9}}}')
  :format(xc)
local cmd = { t.lsp.server(), "--answer", "textDocument/definition=" .. definition,
  "--capability", "definitionProvider=true", "--capability", "hoverProvider=true" }
local quoted = {}
for i, arg in ipairs(cmd) do
  quoted[i] = ("%q"):format(arg)
end
t.lua(([[ ned.lsp.register { name = "hostlsp", modes = { "c" }, cmd = { %s } }
          ned.lsp.enable(true) ]]):format(table.concat(quoted, ", ")))
t.open(host .. "/src/x.c")
wait_for(function()
  return current() == host .. "/src/x.c"
end, "the host's x.c")
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the server on the host")
wait_for(function()
  return t.lua "return #ned.lsp.diagnostics.get(ned.buffer.current())" > 0
end, "the server's diagnostic on the remote buffer")

t.lua [[ ned.buffer.current():insert({ line = 3 }, "int last;\n") ]]
wait_for(function()
  return t.lua [[
    local b = ned.buffer.current()
    return #ned.decor.namespace("git-gutter"):get(b) > 0
  ]]
end, "the gutter's mark against the host's repository")

t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 5 } }) ]]
t.keys "M-x"
t.type "lsp.hover"
t.keys "RET"
wait_for(function()
  return t.buffer("hover") == "ned-test hover"
end, "the host server's hover")
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 5 } }) ]]
t.keys "M-."
local at_definition = [[
  local v = ned.view.current()
  return v:selections()[1].head == v.buffer:pos { line = 1, col = 4 }
]]
wait_for(function()
  return current() == host .. "/src/x.c" and t.lua(at_definition)
end, "M-. opens the host's file at the definition")

local homefile = t.file("hosthome/source/home.c", "int home;\n")
t.open("/ssh:testhost:~/source/home.c")
wait_for(function()
  return current() == "/ssh:testhost:~/source/home.c"
    and t.lua "return #ned.lsp.diagnostics.get(ned.buffer.current())" > 0
end, "diagnostics for a file under the host's home")
t.lua(([[
  ned.spawn(function()
    local b = ned.buffer.current()
    local before = ned.lsp.request(b, "ned-test/stats")
    b:insert(0, "// saved\n")
    b:save()
    local text = ned.lsp.request(b, "ned-test/documentText", { uri = %q })
    local after = ned.lsp.request(b, "ned-test/stats")
    _G.home_doc = { text = text, closed = after.closed - before.closed }
  end)
]]):format("file://" .. homefile))
wait_for(function() return t.lua "return _G.home_doc ~= nil" end, "the server's document after saving")
t.eq(t.lua "return home_doc.text", "// saved\nint home;\n")
t.eq(t.lua "return home_doc.closed", 0, "a save keeps the document open")

-- The formatter runs beside the destination and sees its absolute name on the host.
t.file("hosthome/other/.keep", "")
local formatter = t.file("hosttools/clang-format", [[#!/bin/sh
case "$2" in
  */prefix.cpp) IFS= read -r first; printf '%s\n' "$first"; exit 0 ;;
esac
printf '%s' "$2" > formatter-arg
cat
]])
t.eq(t.proc.run("chmod", "+x", formatter).code, 0)
t.lua [[
  ned.opt.lsp.format_on_save = true
  ned.spawn(function() ned.command.run("file.write", { "/ssh:testhost:~/other/home.c" }) end)
]]
wait_for(function() return current() == "/ssh:testhost:~/other/home.c" end, "Save As on the host")
t.eq(t.proc.run("cat", hosthome .. "/other/formatter-arg").stdout, "--assume-filename=" .. hosthome .. "/other/home.c")
t.lua [[ ned.opt.lsp.format_on_save = false ]]

-- The fake ssh execs the host command with the original stdin pipe. Give
-- the formatter more than the pipe can hold, then let it quit after one line.
local source = "int first;\n" .. ("// " .. ("x"):rep(124) .. "\n"):rep(16384)
local prefix = "/ssh:testhost:" .. t.file("hosthome/other/prefix.cpp", source)
t.open(prefix)
wait_for(function()
  return current() == prefix and t.lua "return ned.buffer.current():len()" == #source
end, "the remote formatter input")
t.lua [[ ned.spawn(function()
  pcall(ned.command.run, "format.buffer", { "formatter" })
  _G.host_format_done = true
end) ]]
wait_for(function() return t.lua "return _G.host_format_done" end, "the remote formatter's exit")
t.ok(shown() == source, "a short write to ssh must not replace the buffer with the first line")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.ok(messages():find("closed its input before the whole buffer was written", 1, true), messages())

t.lua(("ned.dir.open(%q)"):format(host))
wait_for(function() return t.lua "return ned.buffer.current().text ~= nil" and t.screen():find(" src", 1, true) end, "the host's listing")
t.lua [[
  local v = ned.view.current()
  v:set_selections({ assert(v.buffer:text():find(" src\n", 1, true)) })
]]
t.keys "M-x dir.find_regexp RET"
t.settle()
t.type "boom"
t.keys "RET"
if has_rg then
  -- Results can arrive while the last published screen still shows the prompt.
  -- Wait for the live echo to clear before checking the completed search.
  -- Advancing past the input gate would replace the notice with a background job message.
  for _ = 1, 150 do
    if (t.buffer "results: boom" or ""):find("1 match", 1, true) and (t.echo() or "") == "" then break end
    t.advance(1)
    t.proc.run("sleep", "0.02")
  end
  t.ok(t.buffer("results: boom"):find("1 match", 1, true), "the match on the host: " .. t.screen())
  t.ok(messages():find("Running rg in", 1, true), "the search said what it runs")
  t.eq(t.echo() or "", "", "the finished search takes its notice down")
else
  wait_for(function()
    return messages():find("cannot start rg: it is not installed on testhost", 1, true)
  end, "the host reports the missing rg")
end

if has_rg then
  local replaced = host:gsub("/p$", "/replace")
  local texts = {
    ["one.txt"] = { "plain\n", "hit\n" },
    ["two.txt"] = { "hit\n", "plain\n" },
    ["sub/three.txt"] = { "plain\n", "a hit\n" },
    ["sub/dos.txt"] = { "hit\r\n" },
    ["sub/skipped.txt"] = { "plain\n", "hit\n" },
    ["sub/.ignore"] = { "skipped.txt\n" },
  }
  local function text_of(path)
    return t.lua(([[
      for _, b in ipairs(ned.buffer.list()) do
        if b.path == %q then return b:text(0, b:len()) end
      end
    ]]):format(path))
  end
  local function edit(path, text)
    t.open(path)
    wait_for(function() return current() == path and not t.lua("return ned.buffer.current().read_only") end, path)
    t.lua(([[local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)]]):format(text))
  end
  local function replace_in(parent, names, from)
    t.lua(([[ ned.dir.open(%q) ]]):format(parent))
    for _, name in ipairs(names) do
      local function at() return shown():find(" " .. name .. "\n", 1, true) end
      wait_for(at, "the listing with " .. name)
      t.lua(("ned.view.current():set_selections({ %d })"):format(at()))
      if #names > 1 then t.keys "m" end
    end
    t.keys "M-x"
    t.type "dir.find_replace_regexp"
    t.keys "RET"
    t.type(from)
    t.keys "RET"
    t.type "new"
    t.keys "RET"
  end
  local function accept(expected)
    wait_for(function() return t.screen():find("Query replacing regexp", 1, true) end, "the question")
    if expected then t.eq(t.lua "return ned.window.current().buffer.path", expected) end
    t.keys "!"
    t.settle()
  end
  for name, text in pairs(texts) do
    t.file("host/replace/" .. name, text[1])
  end
  for name, text in pairs(texts) do
    if text[2] then edit(replaced .. "/" .. name, text[2]) end
  end
  replace_in(replaced, { "one.txt", "two.txt", "sub" }, "hit$")
  accept(replaced .. "/one.txt")
  wait_for(function() return messages():find("Replaced 3 occurrences", 1, true) end, "the replacements")
  t.eq(text_of(replaced .. "/one.txt"), "new\n")
  t.eq(text_of(replaced .. "/two.txt"), "plain\n")
  t.eq(text_of(replaced .. "/sub/three.txt"), "a new\n")
  t.eq(text_of(replaced .. "/sub/dos.txt"), "new\r\n")
  t.eq(text_of(replaced .. "/sub/skipped.txt"), "hit\n")

  local other = host:gsub("/p$", "/other")
  local on_disk = dir:gsub("/p$", "/other")
  local plain = t.file("host/other/real/plain.txt", "plain\n")
  t.eq(t.proc.run("ln", "-s", "real", on_disk .. "/link").code, 0)
  t.eq(t.proc.run("ln", "-s", "real", on_disk .. "/alias").code, 0)
  t.eq(t.proc.run("ln", plain, on_disk .. "/hard.txt").code, 0)
  t.file("host/other/ends/blank.txt", "$\r\n")
  t.file("host/other/ends/either.txt", "bar\r\n")
  t.file("host/other/ends/anchor.txt", "foo\r\nfoo\n")
  t.file("host/other/failed/first.txt", "hit\n")
  t.file("host/other/failed/open.txt", "plain\n")
  t.file("host/other/partial/first.txt", "hit\n")
  t.file("host/other/partial/open.txt", "plain\n")
  t.file("host/other/cut/open.txt", "plain\n")
  t.file("host/other/swap.txt", "hit\n")
  t.file("host/other/next.txt", "hit in a different file\n")
  t.file("host/other/draft.txt", "hit\n")

  local through = other .. "/link/plain.txt"
  for _, marked in ipairs {
    { other .. "/real", "plain.txt" }, { other, "real" }, { other .. "/alias", "plain.txt" },
  } do
    edit(through, "hit\n")
    replace_in(marked[1], { marked[2] }, "hit")
    accept()
    wait_for(function() return text_of(through) == "new\n" end, "the edit through " .. marked[1])
  end
  edit(through, "onlyhere\n")
  replace_in(other, { "hard.txt" }, "onlyhere")
  wait_for(function() return messages():find("No matches for: onlyhere", 1, true) end, "the hard link")
  t.eq(text_of(through), "onlyhere\n")
  t.ok(text_of(other .. "/hard.txt") == nil)

  replace_in(other, { "ends" }, [[[$]\s]])
  accept()
  wait_for(function() return text_of(other .. "/ends/blank.txt") == "new\n" end, "the literal dollar")
  replace_in(other, { "ends" }, [[foo$|bar\s]])
  accept()
  wait_for(function() return text_of(other .. "/ends/either.txt") == "new\n" end, "the CR as a blank")
  t.eq(text_of(other .. "/ends/anchor.txt"), "new\r\nnew\n")

  local wrapper = t.file("hosttools/listing", [[#!/bin/sh
case " $* " in
  *" -- draft.txt "*)
    touch draft.started
    while [ ! -e draft.continue ]; do sleep 0.02; done ;;
  *" -- swap.txt "*)
    "$0.real" "$@" || exit $?
    mv swap.txt previous.txt && mv next.txt swap.txt
    exit $? ;;
  *" --files "*)
    case " $* " in
      *" failed "*) printf 'failed/first.txt\000'; echo 'no listing' >&2; exit 2 ;;
      *" partial "*) printf 'partial/first.txt\000'; exit 1 ;;
      *" cut "*) printf 'cut/open.txt'; exit 0 ;;
    esac ;;
esac
exec "$0.real" "$@"
]])
  t.eq(t.proc.run("chmod", "+x", wrapper).code, 0)
  t.eq(t.proc.run("mv", tools .. "/rg", tools .. "/rg.real").code, 0)
  t.eq(t.proc.run("mv", wrapper, tools .. "/rg").code, 0)
  -- The marked file changes after rg sees the match, before replacement begins.
  local before_swap = #messages()
  replace_in(other, { "swap.txt" }, "hit")
  wait_for(function()
    return messages():find("this is no longer the entry you confirmed", before_swap + 1, true)
  end, "the entry replaced during search")
  t.eq(t.proc.run("cat", on_disk .. "/swap.txt").stdout, "hit in a different file\n")
  t.ok(text_of(other .. "/swap.txt") == nil)
  -- The search used a draft that a second edit replaces while rg is running.
  edit(other .. "/draft.txt", "hit draft\n")
  replace_in(other, { "draft.txt" }, "hit")
  wait_for(function() return t.proc.run("test", "-e", on_disk .. "/draft.started").code == 0 end, "rg")
  t.lua [[ned.buffer.get("draft.txt"):insert(3, " changed")]]
  t.file("host/other/draft.continue", "")
  wait_for(function()
    return messages():find("draft.txt: buffer changed during the search", 1, true)
  end, "the draft edited during search")
  t.eq(text_of(other .. "/draft.txt"), "hit changed draft\n")
  for name, reason in pairs {
    failed = "no listing", partial = "Code%(1%)", cut = "incomplete result record",
  } do
    local path = other .. "/" .. name .. "/open.txt"
    edit(path, "hit\n")
    local before = #messages()
    replace_in(other, { name }, "hit")
    wait_for(function() return messages():find("Search incomplete: [^\n]*" .. reason, before + 1) end, reason)
    local _, runs = messages():sub(before + 1):gsub("Running rg in", "")
    t.eq(runs, 1, "checking the file list does not repeat the search notice")
    t.ok(not t.screen():find("Query replacing regexp", 1, true), t.screen())
    t.eq(text_of(path), "hit\n")
    t.ok(text_of(other .. "/" .. name .. "/first.txt") == nil)
  end
else
  print("remote-host/tramp: no rg on the host's PATH; the replacement's part is skipped")
end

t.eq(runs "open", 1, "one connection for all of it")
t.ok(runs "mux" > 5, "every run went through it")

