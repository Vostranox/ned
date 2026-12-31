#!/usr/bin/env bash
# sample.sh -- language-layer probe for ned
set -euo pipefail

readonly NAME="probe"
COUNT=0

log() {
    local level="$1"
    shift
    echo "[$level] $*" >&2
}

process_file() {
    local file="$1"
    if [[ -f "$file" ]]; then
        while IFS= read -r line; do
            COUNT=$((COUNT + 1))
            case "$line" in
                \#*)
                    continue
                    ;;
                *)
                    log info "line: $line"
                    ;;
            esac
        done < "$file"
    elif [[ -d "$file" ]]; then
        for f in "$file"/*; do
            process_file "$f"
        done
    else
        log warn "missing $file"
    fi
}

cat <<EOT
Heredoc with $NAME and (parens)
EOT

result=$(echo "$NAME" | tr 'a-z' 'A-Z')
process_file "${1:-.}"
echo "$result $COUNT"
