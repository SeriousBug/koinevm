#!/bin/bash
# The kernel ladder, measured the same way twice: each kernel runs three times and the fastest run
# is what counts, because this machine moves every number by 10% between runs on its own.
#
#   tools/kernels.sh [N]
#
# The wasm module is rebuilt from this tree's translator first, so the numbers are of this build.
# The native column is wall time, process start included, so it is a floor rather than a measure:
# the ratio is only worth reading for the kernels that run longer than the start-up.
set -uo pipefail
cd "$(dirname "$0")/.."

N=${1:-25000000}
printf '%-8s %10s %10s %8s\n' kernel wasm_ms native_ms ratio
for k in loop mem call blr dsp dsp2; do
    bash build/perf/run.sh "$k" "$N" > /dev/null 2>&1 || { echo "FAIL $k"; continue; }
    best=""
    for _ in 1 2 3; do
        ms=$(KOINEVM_TIME=1 node run.mjs "build/perf/$k.wasm" 2>&1 | tail -1 | sed 's/guest run //; s/ ms//')
        if [ -z "$best" ] || python3 -c "import sys; sys.exit(0 if $ms < $best else 1)"; then best=$ms; fi
    done
    native=$(python3 - "build/perf/$k.native" <<'EOF'
import subprocess, sys, time
best = None
for _ in range(5):
    t0 = time.monotonic()
    subprocess.run([sys.argv[1]], check=True, stdout=subprocess.DEVNULL)
    d = (time.monotonic() - t0) * 1000
    best = d if best is None or d < best else best
print(f"{best:.2f}")
EOF
)
    ratio=$(python3 -c "print(f'{$best/$native:.2f}x')")
    printf '%-8s %10s %10s %8s\n' "$k" "$best" "$native" "$ratio"
done
