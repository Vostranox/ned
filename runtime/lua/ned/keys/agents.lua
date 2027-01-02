-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

local transcript = {
  ["RET"]                        = ned.cmd.agents.visit,
  ["<remap> <edit.self_insert>"] = ned.cmd.agents.type_in_prompt,
  ["<remap> <edit.yank>"]        = ned.cmd.agents.type_in_prompt,
  ["<remap> <clipboard.paste>"]  = ned.cmd.agents.type_in_prompt,
}
ned.keymap.set_many("on-agent-transcript", transcript)
ned.keymap.set_many("on-agent-tool-output", transcript)

-- Only the options of the current question have this key.
ned.keymap.set("on-agent-permission", "RET", ned.cmd.agents.answer)

ned.keymap.set_many("agent-composer", {
  ["C-c C-c"] = ned.cmd.composer.send,
  ["C-c C-k"] = ned.cmd.composer.cancel,
  ["M-p"]     = ned.cmd.composer.previous,
  ["M-n"]     = ned.cmd.composer.next,
  ["@"]       = ned.cmd.composer.mention,
})

-- The read-only spans and the completion popup take precedence over the conversation.
ned.keymap.set_many("agent-conversation", {
  ["RET"]                    = ned.cmd.composer.send,
  ["S-RET"]                  = ned.cmd.edit.newline,
  ["M-RET"]                  = ned.cmd.edit.newline,
  ["C-j"]                    = ned.cmd.edit.newline,
  ["C-c C-l"]                = ned.cmd.agents.copy_code,
  ["C-c C-y"]                = ned.cmd.agents.allow,
  ["C-c C-a"]                = ned.cmd.agents.allow_always,
  ["C-c C-d"]                = ned.cmd.agents.deny,
  -- With a draft or attachments, fall through to the composer's discard key.
  ["C-c C-k"]                = { cmd = ned.cmd.agents.cancel, when = "agents.can_stop" },
  ["<up>"]                   = { cmd = ned.cmd.agents.prompt_up, when = "agents.prompt_up" },
  ["<down>"]                 = { cmd = ned.cmd.composer.next, when = "agents.history_down" },
  ["<backtab>"]              = ned.cmd.agents.next_mode,
  -- Keep a plain line break even where the scheme turns on electric indentation.
  ["<remap> <edit.newline>"] = ned.cmd.edit.newline,
})

ned.keymap.set_many("live-panel", {
  ["F"] = ned.cmd.live.toggle_follow,
  ["K"] = ned.cmd.live.close_finished,
  ["R"] = ned.cmd.buffer.rename,
  ["k"] = ned.cmd.live.kill,
  ["l"] = ned.cmd.live.copy_output,
  ["m"] = ned.cmd.live.actions,
  ["s"] = ned.cmd.live.send_selection,
})

ned.keymap.set_many("agent-list", {
  ["c"] = { cmd = ned.cmd.agents.cancel, when = "list.browsing" },
  ["k"] = { cmd = ned.cmd.agents.kill, when = "list.browsing" },
  ["l"] = { cmd = ned.cmd.agents.copy_resume, when = "list.browsing" },
  ["p"] = { cmd = ned.cmd.agents.ask, when = "list.browsing" },
  ["r"] = { cmd = ned.cmd.agents.review, when = "list.browsing" },
  ["z"] = { cmd = ned.cmd.checkpoint.list, when = "list.browsing" },
  ["m"] = { cmd = ned.cmd.agents.git_status, when = "list.browsing" },
  ["y"] = { cmd = ned.cmd.agents.allow, when = "list.browsing" },
  ["Y"] = { cmd = ned.cmd.agents.allow_always, when = "list.browsing" },
  ["n"] = { cmd = ned.cmd.agents.deny, when = "list.browsing" },
  ["R"] = { cmd = ned.cmd.buffer.rename, when = "list.browsing" },
  ["x"] = { cmd = ned.cmd.agents.toggle_sharing, when = "list.browsing" },
})

ned.keymap.set_many("agent-review", {
  ["C-c C-c"] = ned.cmd.review.finish,
  ["C-c C-k"] = ned.cmd.review.abort,
  ["K"]       = { cmd = ned.cmd.review.reject_all, when = "list.browsing" },
  ["S"]       = { cmd = ned.cmd.review.keep_all, when = "list.browsing" },
  ["k"]       = { cmd = ned.cmd.review.reject, when = "list.browsing" },
  ["s"]       = { cmd = ned.cmd.review.keep, when = "list.browsing" },
  ["u"]       = { cmd = ned.cmd.review.undo, when = "list.browsing" },
})
