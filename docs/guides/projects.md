<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Project settings

Use `\[project.find_file]` to choose a file in the current project. To find the root,
ned starts in the current file's directory and searches upward for the nearest root marker.

To make `engine/` a project inside a repository, create an empty `engine/.project` file.
A directory with its own `.ned/` also starts a project.

Check the project name in the mode line. On a remote host, run a project command
after adding a marker to pick up the new root. Use `\[project.switch]` to return
to a project you have already opened.

The default markers are `.git`, `.project` and `.ned`. To add another, append it in `init.lua`.

```lua
-- init.lua: the markers that make a project's root
ned.opt.append("project.root_markers", ".workspace")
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
- To edit the selected command first, use `\<picker:tasks>\[project.run_task_alternate]`.
  Set `project.run_task_edit` to `true` to swap the two actions.
  If the picker hides commands, as in the `inline` layout, both actions open the compile prompt.
- For a command you only need once, run `\[compile.project]` from a project buffer.

Use `\[locus.next]` to jump from the build output to a diagnostic.
After fixing it, use `\[compile.recompile]` to repeat the build.
For Windows projects in WSL, see the `files` guide before choosing a build command.

## Complete a build command

If you select text before running `\[compile.project]`, only the primary selection
fills the prompt. Use `\<prompt:shell-command>\[complete.at_point]` there to complete
a command, variable or file name. The primary cursor supplies the choices.
Other cursors complete matching prefixes of the same kind. In the middle of a
name, the rest of the name must match too.

For file names, spell the directory the same way at each cursor. ned escapes
each name for the shell and skips paths where quoting could change the directory.
Completing a directory moves past an existing slash so you can complete the next
part of the path.

## Review what a project can run

To inspect the settings before trusting them, use `\<question:offer>\[project.trust_view]`
when opening a file or `\<question:trust-project>\[project.trust_view]` when running a command.
Review `.ned/project.toml`, `.ned/project.lua` and the programs named in `.git/config`.

- In the review, `\<project-trust>\[project.trust]` accepts the settings shown.
  Use `\<project-trust>\[project.deny]` to decline.
- Open the review later with `\[project.review_trust]`.
  Use `\[project.revoke_trust]` to forget your decisions for this project.
- After a change, use `\[project.review_trust]` to compare the new settings with the ones
  you accepted. Watch for a different working directory or program, even if the task name stayed the same.
- `project.trusted_dirs` skips the question for projects under the directories you list.
  Include a directory only if you also trust future changes, including updates pulled from Git.

```lua
-- Only if you trust every project and future change in this folder
ned.opt.project.trusted_dirs = { "~/my-private-projects" }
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
