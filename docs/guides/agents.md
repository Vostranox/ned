<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Agents

Use `\[agents.new_here]` to start an agent in the current directory, `\[agents.new_project]`
for the project root or `\[agents.new_worktree]` for a new Git worktree and branch.

When the picker offers both `codex` and `codex in a terminal`, choose `codex` for a
conversation in a ned buffer over the Agent Client Protocol (ACP). The second row
starts the command-line interface. An agent with only one way to run appears
under its name alone.

Use `\[prefix.universal]` before the start command to see the picker even when
`agents.choose` is off. This also bypasses a custom `agents.program` for this start.
For installation and Claude login options, see **Set up ACP** below.

## Choose what to send

Starting an agent here or at the project root includes the active selection by default.
It appears as an attachment to your first ACP prompt or as text in the terminal input.
To start with empty input and put Codex first in the picker, add this to `init.lua`.

```lua
-- Start Codex without attaching the selection
ned.opt.agents.default = "codex"
ned.opt.agents.new_sends_region = false
```

- Choose the recipient for this project with `\[agents.send_target]`.
- Use `\[agents.send]` to send a selection, marked files, the item at the cursor or the current file.
  In ACP, look for **Attached** above the prompt. To share selections with Claude IDE
  automatically, use `\[agents.toggle_sharing]`.
- Use `\[agents.send_diagnostics]` for diagnostics at the cursor. Use `\[prefix.universal]` once
  before the command for the whole buffer or twice for the project.
- Use `\[agents.ask]` to write a prompt. Send it with `\<agent-composer>\[composer.send]`
  in the composer or `\<opened-by-program>\[edit_session.finish]` in Claude's external editor.
- Return to your file with `\[live.back]`. When the agent finishes, use `\[agents.insert_reply]`
  to insert its last answer at the cursor.

For terminal agents, ned uses Claude's hook or transcript and reads the Codex or Gemini CLI
screen. If you started the agent yourself in a shell, ned can read Codex's alternate screen.
Use terminal copy mode for Gemini CLI or `codex --no-alt-screen` in that shell.

## Write an ACP prompt

The first time you start an ACP agent, ned asks for permission to work in the project
or, outside a project, the current folder. The grant covers **all ACP agents**.
Use `\[agents.acp_forget_trust]` to have ned ask again next time.

If login needs an answer, use `\[agents.answer]` in the conversation to keep your draft.
If login fails, sign in through the terminal and try `\[agents.acp_retry]`.

- Type at the end of the buffer. Press `\<agent-conversation>\[composer.send]` to send or
  `\<agent-conversation>\[edit.newline]` for a new line. Pasting never sends.
- Use `\<agent-composer>\[composer.mention]` to find a project file. Choose once to insert
  the path at each cursor or replace each selection. Cancel to insert a plain `@`.
- Paste a screenshot or choose a picture with the same file picker. A picture attaches
  once even with several cursors. You can send pictures without text.
  Each picture can be up to 8 MiB. If the agent only accepts links or ned cannot read
  or fit a file, ned sends a link. Oversized pastes fail.
- Recall prompts with `\<agent-composer>\[composer.previous]` and `\<agent-composer>\[composer.next]`.
  In an empty or unchanged recalled prompt, `\<agent-conversation>\[agents.prompt_up]` on
  the first line and `\<agent-conversation>\[composer.next]` on the last also work
  when no question is open.
- Start with `/` for commands or `$` for skills. Accept a completion, then send it to run it.

## Read replies and copy code

Typing or pasting in the transcript continues your draft.
Run `agents.previous_request` or `agents.next_request` to jump between requests.

- Use `\<on-agent-transcript>\[agents.visit]` to follow a link or open a file or diff line
  in another window. On plain text it returns to the prompt.
- On a tool or thought without a file target, `\<on-agent-tool-output>\[agents.visit]`
  shows or hides the details.
- To copy a whole code block, click its copy icon at the top right or put the cursor
  inside it and press `\<agent-conversation>\[agents.copy_code]`.
  To select the code instead, run `agents.select_code`.

## Stop a turn or quit

- Use `\<agent-composer>\[composer.cancel]` to discard your draft and attachments.
  With the prompt empty and nothing attached, the same key stops the turn.
- Use `\[agents.cancel]` to stop a turn, startup, login or a setting change without
  discarding your draft. Follow-ups sent during a turn wait together. Stopping the
  turn returns them unsent to an empty prompt. If you already have a draft, use
  `\<agent-composer>\[composer.previous]` to recall the queued text and attachments.
- Send `/quit` to end the agent after confirmation and leave the transcript open.
- Use `\[agents.new_conversation]` to start fresh in the same buffer with the same
  draft, attachments, folder, model, effort and mode. Send `/clear` or `/new` alone
  to start fresh and discard the draft and attachments.

If the agent supplies its own `/quit`, `/clear`, `/new` or `/model`, that command takes
precedence over ned's version.

## Answer a question or grant permission

When the agent needs input, Live shows `waiting` and the mode line marks the agent by default.
Run `agents.answer` from the prompt to go to the first option while keeping your draft.
From an empty prompt, `\<agent-conversation>\[agents.prompt_up]` goes to the last option.
Move to an option with the arrow keys and press `\<on-agent-permission>\[agents.answer]`.

- A form appears just above the draft, one question at a time. You can also double-click
  an answer. To type a reply in the minibuffer, choose **Enter an answer…** or, when
  Codex offers it, **None of the above**. Your replies appear in the transcript.
  ned sends the form when you answer the last question. If a form stays open after
  the turn ends, `\[agents.cancel]` dismisses it.
- For a permission request, read the action and the scope of the grant. Give the option
  half a second in full view before answering. Holding a key cannot answer the next question.
  When offered, use `\<agent-conversation>\[agents.allow]` to allow once,
  `\<agent-conversation>\[agents.allow_always]` to always allow or
  `\<agent-conversation>\[agents.deny]` to deny once. If the option is out of sight or
  you need to choose between several options, the key takes you to the question.

## Change the model, reasoning effort or mode

When the agent is idle, type `/model` and send it to see the available models.
If the popup is open, accept the completion first, then send the command.
After you choose a model, ned asks for reasoning effort if the model offers several levels.
Choose the current model to change only the effort. Canceling the effort picker keeps the
model you chose and the effort reported by the agent.

To change one setting directly, run `agents.change_setting` with `\[command.execute]`.
In Codex, `\<agent-conversation>\[agents.next_mode]` cycles through known modes, skipping
Full access. With other agents, or if there is no other known Codex mode, you choose from
the modes the agent offers.

To set defaults for new conversations, include the adapter command with its settings in
`init.lua`. This starts Codex in Read-only with Fast mode on.

```lua
-- Set Codex defaults for new ACP conversations
ned.opt.agents.acp_adapters = {
  codex = {
    command = "codex-acp", label = "Codex",
    settings = { mode = "read-only", ["fast-mode"] = "on" },
  },
}
```

## Follow several sessions

Open `\[live.side]` to see agents and terminals together.
Hover over a row to check its directory. Use `\<live-panel>\[live.filter]` to narrow
by name, kind, directory, space or state.

- Use `\<live-panel>\[list.preview]` to check a session without leaving Live.
  Use `\<live-panel>\[list.visit]` to open it.
- To send selected text to a particular session, use `\[live.side_focus]`
  and then `\<live-panel>\[live.send_selection]` on the recipient.
- Use `\<live-panel>\[live.kill]` to close an agent or terminal.
  For a terminal, answer `y` to close it or `n` to keep it open.
  Use `\<live-panel>\[live.close_finished]` to close finished entries matching the filter after confirmation.
- Use `\[agents.next_waiting]` to reach an agent that needs input.
  In `\[agents.list]`, use `\<agent-list>\[agents.cancel]` to interrupt a turn
  or `\<agent-list>\[agents.kill]` to end the agent.

## Return to a session

Use `\[agents.resume]` to choose an earlier ACP conversation or terminal agent session.
The list shows the age of each session when known. In a reopened ACP conversation,
`\<agent-composer>\[composer.previous]` recalls requests from its history.
By default, `session.resume_agents` reconnects saved ACP conversations when you first show them,
even for agents you removed from `agents.use_acp`. Turn it off to open them stopped with their
drafts. Use `\[agents.acp_retry]` to reconnect or to start a draft that has no saved session.

A queued prompt comes back unsent, with its attachments. If you had started another draft,
use `\<agent-composer>\[composer.previous]` to see the queued prompt and
`\<agent-composer>\[composer.next]` to return to your draft. If you edit a recalled prompt
and move on, the edited version stays in this thread's history.

If a saved mode is unavailable, run `agents.change_setting` to pick another mode.
If the agent offers none, choose **Reset mode** and confirm that you want to use its default.
Send the queued prompt again when ready.

Use `\[agents.next_attention]` to catch a question, a failure or a finished turn
you haven't seen. Choose which states to follow with `modeline.agent_states`.

In the agents list, use `\<agent-list>\[agents.copy_resume]` to copy the command
to resume a terminal agent session. For the terminal and agent picker together, use `\[live.switch]`.
Set `live.group_by` to `"space"` to group sessions by space. See the `spaces` guide.

After a disconnect, use `\[agents.acp_retry]` to reopen a supported conversation in the
same buffer. `\[agents.acp_log]` shows message names and timing for bug reports.
It omits message bodies and error text.

## Review changes

A Git checkpoint records the state of the worktree. Use `\[agents.review]` to see
changes since the last finished review or the agent's first checkpoint. If it expired,
ned uses the oldest checkpoint left. Use `\[prefix.universal]` first to choose one.

**Your edits are included.** In a checkpoint review, `\<agent-review>\[review.reject]`
restores the earlier text after confirmation. Use `\<agent-review>\[review.keep]` to mark
a change reviewed. On a file heading these commands affect every hunk in the file.
Use `\<agent-review>\[review.undo]` to reverse a decision, including a rejection.
Use `\<agent-review>\[review.finish]` to record a new checkpoint.

If ned cannot tell who added a file, Reject leaves it pending. Reject also stops before
saving through a hard link to that addition or to a file you kept.

When an ACP agent requests a file write through ned, you get a proposal. Keep the
hunks you want and reject the others. `\<agent-review>\[review.finish]` applies the kept
hunks. If saving fails after the edit reaches the buffer, repeat the command to retry.
`\<agent-review>\[review.abort]` rejects a pending proposal and leaves applied edits in place.

## Check a request

Use `\[notify.act]` to answer an agent's request to ned.
Read the action before allowing it. The `ned-api log` buffer lists requests and changes.
These permissions cover ned's API. A program in the agent's shell runs as your user.

## Set up ACP

To enable Claude Agent, add `ned.opt.append("agents.use_acp", "claude")` to `init.lua`.
The bundled adapter uses an Anthropic API key or Console account. For a claude.ai
subscription, run Claude in a terminal. If you enabled ACP, choose `claude in a terminal`.

If you have the CLI, ned can install the Codex or Claude Agent adapter with npm.
Claude Agent needs Node.js 22 or later.

- Use `\[agents.install_adapter]` to install or repair the adapter.
  `\[agents.install_cancel]` stops the download and leaves running agents alone.
  If installation fails, see `Messages` and run the install command again.
- ned asks before updating its copy. Decline to keep using the old version. To remove ned's
  copy, delete `agents/codex` or `agents/claude` in ned's data directory.
- To use your own adapter, set `command` in `agents.acp_adapters`. Otherwise ned looks for
  the adapter in `PATH` before using its own copy.
- Without the picker, ned uses ACP only if the adapter is already installed.
  A custom `agents.program` runs the default agent in a terminal.
  Agents in SSH folders always use a terminal.

To add an ACP program, put its command and arguments in `init.lua` and include its table key
in `agents.use_acp`. Here `helper` is the key and `Helper` is the display name.
This example enables ACP for just the new agent and GitHub Copilot.

```lua
-- Add a custom ACP adapter
ned.opt.agents.acp_adapters = {
  helper = { command = "helper", args = { "--acp" }, label = "Helper" },
}
ned.opt.agents.use_acp = { "helper", "copilot" }
```

Set `ned.opt.agents.use_acp = {}` to start new agents in terminals only. Hermes, Letta and
Maki always use terminals with the bundled settings.

## ACP programs

| Agent | What to install |
| --- | --- |
| Google Antigravity (`agy`) | `antigravity` |
| Amp | `amp-acp` |
| Claude Agent | `@agentclientprotocol/claude-agent-acp` (`claude-agent-acp`) |
| Cline | `cline` |
| Codex | `@agentclientprotocol/codex-acp` (`codex-acp`) |
| GitHub Copilot | `@github/copilot` (`copilot`) |
| Cursor | `cursor-agent` |
| Devin | `devin` |
| Factory Droid | `droid` |
| Gemini CLI | `@google/gemini-cli` (`gemini`) |
| Grok Build | `@xai-official/grok` (`grok`) |
| Kilo | `@kilocode/cli` (`kilo`) |
| Kimi Code | `@moonshot-ai/kimi-code` (`kimi`) |
| Kiro CLI | `kiro-cli` |
| Muse Code | `muse` |
| OpenCode | `opencode` |
| Pi | `pi-acp` |
| Qoder CLI | `@qoder-ai/qodercli` (`qodercli`) |
| Qwen Code | `@qwen-code/qwen-code` (`qwen`) |
