#!/usr/bin/env bash
set -eu
unset _lm_shell_id LM_SHELL_ID
fixture=$(mktemp -d "${TMPDIR:-/tmp}/lm-wrapper-test.XXXXXXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export PATH="$fixture:$PATH"
export INIT="$(dirname "$0")/../lm.bash"
cat > "$fixture/lm" <<'STUB'
#!/usr/bin/env bash
set -eu
if [[ $1 == shell && $2 == id ]]; then echo "$$"; exit; fi
if [[ $1 == identity ]]; then echo "${LM_SHELL_ID:-none}"; exit; fi
[[ "$1" == '--' && "$2" == 'a "quoted" shell $argument' ]]
printf 'answer\n'
printf 'diagnostic\n' >&2
exit 130
STUB
chmod +x "$fixture/lm"
source "$INIT"
id=$(lm identity)
source "$INIT"
[[ $id != none && $(lm identity | cat) == "$id" ]]
[[ $(command lm identity) == none ]]
[[ $(bash --noprofile --norc -c 'source "$INIT"; lm identity') != "$id" ]]
status=0
lm -- 'a "quoted" shell $argument' > "$fixture/out" 2> "$fixture/err" || status=$?
[[ $status == 130 && $(cat "$fixture/out") == answer && $(cat "$fixture/err") == diagnostic ]]
