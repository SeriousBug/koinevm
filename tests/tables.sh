#!/bin/bash
# A guest whose jump targets are values: a dense `switch`, which clang compiles to a table of offsets
# and a `br`, and a `goto *` through label addresses the image holds in data. Only the second set is
# named statically, so the first has no dispatch word and the run has to stop, translate the page the
# target is on, and carry on. `tables.expected` is what the same source prints on a real kernel.
set -uo pipefail
cd "$(dirname "$0")/.."

MODES=${MODES:-"check trust"}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail=0
for mode in $MODES; do
    if ! ./target/release/koinevm translate tests/guest/tables.elf -o "$work/tables.$mode.wasm" \
            --bounds="$mode" > "$work/translate.log" 2>&1; then
        echo "FAIL tables bounds=$mode, translate:"; cat "$work/translate.log"; fail=1; continue
    fi
    # The page a switch arm is on is not the page the entry is, and nothing in the image says where
    # the arm is: the run has to ask for it.
    pages=$(KOINEVM_TRACE_PAGES=1 timeout 120 node run.mjs "$work/tables.$mode.wasm" \
        > "$work/out" 2> "$work/err"; grep -c "^page " "$work/err")
    code=$?
    if ! diff -q tests/guest/tables.expected "$work/out" > /dev/null; then
        echo "FAIL tables bounds=$mode: output differs from the native run"
        diff tests/guest/tables.expected "$work/out" | head -20
        cat "$work/err"
        fail=1
        continue
    fi
    if [ "$pages" -lt 1 ]; then
        echo "FAIL tables bounds=$mode: no page was translated while the guest ran"
        cat "$work/err"
        fail=1
        continue
    fi
    if [ "$code" != 0 ]; then
        echo "FAIL tables bounds=$mode, exit $code"
        cat "$work/err"
        fail=1
        continue
    fi
    echo "ok   tables bounds=$mode ($pages pages translated at run time)"
done

[ "$fail" -eq 0 ]
