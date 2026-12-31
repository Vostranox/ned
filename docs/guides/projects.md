<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Project settings

Use `\[project.find_file]` to open a file from the project root. ned starts at the file's directory
and looks up the tree. The nearest directory with a root marker wins.

To make `engine/` a project inside a repository, create an empty `engine/.project` file.
A directory with its own `.ned/` also starts a project.

Check the project name in the mode line. On a remote host, run a project command
after adding a marker to pick up the new root. Use `\[project.switch]` to return
to a project you have already opened.

These are the default markers. To add another one, edit the list in `init.lua`.

```lua
-- init.lua: the markers that make a project's root
ned.opt.project.root_markers = { ".git", ".project", ".ned" }
```

## Give a project a build command

Create `.ned/project.toml` at the root. This example sets the compiler for CMake, defines two
build tasks and selects clangd for C++ files. To start clangd automatically, put
`ned.opt.lsp.enable = true` in `init.lua` and run `\[settings.reload]` before opening a C++ file.
See the `languages` guide.

```toml
# .ned/project.toml
[env]
CXX = "/usr/bin/clang++"

[[tasks]]
name = "configure"
cmd = "cmake -B build -DCMAKE_BUILD_TYPE=Debug"

[[tasks]]
name = "build"
cmd = "cmake --build build"

[lsp.cpp]
cmd = ["clangd"]
```

- Run `\[project.run_task]` and choose `configure`, then run it again and choose `build`.
  Use `\[compile.kill]` to stop a build.
- To edit a command before running it, use `\<picker:tasks>\[project.run_task_alternate]`
  in the task list. Set `project.run_task_edit` to make editing the default.
  That key then runs the task immediately only when the picker shows the command.
- In the `inline` layout, both actions open the compile prompt so you can review the command.
- For a command you only need once, run `\[compile.project]` from a project buffer.

Use `\[locus.next]` to jump from the build output to a diagnostic.
After fixing it, use `\[compile.recompile]` to repeat the build.
For Windows projects in WSL, see the `files` guide before choosing a build command.

## Review what a project can run

To read the files before deciding, use `\<question:offer>\[project.trust_view]` when the question appears on a file visit.
When a command asks for trust, use `\<question:trust-project>\[project.trust_view]`.
Review the commands, environment and Lua code. Check any programs the repository's Git configuration
would run.

- In the review, `\<project-trust>\[project.trust]` accepts the settings shown.
  Use `\<project-trust>\[project.deny]` to decline.
- Open the review later with `\[project.review_trust]`.
  Use `\[project.revoke_trust]` to forget your decisions.
- After a change, use `\[project.review_trust]` to compare the new settings with the ones
  you accepted. Watch for a different working directory or program, even if the task name stayed the same.
- `project.trusted_dirs` skips the question for projects under the directories you list.
  Include a directory only if you also trust future changes, including updates pulled from Git.

```lua
-- init.lua: trust your own projects without asking
ned.opt.project.trusted_dirs = { "~/repos" }
```

## Choose tools for this project

- `[env]` sets variables for new programs in the project. For a session change, run `\[env.set]`.
  Use `\[lookup.executable]` to check which program ned finds.
- In `[lsp.cpp]`, put flags after the program in `cmd`. Use `init_options` for settings sent
  when the server starts. See the `languages` guide for settings across projects.
- Use `[formatter.cpp]` to choose a formatter for this project.

To build a configured CMake project without a task file, add this command to `init.lua`.
Look up `ned.compile.run` in `\[help.search]` for its arguments.

```lua
-- Build the current CMake project
ned.command.define("user.build", {
  doc = "Build the current CMake project.",
  run = function()
    local root = ned.project.find_root()
    if not root then return ned.message("Open a project first") end
    ned.compile.run({ command = "cmake --build build", cwd = root })
  end,
})
```
