#!/bin/bash
# Pairwise add and accumulate: sadalp/uadalp at every width, compared byte for byte with the same
# source built for this machine. Every case accumulates onto a destination the pattern chose, so a
# lane that was not accumulated, or one summed from the wrong pair, reads as a wrong answer. The
# eight-byte forms must leave the accumulator's upper half alone, and the print of the whole
# destination is what checks that.
set -uo pipefail
cd "$(dirname "$0")/.."

MODES=${MODES:-"check trust"}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if ! GUESTS=adalp OPT=-O2 bash tools/build-guest.sh > "$work/build.log" 2>&1; then
    echo "FAIL adalp, build:"; tail -20 "$work/build.log"; exit 1
fi

fail=0
for mode in $MODES; do
    if ! ./target/release/koinevm translate tests/guest/adalp.elf -o "$work/adalp.$mode.wasm" \
            --bounds="$mode" > "$work/translate.log" 2>&1; then
        echo "FAIL adalp bounds=$mode, translate:"
        cat "$work/translate.log"
        fail=1
        continue
    fi
    timeout 120 node run.mjs "$work/adalp.$mode.wasm" > "$work/out" 2> "$work/err"
    code=$?
    if ! diff -q tests/guest/adalp.expected "$work/out" > /dev/null; then
        echo "FAIL adalp bounds=$mode: output differs from the native run"
        diff tests/guest/adalp.expected "$work/out" | head -20
        cat "$work/err"
        fail=1
        continue
    fi
    if [ "$code" != 0 ]; then
        echo "FAIL adalp bounds=$mode, exit $code"
        cat "$work/err"
        fail=1
        continue
    fi
    echo "ok   adalp bounds=$mode"
done

[ "$fail" -eq 0 ]
