# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Bash reads this in place of ~/.bashrc.

if [[ -r ~/.bashrc ]]; then
  . ~/.bashrc
fi

if [[ -z "${__ned_integrated-}" && $- == *i* ]]; then
  __ned_integrated=1
  __ned_ran=
  __ned_empty=
  __ned_native_pwd=
  if builtin pwd -W >/dev/null 2>&1; then __ned_native_pwd=1; fi

  # An empty or cancelled line skips PS0 and has no command block to close.
  # kitty-shell-cwd accepts raw paths without percent-encoding.
  __ned_precmd() {
    local status=${1:-$?}
    if [[ -n "$__ned_ran" ]]; then
      builtin printf '\e]133;D;%s\a' "$status"
      __ned_ran=
    fi
    local dir=$PWD
    if [[ -n $__ned_native_pwd ]]; then
      # Git Bash's pwd -W resolves drive letters and MSYS mount points for the editor.
      dir=$(builtin pwd -W)
      [[ $dir == /* ]] || dir=/$dir
    fi
    builtin printf '\e]7;kitty-shell-cwd://%s%s\a' "${HOSTNAME-}" "$dir"
    return "$status"
  }

  # Before Bash 4.3, fc cannot name the running command with -0 and
  # HISTCMD can be 1 throughout PROMPT_COMMAND. Compare actual entry numbers.
  if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 3) )); then
    __ned_old_history=1
  fi
  __ned_history() {
    local entry number line expected=${__ned_history_number-}
    __ned_history_number=
    if ! entry=$(builtin history 1 2>/dev/null); then
      return 0
    fi
    entry=${entry#"${entry%%[! ]*}"}
    number=${entry%%[!0-9]*}
    if [[ $1 == prompt ]]; then
      __ned_history_number=$((${number:-0} + 1))
    elif [[ -o history && -n $number && $number == "$expected" ]]; then
      # history 1 includes the user's timestamp, possibly with no separator.
      # In a subshell, write only the last entry to the capture pipe. The
      # history file format puts the timestamp on a line of its own.
      if [[ -n ${HISTTIMEFORMAT-} ]]; then
        line=$({ HISTSIZE=1 && builtin history -w /dev/stdout; } 2>/dev/null) || return 0
        [[ $line == *$'\n'* ]] || return 0
        line=${line#*$'\n'}
        [[ $entry == "$number"??*"$line" ]] || return 0
      else
        line=${entry#"$number"??}
      fi
      __ned_emit_command "$line"
    fi
  }

  __ned_mark_prompt() {
    local status=$?
    if [[ -n ${__ned_old_history-} ]]; then
      __ned_history prompt
    else
      __ned_history_number=${HISTCMD-}
    fi
    __ned_continued=
    if [[ "$PS1" != *'133;B'* ]]; then
      PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
    fi
    if [[ "${PS2-}" != *'133;'* ]]; then
      PS2='\[\e]133;P;k=s\a\]'"${PS2-}"'\[\e]133;B\a\]'
      if shopt -q promptvars; then
        PS2+='${__ned_empty:0:$((__ned_continued=1,0))}'
      fi
    fi
    if [[ -z "${__ned_ps0-}" ]]; then
      # With extdebug, PS1 substitutions inherit DEBUG. Arm it after they finish.
      local arm='${__ned_empty:0:$((__ned_at_prompt=1,0))}'
      PS1=${PS1%"$arm"}
      if shopt -q promptvars; then
        PS1+=$arm
        return "$status"
      fi
    fi
    return "$((__ned_at_prompt = 1, status))"
  }

  # Read the exit status before user hooks and mark PS1 after they rebuild it.
  # Trim string hooks to avoid an empty command between semicolons.
  __ned_install_prompt() {
    if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
      local hook
      local -a user_hooks=()
      for hook in "${PROMPT_COMMAND[@]}"; do
        case "$hook" in __ned_precmd|__ned_mark_prompt|'') ;; *) user_hooks+=("$hook");; esac
      done
      PROMPT_COMMAND=(__ned_precmd "${user_hooks[@]}" __ned_mark_prompt)
    else
      local pc="${PROMPT_COMMAND-}"
      while [[ "$pc" == *[[:space:]\;] ]]; do pc="${pc%?}"; done
      while [[ "$pc" == [[:space:]\;]* ]]; do pc="${pc#?}"; done
      PROMPT_COMMAND="__ned_precmd${pc:+; $pc}; __ned_mark_prompt"
    fi
  }
  __ned_install_prompt

  # Readline draws tabs as spaces and Bash can print a history expansion
  # below the input. Only the new entry belongs to this prompt.
  __ned_command() {
    [[ -o history && -n ${__ned_history_number-} ]] || return 0
    local start=$((${#__ned_history_number}+2))
    [[ $1 == "$__ned_history_number"$'\t'[\ *]* ]] || return 0
    __ned_emit_command "${1:start}"
  }

  __ned_emit_command() {
    (( ${#1} <= 1000 )) || return 0
    local line=$1
    # cmdhist can fold continuations into a single line with semicolons.
    if [[ -n $__ned_continued ]]; then
      shopt -q cmdhist && [[ $line == *$'\n'* ]] || return 0
    fi
    line=${line//\%/%25}
    line=${line//$'\n'/%0A}
    line=${line//$'\t'/%09}
    [[ $line != *[[:cntrl:]]* ]] || return 0
    line=${line//\;/%3B}
    builtin printf ';cmdline_url=%s' "${line// /%20}"
  }

  # Bash 5.3 can read the numbered entry in this shell, without forking.
  # fc is independent of HISTTIMEFORMAT, even when it is read-only.
  if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 3) )); then
    if shopt -q promptvars; then
      PS0="${PS0-}"'\e]133;C;bash${ __ned_command "${ builtin fc -l -1 2>/dev/null; }"; }\a${__ned_empty:0:$((__ned_ran=1,0))}'
      __ned_ps0=1
    fi
  fi

  # DEBUG restores hooks replaced by themes and supplies the mark on older Bash.
  __ned_preexec() {
    local status=$?
    if [[ ${PROMPT_COMMAND[0]-} != __ned_precmd* ]]; then
      # Bash already copied the hooks for this prompt. The PTY can infer input at the first keystroke.
      if [[ ${PROMPT_COMMAND[0]-} == "$BASH_COMMAND" || ${PROMPT_COMMAND[0]-} == "$BASH_COMMAND;"* ]]; then
        __ned_precmd "$status"
        builtin printf '\e]133;A\a' >&2
        __ned_at_prompt=1
      fi
      __ned_install_prompt
    elif [[ -z "${__ned_ps0-}" && -n "${__ned_at_prompt-}" && -z "${READLINE_LINE+set}" ]]; then
      __ned_at_prompt=
      if [[ "$BASH_COMMAND" != __ned_precmd* ]]; then
        builtin printf '\e]133;C;bash' >&2
        if [[ -n ${__ned_old_history-} ]]; then
          __ned_history command >&2
        elif [[ $BASH_COMMAND == *$'\t'* || -n $__ned_continued || -n ${PS0-} ]]; then
          # Inside DEBUG the running command is fc's entry -0.
          __ned_command "$(builtin fc -l -0 2>/dev/null)" >&2
        fi
        builtin printf '\a' >&2
        __ned_ran=1
      fi
    fi
    [[ -n "$1" ]] && return "$status"
    return 0
  }
  # Preserve the user's DEBUG trap, the status it reads and the previous last argument.
  eval "__ned_debug=($(builtin trap -p DEBUG))"
  if [[ -n "${__ned_debug[2]-}" ]]; then
    builtin trap "__ned_preexec status \"\$_\"; ${__ned_debug[2]}" DEBUG
  else
    builtin trap '__ned_preexec "" "$_"' DEBUG
  fi
  unset __ned_debug

  # Creating the file signals support for terminal.edit_input. Bash 3.2 lacks READLINE_LINE.
  # Accept only after ned has checked the line returned by the set binding.
  if [[ -n "${NED_SHELL_INPUT_FILE-}" ]] && [[ -o emacs || -o vi ]] \
    && (( BASH_VERSINFO[0] >= 4 )); then
    __ned_input=$NED_SHELL_INPUT_FILE
    unset NED_SHELL_INPUT_FILE
    __ned_serial=
    __ned_begin_input() { __ned_serial=; }
    __ned_digit() { __ned_serial+=$1; }
    __ned_write_input() {
      builtin printf '%s\n%s\0%s\0' "$1" \
        "${READLINE_LINE:0:READLINE_POINT}" "${READLINE_LINE:READLINE_POINT}" >|"$__ned_input"
    }
    __ned_report_input() {
      local request=$__ned_serial
      __ned_serial=
      [[ -n $request ]] || return
      case ":${HISTCONTROL-}:" in
        *:ignorespace:*|*:ignoreboth:*) __ned_write_input "$request:ignorespace" ;;
        *) __ned_write_input "$request" ;;
      esac
      {
        builtin printf '%s\nfc\n' "$request"
        builtin fc -lnr -1000
        builtin printf '\0\0'
      } >|"$__ned_input.history" 2>/dev/null
    }
    __ned_set_input() {
      local request=$__ned_serial
      __ned_serial=
      [[ -n $request ]] || return
      [[ -r "$__ned_input.draft.$request" ]] || return
      local serial= pre= post=
      {
        IFS= builtin read -r -d '' serial && [[ $serial == "$request" ]] &&
          IFS= builtin read -r -d '' pre && IFS= builtin read -r -d '' post
      } <"$__ned_input.draft.$request" || return
      READLINE_LINE=$pre$post
      READLINE_POINT=${#pre}
      __ned_write_input "$request"
    }
    for __ned_map in emacs vi-insert vi-command; do
      builtin bind -m "$__ned_map" -x '"\e[983042u": __ned_begin_input' 2>/dev/null
      for __ned_d in {0..9}; do
        builtin bind -m "$__ned_map" -x '"\e[98305'"$__ned_d"'u": __ned_digit '"$__ned_d" 2>/dev/null
      done
      builtin bind -m "$__ned_map" -x '"\e[983040u": __ned_report_input' 2>/dev/null
      builtin bind -m "$__ned_map" -x '"\e[983044u": __ned_set_input' 2>/dev/null
      builtin bind -m "$__ned_map" '"\e[983041u": accept-line' 2>/dev/null
    done
    unset __ned_map __ned_d
    : >|"$__ned_input"
  fi
fi
