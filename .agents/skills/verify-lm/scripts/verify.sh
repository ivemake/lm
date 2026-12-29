#!/bin/sh
set -eu

usage() {
    printf '%s\n' 'Usage: verify.sh quick ROOT [PACKAGE [FILTER]] | verify.sh {full|vm} ROOT' >&2
    exit 2
}

[ "$#" -ge 2 ] || usage
mode=$1
case "$mode" in
    quick) [ "$#" -le 4 ] || usage ;;
    full|vm) [ "$#" -eq 2 ] || usage ;;
    *) usage ;;
esac
CDPATH= cd -- "$2"
shift 2
[ -f Cargo.toml ] && [ -f Cargo.lock ] || {
    printf '%s\n' 'ROOT must point to the lm workspace.' >&2
    exit 2
}

not_verified() {
    printf 'Real-microVM tests not verified: %s\n' "$1" >&2
    exit 2
}

if [ "$mode" = vm ]; then
    case "$(uname -s):$(uname -m)" in
        Linux:*)
            [ -c /dev/kvm ] && [ -r /dev/kvm ] && [ -w /dev/kvm ] ||
                not_verified '/dev/kvm is not accessible; use a KVM-capable runner.'
            ;;
        Darwin:arm64) ;;
        *) not_verified 'expected Linux with KVM or macOS on Apple Silicon.' ;;
    esac
    [ -n "${LM_FORWARD_TEST_IMAGE:-}" ] || not_verified 'set LM_FORWARD_TEST_IMAGE (see README).'
fi

if [ "$mode" != quick ] || [ "$#" -gt 0 ]; then
    CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-${HOME:?set HOME or CARGO_TARGET_DIR}/.cache}/lm/verify-target}
    mkdir -p -- "$CARGO_TARGET_DIR"
    export CARGO_TARGET_DIR
    export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
    export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
    export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
fi
export CARGO_TERM_COLOR=never
log=$(mktemp "${TMPDIR:-/tmp}/lm-verify.XXXXXX")
printf 'Verification log: %s\n' "$log"

check() {
    label=$1
    shift
    status=0
    printf 'Running %s\n' "$label"
    "$@" >"$log" 2>&1 || status=$?
    if [ "$label" = tests ]; then
        awk '/^test result: / { passed += $4; failed += $6; ignored += $8 }
             END {
                 printf "Tests: %d passed, %d failed, %d ignored\n", passed, failed, ignored
                 exit (passed + failed == 0)
             }' "$log" || {
            if [ "$status" -eq 0 ]; then
                printf '%s\n' 'No tests ran; check the package and test filter.' >&2
                status=1
            fi
        }
    fi
    if [ "$status" -ne 0 ]; then
        printf 'FAIL %s (exit %s); full log: %s\n' "$label" "$status" "$log" >&2
        tail -n 25 "$log" | tail -c 8192 >&2
        exit "$status"
    fi
    printf 'PASS %s\n' "$label"
}

if [ "$mode" = vm ]; then
    check tests cargo test --locked -p lm-runtime -p lm real_microvm_ -- --ignored --test-threads=1
else
    check format cargo fmt --all -- --check
    check unstaged-diff git diff --no-ext-diff --check --
    check staged-diff git diff --cached --no-ext-diff --check --
    case "$mode:$#" in
        quick:0) printf '%s\n' 'Tests not run (no package specified).' ;;
        quick:1) check tests cargo test --locked -p "$1" ;;
        quick:2) check tests cargo test --locked -p "$1" -- "$2" ;;
        full:0)
            check tests cargo test --locked --workspace --all-targets
            check clippy cargo clippy --locked --workspace --all-targets -- -D warnings
            ;;
    esac
fi

rm -f -- "$log"
