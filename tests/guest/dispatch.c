/* A dispatch loop that has to hand the machine back: the next step of an interpreter is an address
 * taken from a table, which a region answers from its own map instead of the dispatcher, and the
 * poll inside that loop is the one place it stops. What it resumes at is the instruction it stopped
 * at, so a park that left the key of the pc behind would send the guest to an address that is the
 * pc divided by four.
 *
 * Nothing but a second runnable process, a due deadline or a pending signal makes a thread park, so
 * the three cases here are the bytecode against its own `switch`, a signal that arrives mid-loop,
 * and a child that spins while its parent dispatches. It checks itself, so there is no oracle. */

static inline long sc6(long nr, long a, long b, long c, long d, long e, long f) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    register long x3 __asm__("x3") = d;
    register long x4 __asm__("x4") = e;
    register long x5 __asm__("x5") = f;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}

#define SIGUSR1 10
#define SIGKILL 9

struct sigaction {
    unsigned long handler;
    unsigned long flags;
    unsigned long restorer;
    unsigned long mask;
};

static long getpid_(void) { return sc6(172, 0, 0, 0, 0, 0, 0); }
static long getppid_(void) { return sc6(173, 0, 0, 0, 0, 0, 0); }
static long kill_(long pid, long sig) { return sc6(129, pid, sig, 0, 0, 0, 0); }
static long fork_(void) { return sc6(220, 17, 0, 0, 0, 0, 0); }
static long wait4_(long pid, int *status) { return sc6(260, pid, (long)status, 0, 0, 0, 0); }
static long sigaction_(long sig, const struct sigaction *act) {
    return sc6(134, sig, (long)act, 0, 8, 0, 0);
}
static long nanosleep_(const long *req, long *rem) { return sc6(101, (long)req, (long)rem, 0, 0, 0, 0); }
static long write_(long fd, const void *buf, unsigned long n) { return sc6(64, fd, (long)buf, n, 0, 0, 0); }

static void guest_exit(long code) {
    register long x8 __asm__("x8") = 93;
    register long x0 __asm__("x0") = code;
    __asm__ volatile("svc #0" : : "r"(x8), "r"(x0) : "memory");
    __builtin_unreachable();
}

static unsigned long str_len(const char *s) {
    unsigned long n = 0;
    while (s[n]) n++;
    return n;
}

static void put(const char *s) { write_(1, s, str_len(s)); }

static int failures;

static void check(int ok, const char *what) {
    put(ok ? "ok   " : "FAIL ");
    put(what);
    put("\n");
    if (!ok) failures++;
}

static void restore(void) {
    register long x8 __asm__("x8") = 139;
    __asm__ volatile("svc #0" : : "r"(x8) : "memory");
    __builtin_unreachable();
}

static volatile int interrupted;

static void handler(int sig) {
    (void)sig;
    interrupted = 1;
}

/// A bytecode of eight steps per round, laid out so that the next step is an address this function
/// keeps in a table: every step ends in a `br` whose value is one of the blocks of the same region.
static const unsigned char prog[16] = {0, 1, 2, 3, 4, 5, 6, 7, 7, 6, 5, 4, 3, 2, 1, 0};

static void *ops[8];

#define NEXT_STEP                                                                                  \
    if (++n >= steps) { *ran = n; return a; }                                                      \
    if ((n & 4095) == 0 && *stop) { *ran = n; return a; }                                          \
    if (pc == prog + 16) pc = prog;                                                                \
    goto *ops[*pc++];

static __attribute__((noinline, used)) unsigned long interp(unsigned long steps,
                                                            volatile int *stop,
                                                            unsigned long *ran) {
    unsigned long a = 0x1234, n = 0;
    const unsigned char *pc = prog;
    ops[0] = &&op0;
    ops[1] = &&op1;
    ops[2] = &&op2;
    ops[3] = &&op3;
    ops[4] = &&op4;
    ops[5] = &&op5;
    ops[6] = &&op6;
    ops[7] = &&op7;
    goto *ops[*pc++];
op0:
    a = a * 3 + 1;
    NEXT_STEP
op1:
    a ^= 0x5a5a;
    NEXT_STEP
op2:
    a += a >> 3;
    NEXT_STEP
op3:
    a = a * 5 - 7;
    NEXT_STEP
op4:
    a -= 0x111;
    NEXT_STEP
op5:
    a |= 0x8000;
    NEXT_STEP
op6:
    a = (a << 7) | (a >> 57);
    NEXT_STEP
op7:
    a &= 0xffffffffffffff;
    NEXT_STEP
}

/// The same bytecode stepped by a `switch`, which the dispatcher answers and no map does: the two
/// have to agree, and they are the check that a map's slot holds the block its key names.
static __attribute__((noinline, used)) unsigned long interp_switch(unsigned long steps,
                                                                   volatile int *stop,
                                                                   unsigned long *ran) {
    unsigned long a = 0x1234, n = 0;
    const unsigned char *pc = prog;
    for (;;) {
        switch (*pc++) {
            case 0: a = a * 3 + 1; break;
            case 1: a ^= 0x5a5a; break;
            case 2: a += a >> 3; break;
            case 3: a = a * 5 - 7; break;
            case 4: a -= 0x111; break;
            case 5: a |= 0x8000; break;
            case 6: a = (a << 7) | (a >> 57); break;
            case 7: a &= 0xffffffffffffff; break;
        }
        if (pc == prog + 16) pc = prog;
        if (++n >= steps) {
            *ran = n;
            return a;
        }
        if ((n & 4095) == 0 && *stop) {
            *ran = n;
            return a;
        }
    }
}

void run(unsigned long *sp) {
    (void)sp;
    static volatile int never = 0;
    unsigned long steps;
    int status;

    // A fixed number of steps, both ways: the map decides where each of them goes, and the switch
    // is where the dispatcher would have sent it.
    unsigned long got_a = 0, got_b = 0;
    unsigned long walked = 0;
    got_a = interp(64 * 1024, &never, &walked);
    check(walked == 64 * 1024, "a dispatch loop walks the steps it is given");
    got_b = interp_switch(64 * 1024, &never, &walked);
    check(got_a == got_b, "and lands on the value the same bytecode stepped by a switch lands on");

    struct sigaction act;
    act.handler = (unsigned long)handler;
    act.flags = 0;
    act.restorer = (unsigned long)restore;
    act.mask = 0;
    check(sigaction_(SIGUSR1, &act) == 0, "a handler for a signal that has to arrive mid-loop");

    // The child waits a moment and then sends the signal, which the next poll inside the dispatch
    // loop takes: the loop stops and the host resumes it at the step it stopped at.
    long pid = fork_();
    check(pid >= 0, "fork");
    if (pid == 0) {
        long pause[2] = {0, 10000000}; // 10 ms
        nanosleep_(pause, 0);
        kill_(getppid_(), SIGUSR1);
        guest_exit(0);
    }
    unsigned long ran = 0;
    got_a = interp(1UL << 34, &interrupted, &ran);
    check(interrupted == 1, "the signal was taken inside the dispatch loop");
    check(ran > 0 && ran < (1UL << 34), "and the loop went on for the steps it had left");
    got_b = interp_switch(ran, &never, &walked);
    check(got_a == got_b, "at the step the bytecode says");

    status = -1;
    check(wait4_(pid, &status) == pid, "the child is reaped");
    check((status & 0x7f) == 0 && ((status >> 8) & 0xff) == 0, "and exited with zero");

    // A child that spins makes every poll point of the parent's loop a park, so the loop is stopped
    // and resumed over and over: what it resumes at has to be the same step every time.
    pid = fork_();
    check(pid >= 0, "fork");
    if (pid == 0) {
        for (;;) {
            for (volatile int i = 0; i < 1000; i++) {
            }
        }
    }
    long pause[2] = {0, 20000000}; // 20 ms, so the child holds the CPU when this returns
    nanosleep_(pause, 0);
    ran = 0;
    steps = 1UL << 21;
    got_a = interp(steps, &never, &ran);
    check(ran == steps, "a loop of two million steps finishes while a child spins");
    got_b = interp_switch(steps, &never, &walked);
    check(got_a == got_b, "and lands where the switch does, however often it was parked");
    check(kill_(pid, SIGKILL) == 0, "the parent runs, so it can kill the spinner");
    status = -1;
    check(wait4_(pid, &status) == pid, "the spinner is reaped");
    check((status & 0x7f) == SIGKILL, "by the signal that ended it");

    put(failures ? "dispatch: FAILURES\n" : "dispatch: all checks passed\n");
    guest_exit(failures ? 1 : 0);
}

/// The stack the kernel handed over, taken before any frame is pushed onto it.
__attribute__((naked)) void _start(void) {
    __asm__ volatile("mov x0, sp\n\tb run");
}
