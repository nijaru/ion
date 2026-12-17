#!/usr/bin/env bash
# Interactive only. Nothing is submitted to a model by this script.
set -eu
if [[ $# != 2 || ! -t 0 || ! -t 1 ]]; then
    echo 'Usage: bash scripts/walkthrough.sh CHAT_BASE_URL MODEL' >&2
    exit 2
fi
ion=$(cd "$(dirname "$0")/.." && pwd)/target/debug/ion
[[ -x $ion ]] || { echo 'Run cargo build -p ion first' >&2; exit 1; }
bin=/usr/bin:/bin
# The macOS python3 shim tries to write an xcrun cache outside the workspace.
if [[ $(uname -s) == Darwin ]]; then
    python=$(xcrun --find python3)
    bin="${python%/*}:$bin"
fi
PATH=$bin command -v python3 >/dev/null || { echo 'Python 3 is required' >&2; exit 1; }
root=$(mktemp -d /tmp/ion-walkthrough.XXXXXXXX)
trap 'rm -rf -- "$root"' EXIT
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
run() {
    env -i HOME="$root/home" ION_HOME="$root/ion" TMPDIR="$root/tmp" \
        XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache" \
        LANG=en_US.UTF-8 TERM="${TERM:-xterm-256color}" PATH="$bin" \
        "$ion" "$@"
}
run use walkthrough "$2" --wire chat --endpoint "$1"
while true; do
    run --workspace-write --no-instructions --session "$root/session.db" \
        --tools +ls,+find,+grep,+codemode
    printf '\nReopen this session? [y/N] '
    read -r answer && [[ $answer == y ]] || break
done
