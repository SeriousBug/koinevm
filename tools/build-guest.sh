#!/bin/bash
# Build the guest aarch64 Linux ELF and the native macOS oracle for it.
#
# The host's clang lays the mergeable string literals of a cross-compiled object out one byte short
# now and then: a literal can lose its last character and take the previous one's terminator with
# it. A fixture's expected output comes from the same source built for macOS, which does not have
# the bug, so a new heading string is worth checking in the object before the diff is blamed.
# OPT selects the optimisation level for both, so tests/run.sh can sweep them.
set -euo pipefail
cd "$(dirname "$0")/.."

OPT=${OPT:--O2}
GUESTS=${GUESTS:-"hello call flags simd sat adalp bits stack fp sha512 tables"}

# Scratch for the oracle build, kept inside the tree so nothing is written outside it.
tmp=build/guest
mkdir -p "$tmp"

CFLAGS_COMMON="$OPT -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables -fno-unwind-tables -mgeneral-regs-only"
# The property fixtures - the ones with no native oracle, whose expected output is a fixed file -
# are built at one level rather than swept. Their assertions do not depend on what the compiler
# does, and the host's clang is not reliable enough to sweep them: at -Os it lays a mergeable
# literal out one byte short, which is a toolchain bug that reads exactly like a JIT bug.
CFLAGS_STATIC="${CFLAGS_COMMON/#$OPT/-O2}"
# -mgeneral-regs-only also rejects the vector instructions in the asm of the fixture that is about
# the vector register file.
CFLAGS_FP="${CFLAGS_COMMON/-mgeneral-regs-only/}"

for g in $GUESTS; do
    cflags=$CFLAGS_COMMON
    case $g in
        hello) entry=_start; oracle_entry=guest_main ;;
        call)  entry=_start; oracle_entry=call_main ;;
        flags) entry=_start; oracle_entry=flags_main ;;
        bits)  entry=_start; oracle_entry=bits_main ;;
        stack) entry=_start; oracle_entry=stack_main ;;
        simd)  entry=_start; oracle_entry=simd_main; cflags=$CFLAGS_FP ;;
        sat)   entry=_start; oracle_entry=sat_main; cflags=$CFLAGS_FP ;;
        adalp) entry=_start; oracle_entry=adalp_main; cflags=$CFLAGS_FP ;;
        fp)    entry=_start; oracle_entry=fp_main; cflags=$CFLAGS_FP ;;
        sha512) entry=_start; oracle_entry=sha512_main ;;
        tables) entry=_start; oracle_entry=tables_main ;;
    esac

    echo "== guest: $g $OPT, static aarch64 linux ELF =="
    clang --target=aarch64-unknown-linux-gnu $cflags -fno-pic -nostdlib \
        -c tests/guest/$g.c -o tests/guest/$g.o
    python3 tools/minilink.py tests/guest/$g.o tests/guest/$g.elf $entry

    echo "== oracle: native macos arm64, same source =="
    clang $cflags -c tests/guest/$g.c -o $tmp/${g}_macos.o
    cat > $tmp/oracle_main_$g.c <<EOF
void $oracle_entry(void);
int main(void) { $oracle_entry(); return 0; }
EOF
    clang $cflags -o $tmp/${g}_native $tmp/${g}_macos.o $tmp/oracle_main_$g.c

    set +e
    $tmp/${g}_native > tests/guest/$g.expected
    code=$?
    set -e
    echo "oracle exit=$code stdout:"; cat tests/guest/$g.expected
    echo "$code" > tests/guest/$g.expected_exit
done

# The memory syscalls have no oracle: tests/mem.sh requires the guest's own checks to pass.
echo "== guest: mem (mmap/munmap/mprotect/brk/madvise/sysinfo) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/mem.c -o tests/guest/mem.o
python3 tools/minilink.py tests/guest/mem.o tests/guest/mem.elf _start

echo "== guest: net (socket/bind/getsockname/sendto/recvfrom/ppoll/socketpair) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/net.c -o tests/guest/net.o
python3 tools/minilink.py tests/guest/net.o tests/guest/net.elf _start

echo "== guest: epoll (pipes, a datagram and a watch that goes away) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/epoll.c -o tests/guest/epoll.o
python3 tools/minilink.py tests/guest/epoll.o tests/guest/epoll.elf _start

echo "== guest: signals (kill, a disposition of its own, and the wait status it leaves) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/signals.c -o tests/guest/signals.o
python3 tools/minilink.py tests/guest/signals.o tests/guest/signals.elf _start

echo "== guest: faults (a store to a read-only page, a load from an unmapped one, a call into data) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/faults.c -o tests/guest/faults.o
python3 tools/minilink.py tests/guest/faults.o tests/guest/faults.elf _start

echo "== guest: sighandler (a handler of the guest's own, a block, and the restorer) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/sighandler.c -o tests/guest/sighandler.o
python3 tools/minilink.py tests/guest/sighandler.o tests/guest/sighandler.elf _start

echo "== guest: poll (a signal that arrives mid-loop, and a spinner that gives a turn) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/poll.c -o tests/guest/poll.o
python3 tools/minilink.py tests/guest/poll.o tests/guest/poll.elf _start

echo "== guest: dispatch (a computed-goto loop, parked and resumed in the middle of it) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/dispatch.c -o tests/guest/dispatch.o
python3 tools/minilink.py tests/guest/dispatch.o tests/guest/dispatch.elf _start

echo "== guest: rusage (getrusage for the process, a thread and the children, and times) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/rusage.c -o tests/guest/rusage.o
python3 tools/minilink.py tests/guest/rusage.o tests/guest/rusage.elf _start

echo "== guest: futex (a wait that times out, a wake, and the requeue that moves waiters) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/futex.c -o tests/guest/futex.o
python3 tools/minilink.py tests/guest/futex.o tests/guest/futex.elf _start

echo "== guest: big (an address space of more than 4 GiB, every access width past the boundary) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_FP -fno-pic -nostdlib \
    -c tests/guest/big.c -o tests/guest/big.o
python3 tools/minilink.py tests/guest/big.o tests/guest/big.elf _start

echo "== guest: smc (a guest that writes an instruction into its own text and runs it) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/smc.c -o tests/guest/smc.o
python3 tools/minilink.py tests/guest/smc.o tests/guest/smc.elf _start

echo "== guest: dev (the devices a kernel keeps) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/dev.c -o tests/guest/dev.o
python3 tools/minilink.py tests/guest/dev.o tests/guest/dev.elf _start

echo "== guest: proc (the machine's own files) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/proc.c -o tests/guest/proc.o
python3 tools/minilink.py tests/guest/proc.o tests/guest/proc.elf _start

echo "== guest: jit (a page the guest writes and runs, with no file behind it) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/jit.c -o tests/guest/jit.o
python3 tools/minilink.py tests/guest/jit.o tests/guest/jit.elf _start

echo "== guest: tcp (connect/accept/listen/shutdown, and a child that connects) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/tcp.c -o tests/guest/tcp.o
python3 tools/minilink.py tests/guest/tcp.o tests/guest/tcp.elf _start

echo "== guest: dns (a query over UDP, to the resolver the guest is given) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/dns.c -o tests/guest/dns.o
python3 tools/minilink.py tests/guest/dns.o tests/guest/dns.elf guest_main

echo "== guest: eventfd (a counted wakeup, and a read another process answers) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/eventfd.c -o tests/guest/eventfd.o
python3 tools/minilink.py tests/guest/eventfd.o tests/guest/eventfd.elf _start

echo "== guest: files (openat/read/pread/stat/readlinkat) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/files.c -o tests/guest/files.o
python3 tools/minilink.py tests/guest/files.o tests/guest/files.elf _start

echo "== guest: randomness (/dev/random, /dev/urandom, getrandom, AT_RANDOM) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fno-pic -nostdlib \
    -c tests/guest/randomness.c -o tests/guest/randomness.o
python3 tools/minilink.py tests/guest/randomness.o tests/guest/randomness.elf _start

# The dynamically linked path: a PIE program and a stand-in for ld.so. No native oracle can run
# these, so tests/dyn.sh asserts the loader's view of the initial stack instead.
echo "== guest: ld-fake interpreter (ET_DYN) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fpie -nostdlib \
    -c tests/guest/interp.c -o tests/guest/interp.o
python3 tools/minilink.py tests/guest/interp.o tests/guest/interp.elf _start --type=dyn --base=0

echo "== guest: hello_pie (ET_DYN, PT_INTERP=/lib/ld-fake.so) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_STATIC -fpie -nostdlib \
    -c tests/guest/hello.c -o tests/guest/hello_pie.o
python3 tools/minilink.py tests/guest/hello_pie.o tests/guest/hello_pie.elf _start \
    --type=dyn --base=0 --interp=/lib/ld-fake.so

# The SHA-3 group is an extension a Mac does not have, so there is no oracle: tests/sha3.sh
# requires the guest's own checks against the definitions to pass.
echo "== guest: sha3 (eor3, bcax, xar, rax1) =="
clang --target=aarch64-unknown-linux-gnu $CFLAGS_FP -march=armv8.2-a+sha3 -fno-pic -nostdlib \
    -c tests/guest/sha3.c -o tests/guest/sha3.o
python3 tools/minilink.py tests/guest/sha3.o tests/guest/sha3.elf _start
