#!/bin/bash
# What a page translation costs while a guest waits for it.
#
# A run translates the code it reaches on demand: a jump into a page nothing has translated stops the
# run, asks the translator for the page, and resumes. That ask is inside the guest's own timeline, so
# every millisecond it costs is a millisecond the program spends not running: a program that sleeps
# for 60 ms sleeps for 60 ms plus whatever the translations in the window cost.
#
# The requests of one run are replayed into the translator on their own, which times the ask without
# a guest around it. Both bounds are wide: the point is to catch a translation that got an order of
# magnitude dearer, or a thread that stopped giving the host the CPU back, not to hold a machine to a
# microsecond. The sleep bound is the lateness a window holds: the guest's own engine compiles the
# loop and the callback while the timer waits, which is work it does natively too.
set -uo pipefail
cd "$(dirname "$0")/.."

work=$(mktemp -d)
guest="rootfs/debian/tmp/pages-check.mjs"
trap 'rm -rf "$work"; rm -f "$guest"' EXIT

if [ ! -x rootfs/debian/usr/bin/node ]; then
    echo "skip pages: the image has no node"
    exit 0
fi

# A big program doing a little work: the loop runs long enough that the engine compiles it and its
# libraries are reached, which is what asks for pages.
cat > "$guest" <<'JS'
let acc = 0;
for (let i = 0; i < 200000; i++) acc += performance.now();
let worst = 0;
for (let n = 0; n < 5; n++) {
  const at = performance.now();
  await new Promise((r) => setTimeout(r, 60));
  worst = Math.max(worst, performance.now() - at);
}
console.log(`worst sleep ${worst.toFixed(1)} ms`);
JS

if ! KOINEVM_DUMP_REQUESTS="$work/requests" bash tools/run-rootfs.sh /usr/bin/node /tmp/pages-check.mjs \
        > "$work/out" 2> "$work/err"; then
    echo "FAIL pages: the run failed"
    tail -20 "$work/err" "$work/out"
    exit 1
fi
requests=$(grep -c "^page " "$work/requests" || true)
if [ "${requests:-0}" -lt 100 ]; then
    echo "FAIL pages: the run asked for $requests pages, so there is nothing to time"
    cat "$work/out" "$work/err"
    exit 1
fi

line=$(node tools/replay-page.mjs ./target/release/koinevm "$work/requests")
echo "  $requests pages, $(cat "$work/out")"
echo "  $line"
median=$(sed -n 's/.*median \([0-9.]*\) ms.*/\1/p' <<< "$line")
if [ -z "$median" ]; then
    echo "FAIL pages: the replay printed no median"
    exit 1
fi
if ! awk -v m="$median" 'BEGIN { exit !(m <= 0.8) }'; then
    echo "FAIL pages: a page translation takes ${median} ms at the median, over the 0.8 ms bound"
    exit 1
fi

worst=$(sed -n 's/^worst sleep \([0-9.]*\) ms$/\1/p' "$work/out")
if [ -z "$worst" ]; then
    echo "FAIL pages: the guest printed no sleep"
    exit 1
fi
if ! awk -v w="$worst" 'BEGIN { exit !(w <= 150) }'; then
    echo "FAIL pages: a 60 ms sleep took ${worst} ms, over the 150 ms bound"
    exit 1
fi
echo "ok   pages"
