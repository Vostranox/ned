# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Fish 4 already sends OSC 133 prompt marks and OSC 7 directories.

if status is-interactive; and not set -q __ned_integrated; and test -n "$NED_SHELL_INPUT_FILE"
    set -g __ned_integrated 1
    set -g __ned_input "$NED_SHELL_INPUT_FILE"
    set -e NED_SHELL_INPUT_FILE
    set -g __ned_serial ''

    function __ned_begin_input
        set -g __ned_serial ''
    end

    function __ned_digit
        set -g __ned_serial "$__ned_serial$argv[1]"
    end

    function __ned_write_input
        # Strip only the newline added by commandline or string sub. The input may end in newlines.
        set -l pre (commandline --cut-at-cursor | string collect --no-trim-newlines)
        set pre (string split --right --max 1 \n -- "$pre")[1]
        set -l line (commandline | string collect --no-trim-newlines)
        set line (string split --right --max 1 \n -- "$line")[1]
        set -l post (string sub --start (math (string length -- "$pre") + 1) -- "$line" | string collect --no-trim-newlines)
        set post (string split --right --max 1 \n -- "$post")[1]
        printf '%s\n%s\0%s\0' "$argv[1]" "$pre" "$post" >$__ned_input
    end

    function __ned_report_input
        set -l request "$__ned_serial"
        set -g __ned_serial ''
        test -n "$request"; or return
        __ned_write_input "$request"
        begin
            printf '%s\nnul\n' "$request"
            builtin history search --max 1000 --null
            printf '\0\0'
        end >$__ned_input.history
    end

    function __ned_set_input
        set -l request "$__ned_serial"
        set -g __ned_serial ''
        test -n "$request"; or return
        test -r $__ned_input.draft.$request; or return
        set -l parts (string split0 <$__ned_input.draft.$request)
        test (count $parts) -eq 3; and test "$parts[1]" = "$request"; or return
        commandline --replace -- "$parts[2]$parts[3]"
        commandline --cursor (string length -- "$parts[2]")
        __ned_write_input "$request"
    end

    # Fish drops private CSI sequences other than CSI u.
    for mode in default insert visual (bind --list-modes)
        bind --mode $mode \e\[983042u __ned_begin_input
        for d in 0 1 2 3 4 5 6 7 8 9
            bind --mode $mode \e\[98305"$d"u "__ned_digit $d"
        end
        bind --mode $mode \e\[983040u __ned_report_input
        bind --mode $mode \e\[983044u __ned_set_input
        bind --mode $mode \e\[983041u execute
    end
    # The file signals support for input editing.
    printf '' >$__ned_input
end
