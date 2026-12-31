<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Agents

Use `\[agents.new_here]` to start an agent in the current directory or `\[agents.new_project]`
to start at the project root. The picker lists the agents that are installed, your default first.
Choose an agent and type your question.
Use `\[agents.new_worktree]` to give it a separate Git worktree and branch.

## Choose what to send

By default, if you select code before starting an agent here, the selection waits in the
agent's input for your question. To start with empty input and put Codex first in the picker,
add this to `init.lua`.

```lua
ned.opt.agents.default = "codex"
ned.opt.agents.new_sends_region = false
```

- Use `\[agents.send_target]` to choose the recipient for this project.
- `\[agents.toggle_sharing]` controls Claude IDE selection sharing. For ACP, use `\[agents.send]`.
- Use `\[agents.send]` to send a selection, marked files, the item at the cursor or the current file.
  Use `\[agents.send_diagnostics]` for errors and warnings at the cursor.
- Use `\[agents.ask]` to write a prompt. Use `\<agent-composer>\[composer.send]`
  in the composer or `\<opened-by-program>\[edit_session.finish]` in Claude's prompt.
- Use `\[live.back]` to return to your file. Once the agent finishes, use `\[agents.insert_reply]`
  to insert its last reply at the cursor.

In a conversation, ned inserts the agent's last answer. In a terminal, ned uses Claude's hook
or transcript. For Codex and Gemini CLI, it reads the screen.

If you started the agent in a shell, ned can read Codex's alternate screen.
For Gemini CLI or `codex --no-alt-screen` in a shell, use terminal copy mode.

## Chat with an agent in a buffer

In `\[agents.new_here]`, `\[agents.new_project]` or `\[agents.new_worktree]`, choose an agent
for a conversation through the Agent Client Protocol (ACP) or its terminal row for the CLI.
For agents in `agents.use_acp`, ned lists the conversation first, for example `codex`
followed by `codex in a terminal`.
Use `\[prefix.universal]` first to see the choices even with `agents.choose` off.

| Agent | What to install |
| --- | --- |
| Google Antigravity (`agy`) | `antigravity` |
| Amp | `amp-acp` |
| Claude Agent | `@agentclientprotocol/claude-agent-acp` (`claude-agent-acp`, about 330 MB) |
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

The default list leaves out Claude, which you can add with
`ned.opt.append("agents.use_acp", "claude")` in `init.lua`.
Claude Agent works with an Anthropic API key or a Console account.
With a claude.ai subscription, run Claude in a terminal. If you opted in to ACP, choose
`claude in a terminal`.

If you have the CLI, ned can install the Codex or Claude Agent adapter with npm.
Claude Agent needs Node.js 22 or later.

- Use `\[agents.install_adapter]` to install or repair the adapter.
  `\[agents.install_cancel]` stops the download and leaves running agents alone.
  If installation fails, see `Messages` and run the install command again.
- ned asks before updating its copy. Decline to keep using the old version. To remove ned's
  copy, delete `agents/codex` or `agents/claude` in ned's data directory.
- To use your own adapter, set `command` in `agents.acp_adapters`. Otherwise ned looks for
  the adapter in `PATH` before using its own copy.
- A start without an agent picker uses ACP only if the adapter is already installed.
  A command in `agents.program` or a folder on another host uses a terminal.

To add an ACP program, put its command and arguments in `init.lua` and include its label
in `agents.use_acp`. This example enables just the new agent and GitHub Copilot.

```lua
ned.opt.agents.acp_adapters = {
  helper = { command = "helper", args = { "--acp" }, label = "Helper" },
}
ned.opt.agents.use_acp = { "helper", "copilot" }
```

Set `ned.opt.agents.use_acp = {}` for terminals only. Hermes, Letta and Maki always
use terminals with the bundled settings.

- To answer a pending login while keeping your draft, use `\[agents.answer]` in the conversation.
- If the agent cannot log you in, log in once in a terminal, then use `\[agents.acp_retry]`.
- ned asks once per project whether agents may work there. `\[agents.acp_forget_trust]` forgets your yes.
- Write at the end of the buffer. Use `\<agent-conversation>\[composer.send]` to send and
  `\<agent-conversation>\[edit.newline]` to start another line. Pasting never sends.
  Follow-ups sent while the agent works wait together. Stopping the turn puts them and their attachments
  back in an empty prompt.
- On a file name or diff line, `\<on-agent-transcript>\[agents.visit]` opens the file in another window.
  On plain text it returns to the prompt.
- On a tool or thought, `\<on-agent-tool-output>\[fold.toggle]` shows or hides its details.
- Run `agents.previous_request` or `agents.next_request` by name to jump between requests.
  Typing or pasting in the transcript continues your draft.
- Use `\<agent-composer>\[composer.mention]` to find a file by name anywhere in the project.
  Quitting inserts a plain `@`.
- Recall prompts with `\<agent-composer>\[composer.previous]` and `\<agent-composer>\[composer.next]`.
  With an empty or unchanged recalled prompt, use `\<agent-conversation>\[agents.prompt_up]` on the first line
  and `\<agent-conversation>\[composer.next]` on the last.
- Type `/` for commands or `$` for skills. Accepting a completion fills in the prompt. Send it to run the command.
- Use `\<agent-conversation>\[agents.next_mode]` to cycle modes or run `agents.change_setting` to pick
  a model, effort or mode. Cycling skips modes that bypass approval. If the rules are unknown,
  ned asks you to choose.
- Start fresh with `\[agents.new_conversation]`. The buffer keeps your draft and attachments,
  folder, model, effort and mode. Sending `/clear` or `/new` alone clears the prompt and starts fresh
  unless the agent supplies that command.
- Return to an earlier conversation with `\[agents.resume]` if the agent lists saved sessions.
- `\[agents.send]` attaches context to the next prompt, starting the configured agent if needed.
  The line above the prompt shows what is attached. Recall a previous instruction to use it with that context.
- Paste a screenshot into the prompt or pick a picture with `\<agent-composer>\[composer.mention]`.
  Each picture can be up to 8 MiB. If the agent only accepts links, or ned cannot read or fit
  the picture, the agent gets a file link.
- Use `\<agent-conversation>\[agents.allow]` to allow once, `\<agent-conversation>\[agents.allow_always]`
  to always allow or `\<agent-conversation>\[agents.deny]` to deny.
  If the question is out of sight, the key takes you to it.
- To choose an option, move to its row and press `\<on-agent-permission>\[agents.answer]`.
  From an empty prompt, `\<agent-conversation>\[agents.prompt_up]` goes to the last option.
  Give the option half a second in full view, then press the key. Holding it cannot answer the next question.
- `\<agent-composer>\[composer.cancel]` discards the draft and its attachments. With an empty
  prompt and nothing attached, the same key stops the running turn.
- A file the agent writes through ned opens as a proposal. Nothing changes on disk before you keep it.
- `\[agents.cancel]` stops startup, login or the running turn and leaves any queued prompt unsent.
  After a disconnect, `\[agents.acp_retry]` reopens the conversation in the same buffer
  if the agent supports it.
- `\[agents.acp_log]` shows message names and timing for bug reports. It leaves out message bodies and error text.

## Change the model, reasoning effort or mode

Run `agents.change_setting` with `\[command.execute]` to choose a setting and its value for this conversation.
`\[agents.next_mode]` cycles through modes, skipping ones that bypass questions, such as Full access.

To set defaults for new conversations, include the adapter command with its settings in
`init.lua`. This starts Codex in Read-only with Fast mode on.

```lua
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
by name, project, space or state.

- Use `\<live-panel>\[list.preview]` to check a session without leaving Live.
  Use `\<live-panel>\[list.visit]` to open it.
- To send selected text to a particular session, use `\[live.side_focus]`
  and then `\<live-panel>\[live.send_selection]` on the recipient.
- Use `\<live-panel>\[live.kill]` to close an agent or terminal
  or `\<live-panel>\[live.close_finished]` to close the finished ones.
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
See the `spaces` guide if you only see sessions in the current space.

## Review changes

Use `\[agents.review]` to see changes since the last finished review or the session's first Git checkpoint.
If that checkpoint has expired, ned starts at the oldest one left. Your edits appear too and can be rejected.
Use `\[prefix.universal]` first to choose a checkpoint.
In the review, `\<agent-review>\[review.reject]` restores earlier text after confirmation.
If ned cannot tell who added a file, Reject leaves it pending. Reject also stops before
saving an open file through a hard link to that addition or to a file you kept.

For proposed edits, use `\<agent-review>\[review.keep]` to include a hunk or
`\[review.reject]` to leave it out. Use `\<agent-review>\[review.finish]` to apply
the kept hunks or `\[review.abort]` to reject the proposal.
If saving fails after the edit reaches the buffer, use `\[review.finish]` to retry.
Aborting then leaves the edit in the buffer.

## Check a request

Use `\[notify.act]` to answer an agent's request to ned.
Read the action before allowing it. The `ned-api log` buffer lists requests and changes.
These permissions cover ned's API. A program in the agent's shell runs as your user.
