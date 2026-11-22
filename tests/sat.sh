#!/bin/bash
# Saturating vector arithmetic: sqadd/uqadd and sqsub/uqsub at every width, compared byte for byte
# with the same source built for this machine. Each case saturates in both directions, so a lane
# that clamps one step late reads as a wrong answer rather than as a near miss.
set -uo pipefail
cd "$(dirname "$0")/.."

MODES=${MODES:-"check trust"}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if ! GUESTS=sat OPT=-O2 bash tools/build-guest.sh > "$work/build.log" 2>&1; then
    echo "FAIL sat, build:"; tail -20 "$work/build.log"; exit 1
fi

fail=0
for mode in $MODES; do
    if ! ./target/release/koinevm translate tests/guest/sat.elf -o "$work/sat.$mode.wasm" \
            --bounds="$mode" > "$work/translate.log" 2>&1; then
        echo "FAIL sat bounds=$mode, translate:"
        cat "$work/translate.log"
        fail=1
        continue
    fi
    timeout 120 node run.mjs "$work/sat.$mode.wasm" > "$work/out" 2> "$work/err"
    code=$?
    if ! diff -q tests/guest/sat.expected "$work/out" > /dev/null; then
        echo "FAIL sat bounds=$mode: output differs from the native run"
        diff tests/guest/sat.expected "$work/out" | head -20
        cat "$work/err"
        fail=1
        continue
    fi
    if [ "$code" != 0 ]; then
        echo "FAIL sat bounds=$mode, exit $code"
        cat "$work/err"
        fail=1
        continue
    fi
    echo "ok   sat bounds=$mode"
done

[ "$fail" -eq 0 ]
