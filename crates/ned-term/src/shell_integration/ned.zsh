# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

if [[ -z "${__ned_integrated-}" ]]; then
  typeset -g __ned_integrated=1
  typeset -g __ned_ran=
  typeset -g __ned_end=$'%{\e]133;D;%?\a%}'

  # kitty-shell-cwd accepts raw paths without percent-encoding.
  __ned_precmd() {
    local ned_status=$?
    if [[ -n "$__ned_ran" && ( ! -o promptsp || ! -o promptcr || "${PROMPT_EOL_MARK-}" != "${__ned_end}"* ) ]]; then
      builtin print -rn -- $'\e]133;D;'"$ned_status"$'\a'
    fi
    if [[ -n "$__ned_ran" && "${PROMPT_EOL_MARK-}" == "${__ned_end}"* ]]; then
      if [[ $__ned_ran == default ]]; then
        unset PROMPT_EOL_MARK
      else
        PROMPT_EOL_MARK=${PROMPT_EOL_MARK#"$__ned_end"}
      fi
    fi
    __ned_ran=
    builtin print -rn -- $'\e]7;kitty-shell-cwd://'"${HOST-}${PWD}"$'\a'
    # Themes may append a precmd hook which rebuilds PS1 after startup.
    precmd_functions=("${(@)precmd_functions:#__ned_mark_prompt}" __ned_mark_prompt)
    (( ${preexec_functions[(I)__ned_preexec]} )) || preexec_functions+=(__ned_preexec)
    __ned_mark_prompt
  }

  __ned_mark_prompt() {
    if [[ "$PS1" != *'133;B'* ]]; then
      PS1=$'%{\e]133;A\a%}'"$PS1"$'%{\e]133;B\a%}'
    fi
    if [[ "${PS2-}" != *'133;'* ]]; then
      PS2=$'%{\e]133;P;k=s\a%}'"${PS2-}"$'%{\e]133;B\a%}'
    fi
  }

  __ned_preexec() {
    (( ${precmd_functions[(I)__ned_precmd]} )) || precmd_functions=(__ned_precmd "${precmd_functions[@]}")
    # zsh supplies the entered line before history expansion or right-prompt repaint.
    local line=$1
    local -i length=${#line}
    if (( length <= 1000 )); then
      line=${line//\%/%25}
      line=${line//$'\n'/%0A}
      line=${line//$'\t'/%09}
    fi
    if (( length <= 1000 )) && [[ $line != *[[:cntrl:]]* ]]; then
      line=${line//\;/%3B}
      builtin print -rn -- $'\e]133;C;cmdline_url='"${line// /%20}"$'\a'
    else
      builtin print -rn -- $'\e]133;C\a'
    fi
    # PROMPT_SP draws the end-of-line marker before precmd, even on a partial line.
    __ned_ran=set
    if [[ -o promptsp && -o promptcr ]]; then
      (( ${+PROMPT_EOL_MARK} )) || __ned_ran=default
      PROMPT_EOL_MARK=$__ned_end${PROMPT_EOL_MARK-'%B%S%#%s%b'}
    fi
  }

  autoload -Uz add-zsh-hook
  add-zsh-hook precmd __ned_precmd
  add-zsh-hook preexec __ned_preexec

  # Creating the file tells ned that ZLE can report its input.
  if [[ -n "${NED_SHELL_INPUT_FILE-}" && -o zle ]]; then
    typeset -g __ned_input="$NED_SHELL_INPUT_FILE"
    unset NED_SHELL_INPUT_FILE
    zmodload -F zsh/parameter p:history 2>/dev/null
    typeset -g __ned_serial=
    __ned_begin_input() { __ned_serial=; }
    __ned_digit() { __ned_serial+=${KEYS[-2]}; }
    __ned_write_input() {
      builtin print -rn -- "$1"$'\n'"$LBUFFER"$'\0'"$RBUFFER"$'\0' >| "$__ned_input"
    }
    __ned_report_input() {
      local request=$__ned_serial
      __ned_serial=
      [[ -n $request ]] || return
      __ned_write_input "$request"
      # Expanding all of history would cost O(HISTSIZE) per report.
      local -a recent
      local -i n=HISTCMD
      while (( --n > 0 && $#recent < 1000 )) && (( ${+history[$n]} )); do
        recent+=("${history[$n]}")
      done
      {
        builtin print -r -- "$request"$'\n'nul
        (( $#recent )) && builtin print -rn -- "${(pj:\0:)recent}"$'\0'
        builtin print -rn -- $'\0\0'
      } >| "$__ned_input.history"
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
      } < "$__ned_input.draft.$request" || return
      LBUFFER=$pre
      RBUFFER=$post
      __ned_write_input "$request"
    }
    zle -N __ned_begin_input
    zle -N __ned_digit
    zle -N __ned_report_input
    zle -N __ned_set_input
    () {
      local map d
      for map in emacs viins vicmd; do
        bindkey -M "$map" $'\e[983042u' __ned_begin_input
        for d in {0..9}; do
          bindkey -M "$map" $'\e[98305'"$d"u __ned_digit
        done
        bindkey -M "$map" $'\e[983040u' __ned_report_input
        bindkey -M "$map" $'\e[983044u' __ned_set_input
        bindkey -M "$map" $'\e[983041u' accept-line
      done
    }
    : >| "$__ned_input"
  fi
fi
