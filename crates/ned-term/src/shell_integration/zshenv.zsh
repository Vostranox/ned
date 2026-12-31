# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Restore ZDOTDIR first so zsh finds the user's startup files.

if [[ -n "${NED_ZSH_ZDOTDIR+set}" ]]; then
  ZDOTDIR="$NED_ZSH_ZDOTDIR"
else
  unset ZDOTDIR
fi
__ned_integration="${${(%):-%x}:A:h}/ned.zsh"
unset NED_ZSH_ZDOTDIR

if [[ -r "${ZDOTDIR-$HOME}/.zshenv" ]]; then
  source "${ZDOTDIR-$HOME}/.zshenv"
fi

if [[ -o interactive && -r "$__ned_integration" ]]; then
  source "$__ned_integration"
fi
unset __ned_integration
