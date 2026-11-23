#!/bin/bash
# A loop whose next step is an address from a table, which a region answers from its own map instead
# of the dispatcher, and the poll in the middle of that loop: a thread that parks there has to be
# resumed at the step it stopped at, and the guest in this fixture stops at a signal it is sent while
# it dispatches, and again and again while a child of its spins. `dispatch.expected` is what the
# fixture's own checks print, since nothing but this machine can decide when a thread parks.
set -uo pipefail
cd "$(dirname "$0")/.."

MODES=${MODES:-"check trust"}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail=0
for mode in $MODES; do
    if ! ./target/release/koinevm translate tests/guest/dispatch.elf -o "$work/dispatch.$mode.wasm" \
            --bounds="$mode" > "$work/translate.log" 2>&1; then
        echo "FAIL dispatch bounds=$mode, translate:"; cat "$work/translate.log"; fail=1; continue
    fi
    timeout 120 node run.mjs "$work/dispatch.$mode.wasm" > "$work/out" 2> "$work/err"
    code=$?
    if ! diff -q tests/guest/dispatch.expected "$work/out" > /dev/null; then
        echo "FAIL dispatch bounds=$mode: output differs from the checks"
        diff tests/guest/dispatch.expected "$work/out" | head -20
        cat "$work/err"
        fail=1
        continue
    fi
    if [ "$code" != 0 ]; then
        echo "FAIL dispatch bounds=$mode, exit $code"
        cat "$work/err"
        fail=1
        continue
    fi
    echo "ok   dispatch bounds=$mode"
done

[ "$fail" -eq 0 ]
