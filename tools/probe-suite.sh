#!/bin/bash
# Every tool in `tests/tools.txt`, each one probed against the container oracle.
#
#   tools/probe-suite.sh              # all of them
#   tools/probe-suite.sh git nginx    # only the lines whose text names one of the arguments
#
# A line is `exact <program> <arguments>` for one whose output has to match the oracle, `loose
# <program> <arguments>` for one whose output is its own (a free-memory figure, a timing, a pid) and
# is only there to be looked at, or `shell <shell command>` for a pipeline, which both halves run
# through `/bin/sh -c` so that its quotes and pipes survive. A `setup <shell command>` line runs on
# the host before the next probe, for a tool that needs a directory, a config or a key to exist.
set -uo pipefail
cd "$(dirname "$0")/.."

list=${KOINEVM_TOOL_LIST:-tests/tools.txt}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

now() { perl -MTime::HiRes=time -e 'printf "%.0f", time * 1000'; }
began=$(now)
pass=0
fail=0
skip=0
passes=()
failures=()
teardowns=()

total=$(grep -cve '^#' -e '^$' -e '^setup ' "$list")
count=0

want=("$@")
matches() {
    [[ ${#want[@]} -eq 0 ]] && return 0
    for w in ${want[@]+"${want[@]}"}; do [[ $1 == *"$w"* ]] && return 0; done
    return 1
}

while IFS= read -r line; do
    case $line in
        "" | "#"*) continue ;;
        setup\ *) eval "${line#setup }"; continue ;;
        teardown\ *) teardowns+=("${line#teardown }"); continue ;;
    esac
    mode=${line%% *}
    read -r -a words <<< "${line#* }"
    prog=${words[0]}
    args=("${words[@]:1}")
    if [[ $mode == shell ]]; then
        matches "${line#* }" || continue
        prog=/bin/sh
        args=(-c "${line#shell }")
    else
        matches "${line#* }" || continue
    fi
    case $mode in
        exact | shell) flag="" ;;
        loose) flag="--loose" ;;
        *) echo "tools.txt: bad mode in: $line" >&2; exit 2 ;;
    esac
    if [[ ! -e rootfs/debian$prog ]]; then
        skip=$((skip + 1))
        printf '%3s/%-3s %-58s skip\n' "$count" "$total" "$prog"
        continue
    fi
    # The progress line is printed before the next probe starts, because a suite that says nothing
    # for fifteen minutes cannot be told from one that is stuck.
    count=$((count + 1))
    started=$(now)
    out=$(tools/probe.sh $flag "$prog" ${args[@]+"${args[@]}"} 2>&1)
    summary=$(grep -h "^guest" <<< "$out" | sed 's/^guest  //')
    text=$(printf '%s' "${line#* }" | cut -c1-58)
    if grep -q "^PASS" <<< "$out"; then
        pass=$((pass + 1))
        passes+=("$(printf '%-56s %s' "${line#* }" "$summary")")
        printf '%3s/%-3s %-58s pass %5sms\n' "$count" "$total" "$text" "$(( $(now) - started ))"
    else
        fail=$((fail + 1))
        failures+=("$line")
        printf '%s\n' "$out" > "$work/fail.$fail"
        printf '%3s/%-3s %-58s FAIL %5sms\n' "$count" "$total" "$text" "$(( $(now) - started ))"
    fi
done < "$list"

for line in ${teardowns[@]+"${teardowns[@]}"}; do eval "$line"; done

echo
if [[ ${#passes[@]} -gt 0 ]]; then
    echo "== pass"
    printf '%s\n' ${passes[@]+"${passes[@]}"}
fi

if [[ $fail -gt 0 ]]; then
    echo
    echo "== fail"
    for line in ${failures[@]+"${failures[@]}"}; do echo "  $line"; done
    echo
    for f in "$work"/fail.*; do cat "$f"; echo; done
fi

echo "pass $pass  fail $fail  skip $skip"
[[ $fail == 0 ]]
