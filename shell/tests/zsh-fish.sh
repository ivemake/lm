#!/usr/bin/env bash
set -eu
unset _lm_shell_id LM_SHELL_ID FAIL_ID
fixture=$(mktemp -d "${TMPDIR:-/tmp}/lm-wrapper-test.XXXXXXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export PATH="$fixture:$PATH"
export FIXTURE="$fixture"
export ARGUMENT='a "quoted" shell $argument'
cat > "$fixture/lm" <<'STUB'
#!/bin/sh
set -eu
[ -z "${_lm_shell_id+exported}" ]
case "$1" in
    shell)
        case "$2" in
            init) cat "$INIT" ;;
            id)
                echo "$$"
                [ "${FAIL_ID:-0}" = 0 ]
                ;;
            *) exit 2 ;;
        esac
        ;;
    identity) echo "${LM_SHELL_ID:-none}" ;;
    *)
        [ "$#" -eq 3 ]
        [ "$1" = -- ]
        [ "$2" = "$ARGUMENT" ]
        [ -z "$3" ]
        IFS= read -r line
        [ "$line" = 'piped input' ]
        printf 'answer\n'
        printf 'diagnostic\n' >&2
        exit 130
        ;;
esac
STUB
chmod +x "$fixture/lm"

export INIT="$(dirname "$0")/../lm.zsh"
zsh -f -c '
    set -eu
    export FAIL_ID=1
    if source "$INIT"; then exit 1; fi
    (( ! $+functions[lm] ))
    unset FAIL_ID
    setopt allexport
    eval "$(command lm shell init zsh)"
    unsetopt allexport
    id=$(lm identity)
    source "$INIT"
    [[ -n "$id" && "$id" != none && $(lm identity | cat) == "$id" ]]
    [[ $(command lm identity) == none ]]
    fresh=$(zsh -f -c '\''source "$INIT" && lm identity'\'')
    [[ -n "$fresh" && "$fresh" != none && "$fresh" != "$id" ]]
    result=0
    printf "piped input\n" | lm -- "$ARGUMENT" "" > "$FIXTURE/out" 2> "$FIXTURE/err" || result=$?
    [[ $result == 130 ]]
'
printf 'answer\n' | cmp - "$fixture/out"
printf 'diagnostic\n' | cmp - "$fixture/err"

export INIT="$(dirname "$0")/../lm.fish"
fish --no-config -c '
    set -gx FAIL_ID 1
    if source "$INIT"; exit 1; end
    if functions -q lm; exit 1; end
    set -e FAIL_ID
    command lm shell init fish | source; or exit 1
    set -l id (lm identity); or exit 1
    source "$INIT"; or exit 1
    test -n "$id"; and test "$id" != none; or exit 1
    test (lm identity | cat) = "$id"; or exit 1
    test (command lm identity) = none; or exit 1
    set -l fresh (fish --no-config -c '\''source "$INIT"; and lm identity'\''); or exit 1
    test -n "$fresh"; and test "$fresh" != none; and test "$fresh" != "$id"; or exit 1
    printf "piped input\n" | lm -- "$ARGUMENT" "" > "$FIXTURE/out" 2> "$FIXTURE/err"
    test $status -eq 130
'
printf 'answer\n' | cmp - "$fixture/out"
printf 'diagnostic\n' | cmp - "$fixture/err"
