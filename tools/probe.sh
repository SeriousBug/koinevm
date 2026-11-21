#!/bin/bash
# Run one program in the guest and in a Debian container that chroots the same rootfs, and say
# whether the two agree.
#
#   tools/probe.sh /usr/bin/df -h
#   tools/probe.sh --loose /usr/bin/free -m
#
# The container is the oracle: the same distribution, the same libc, the same data files, the same
# arguments, and the guest's own filesystem as that container's root. Both halves run against
# `rootfs/debian`, so a probe that writes leaves its output in this tree and the second half sees
# it: a writing probe names a scratch directory and cleans up after itself.
#
# `--loose` prints both answers and no verdict, for a command whose output is a number of its own
# (a free-memory figure, a timer, a pid). Everything else compares stdout and the exit status.
#
# What the guest did not do but was asked to is printed on every probe, pass or fail: an
# `unimplemented syscall` and an instruction the translator refused are the findings, and a program
# that works today by not reaching one is worth knowing about.
set -uo pipefail
cd "$(dirname "$0")/.."

loose=0
limit=300
while [[ ${1:-} == -* ]]; do
    case $1 in
        --loose) loose=1; shift ;;
        --timeout) limit=$2; shift 2 ;;
        --) shift; break ;;
        *) echo "probe.sh: unknown option $1" >&2; exit 2 ;;
    esac
done

prog=${1:?usage: tools/probe.sh [--loose] <prog> [args...]}
shift

rootfs=${KOINEVM_ROOTFS:-rootfs/debian}
image=${KOINEVM_PROBE_IMAGE:-debian:bookworm}
# The environment a Debian program expects, spelled once: both halves get exactly this.
probenv="PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin,HOME=/root"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

now() { perl -MTime::HiRes=time -e 'printf "%.0f", time * 1000'; }

# The guest half. `run-rootfs.sh` translates the binary, then node runs it.
start=$(now)
KOINEVM_SYSCALLS=1 KOINEVM_LOG_GAPS=1 timeout "$limit" \
    tools/run-rootfs.sh "$prog" "$@" > "$work/guest.out" 2> "$work/guest.err"
guest_status=$?
guest_ms=$(( $(now) - start ))

# The oracle half, in a container of the same distribution whose root is the guest's filesystem.
# `/proc` and `/dev` are mounted over the tree inside the container's own mount namespace, which the
# host does not see.
oracle_status=skipped
oracle_ms=0
if [[ ${KOINEVM_PROBE_ORACLE:-1} != 0 ]]; then
    start=$(now)
    KOINEVM_ROOTFS=$rootfs docker run --rm --privileged --platform linux/arm64 \
        --hostname koinevm -v "$PWD/$rootfs:/r" -w / "$image" sh -c '
            mount -t proc proc /r/proc 2> /dev/null || echo "probe: no /proc in the oracle" >&2
            mount --bind /dev /r/dev 2> /dev/null
            mount --bind /etc/resolv.conf /r/etc/resolv.conf 2> /dev/null
            exec chroot /r /usr/bin/env -i '"$probenv"' "$0" "$@"' "$prog" "$@" \
        > "$work/oracle.out" 2> "$work/oracle.err"
    oracle_status=$?
    oracle_ms=$(( $(now) - start ))
fi

# A program whose output does not end in a newline would otherwise run into the line the probe
# prints next, and the comparison would blame the ordering.
for f in "$work/guest.out" "$work/oracle.out"; do
    if [[ -s $f && -n $(tail -c1 "$f") ]]; then echo >> "$f"; fi
done

# A program that traps or a translation that fails leaves a message the comparison should not treat
# as the program's own stderr.
grep -E "^(unimplemented syscall|gap at |translate failed|koinevm: )" "$work/guest.err" \
    | sed -E 's/^gap at .*\(([0-9a-fx]+)\): (.*)$/gap (\1): \2/' > "$work/gaps"

missing=$(grep "^unimplemented syscall" "$work/gaps" | sed 's/unimplemented syscall //' | sort -u | paste -sd, -)
gaps=$(grep -c "^gap (" "$work/gaps")

printf '== %s %s\n' "$prog" "$*"
printf 'guest  exit %-4s %6sms  gaps %-4s missing %s\n' \
    "$guest_status" "$guest_ms" "$gaps" "${missing:--}"
printf 'oracle exit %-4s %6sms  (%s)\n' "$oracle_status" "$oracle_ms" "$image"

show_gaps() {
    if [[ $gaps -gt 0 ]]; then
        echo "  the words the translator refused, most seen first:"
        grep "^gap (" "$work/gaps" | sed -E 's/^gap \(([0-9a-fx]+)\).*/\1/' \
            | sort | uniq -c | sort -rn | head -8 | sed 's/^/    /'
    fi
}

if [[ $loose == 1 ]]; then
    show_gaps
    echo "--- guest"
    sed 's/^/  /' "$work/guest.out" | head -40
    echo "--- oracle"
    sed 's/^/  /' "$work/oracle.out" | head -40
    echo "PASS (loose: both answers above)"
    exit 0
fi

if grep -q "^translate failed\|^koinevm: " "$work/gaps"; then
    echo "FAIL translate"
    sed 's/^/  /' "$work/gaps"
    exit 1
fi

if [[ $oracle_status == skipped ]]; then
    echo "PASS (no oracle)"
    exit 0
fi

if cmp -s "$work/guest.out" "$work/oracle.out" && [[ $guest_status == "$oracle_status" ]]; then
    echo "PASS"
    exit 0
fi

echo "FAIL"
if [[ $guest_status != "$oracle_status" ]]; then
    echo "  exit: guest $guest_status, oracle $oracle_status"
fi
diff -u --label guest --label oracle "$work/guest.out" "$work/oracle.out" | head -40 | sed 's/^/  /'
show_gaps
exit 1
