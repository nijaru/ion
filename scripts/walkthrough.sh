#!/usr/bin/env bash
# Only the operator submits prompts. --check never launches Ion.
set -eu
keep=false
if [[ ${1:-} == --keep ]]; then
    keep=true
    shift
fi
if [[ $# == 1 && $1 == --check && $keep == false ]]; then
    check=true
elif [[ $# == 2 && -t 0 && -t 1 && ( $1 == http://* || $1 == https://* ) ]]; then
    check=false
else
    echo 'Usage: bash scripts/walkthrough.sh --check | [--keep] CHAT_BASE_URL MODEL' >&2
    exit 2
fi
cd "$(dirname "$0")/.."
ion=${CARGO_TARGET_DIR:-target}/debug/ion
[[ $ion == /* ]] || ion=$PWD/$ion
if ! $check && [[ ! -x $ion ]]; then
    echo 'Run cargo build --locked -p ion first' >&2
    exit 1
fi
bin=/usr/bin:/bin
# The macOS python3 shim tries to write an xcrun cache outside the workspace.
if [[ $(uname -s) == Darwin ]]; then
    python=$(xcrun --find python3)
    bin="${python%/*}:$bin"
fi
PATH=$bin command -v python3 >/dev/null || { echo 'Python 3 is required' >&2; exit 1; }
root=$(mktemp -d /tmp/ion-walkthrough.XXXXXXXX)
cleanup() {
    if $keep; then
        printf '\nRetained private run: %s\n' "$root" >&2
    else
        rm -rf -- "$root"
    fi
}
trap cleanup EXIT
if ! $check; then
    # Record the checkout separately: the executable may predate local edits.
    {
        printf 'UTC: %s\n' "$(date -u +%FT%TZ)"
        printf 'Checkout: %s\n' "$(git describe --always --dirty 2>/dev/null || echo unknown)"
        printf 'Binary checksum and size: '; cksum < "$ion"
        printf 'Platform: %s\n' "$(uname -srm)"
        printf 'TERM: %s; rows columns: %s\n' "${TERM:-xterm-256color}" "$(stty size || echo unknown)"
        printf 'Model: %s\n' "$2"
    } > "$root/run.txt"
fi
mkdir "$root/home" "$root/cart" "$root/tmp"
cd "$root/cart"
cat >cart.py <<'PY'
def total(prices, discount):
    return sum(prices) - discount
PY
cat >test_cart.py <<'PY'
import unittest
from cart import total


class TestCart(unittest.TestCase):
    def test_discount(self):
        self.assertEqual(total([3, 4], 2), 5)

    def test_cart_never_owes_money(self):
        self.assertEqual(total([2], 5), 0)
PY
printf '%s\n' 'All prices are integer cents. A coupon may reduce the total to zero, never below.' > README.md
isolated() {
    env -i HOME="$root/home" ION_HOME="$root/ion" TMPDIR="$root/tmp" \
        XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache" \
        LANG=en_US.UTF-8 TERM="${TERM:-xterm-256color}" PATH="$bin" \
        "$@"
}
if $check; then
    # Check the starting failure, not just a nonzero exit (e.g. import error).
    if output=$(isolated python3 -B -m unittest -v 2>&1); then
        echo 'Expected the discount regression' >&2
        exit 1
    fi
    [[ $output == *'AssertionError: -3 != 0'* && $output == *'Ran 2 tests'* && $output == *'FAILED (failures=1)'* ]] || {
        printf '%s\n' "$output" >&2
        exit 1
    }
    exit 0
fi
isolated "$ion" use walkthrough "$2" --wire chat --endpoint "$1"
printf 'Run directory: %s\n' "$root"
while true; do
    isolated "$ion" --workspace-write --no-instructions --session "$root/session.db" \
        --tools read,write,edit,bash,ls,find,grep,codemode || {
        status=$?
        keep=true
        exit "$status"
    }
    printf '\nReopen this session? [y/N] '
    read -r answer && [[ $answer == y ]] || break
done
