#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

# Ubuntu 26.04 has GNU findutils and uutils coreutils 0.8.0. The sample file has four
# bytes and two hard links. Its fractional timestamp is exactly representable by stat.
tool=${0##*/}
case "$tool:$*" in
  "stat:--version"|"ls:--version") echo "$tool (uutils coreutils) 0.8.0"; exit ;;
  "ls:-ldn -L -- /") printf 'drwxr-xr-x 3 0 0 4096 1761974605.125000000 /\n'; exit ;;
  "ls:-ldn -- ./a.txt"|"ls:-ldn -L -- $HOME/a.txt")
    for path do :; done
    printf '%s\n' "-rw-r--r-- 2 0 0 4 1761974605.125000000 $path"; exit ;;
  "find:-H / -mindepth 0 -maxdepth 0 -ignore_readdir_race -printf %y %m %s %T@ %U %G %n %D %i")
    printf 'd 755 4096 1761974605.1250000000 0 0 3 31 2'; exit ;;
esac

case $tool in
  find)
    case "$*" in
      "-H . -mindepth 1 -maxdepth 1 -ignore_readdir_race -printf m\0%f\0%y\0%m\0%s\0%T@\0%U\0%G\0%n\0%D\0%i\0%l\0")
        [ "$PWD" = "$HOME" ] || exit 1
        path=a.txt ;;
      "-H $HOME/a.txt -maxdepth 0 -printf m\0%p\0%y\0%m\0%s\0%T@\0%U\0%G\0%n\0%D\0%i\0%l\0")
        path=$2 ;;
      *) exit 1 ;;
    esac
    printf '%s\0' m "$path" f 644 4 1761974605.1250000000 0 0 2 31 45 ''
    ;;
  stat)
    [ "$1" = -L ] && shift
    option=$1; fmt=$2; shift 2
    [ "$1" = -- ] || exit 1
    shift
    case "$option:$fmt" in
      '--printf:%f %s %.9Y %u %g %h %d %i %t %T'|'--printf:%f %s %.9Y %u %g %h %d %i %t %T\n')
        time=1761974605.125000000 ;;
      '-c:%f %s %Y %u %g %h %d %i %t %T') time=1761974605 ;;
      *) exit 1 ;;
    esac
    status=0
    for path do
      case "$path" in
        /) printf '41ed 4096 %s 0 0 3 31 2 0 0' "$time" ;;
        ./a.txt|a.txt|"$HOME/a.txt") printf '81a4 4 %s 0 0 2 31 45 0 0' "$time" ;;
        *) echo "stat: cannot stat '$path': No such file or directory (os error 2)" >&2; status=1; continue ;;
      esac
      case "$option:$fmt" in -c:*|*'\n') printf '\n';; esac
    done
    exit "$status"
    ;;
  *) echo "$tool: unsupported arguments: $*" >&2; exit 1 ;;
esac
