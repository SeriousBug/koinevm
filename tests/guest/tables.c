/* Freestanding guest for the koinevm PoC: jumps whose target is a value, which is what a dispatch
 * table that only holds the pcs its code hands over has to fall back on.
 *
 * A dense `switch` becomes a table of offsets in read-only data and a `br`, so the targets are
 * places inside a function that no symbol names. A table of label addresses held in data goes
 * further: the addresses themselves are the values, and nothing in the instruction stream says
 * where they point.
 *
 * Built twice from the same source: as a static aarch64 Linux executable (translated to wasm) and
 * as a native macOS arm64 program (the oracle). Only the write/exit shim differs. */

#ifdef __APPLE__
extern long write(int, const void *, unsigned long);
extern void exit(int);
#define GUEST_WRITE(fd, buf, n) write((fd), (buf), (unsigned long)(n))
#define GUEST_EXIT(code) exit((int)(code))
#define GUEST_ENTRY tables_main
#else
static inline long guest_syscall3(long nr, long a, long b, long c) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
    return x0;
}
static void guest_exit(long code) {
    register long x8 __asm__("x8") = 93;
    register long x0 __asm__("x0") = code;
    __asm__ volatile("svc #0" : : "r"(x8), "r"(x0) : "memory");
    __builtin_unreachable();
}
#define GUEST_WRITE(fd, buf, n) guest_syscall3(64, (fd), (long)(buf), (unsigned long)(n))
#define GUEST_EXIT(code) guest_exit(code)
#define GUEST_ENTRY _start
#endif

static unsigned long slen(const char *s) {
    unsigned long n = 0;
    while (s[n]) n++;
    return n;
}

static char outbuf[256];
static unsigned long outn;

static void put(const char *s) {
    unsigned long n = slen(s);
    for (unsigned long i = 0; i < n; i++) outbuf[outn++] = s[i];
}

static void putnum(unsigned long v) {
    char tmp[24];
    int i = 0;
    if (v == 0) {
        outbuf[outn++] = '0';
        return;
    }
    while (v && i < 24) {
        tmp[i++] = (char)('0' + (v % 10));
        v /= 10;
    }
    while (i > 0) outbuf[outn++] = tmp[--i];
}

static void flush(void) {
    GUEST_WRITE(1, outbuf, outn);
    outn = 0;
}

/* Dense enough that clang lays the arms out as a table at -O2 and above, and the target of the
 * `br` is a block inside this function that no symbol and no branch names. */
static __attribute__((noinline, used)) unsigned long arm(unsigned long op, unsigned long a,
                                                         unsigned long b) {
    switch (op & 15) {
        case 0: return a + b;
        case 1: return a - b;
        case 2: return a * b;
        case 3: return a | b;
        case 4: return a & b;
        case 5: return a ^ b;
        case 6: return a << (b & 7);
        case 7: return a >> (b & 7);
        case 8: return a + (b << 1);
        case 9: return (a << 1) - b;
        case 10: return ~a;
        case 11: return -b;
        case 12: return a + 3;
        case 13: return b + 5;
        case 14: return a < b ? b - a : a - b;
        case 15: return 0;
    }
    return 0;
}

/* Computed goto over label addresses copied into data, which is the other half of the same problem:
 * the addresses are built by `adrp` + `add` and stored, so the image does name them, and a call or a
 * jump through one of them has a dispatch word before the guest ever runs. */
#define STEP(n) step_##n:
static void *jumps[4];

static __attribute__((noinline, used)) unsigned long walk(unsigned long seed) {
    unsigned long acc = 1;
    unsigned long i = 0;
    void *volatile *table = jumps;
    table[0] = &&step_0;
    table[1] = &&step_1;
    table[2] = &&step_2;
    table[3] = &&step_3;
    step_0:
    acc = acc * 3 + seed;
    if (++i >= 4) return acc;
    goto *table[(seed + i) & 3];
    STEP(1)
    acc = acc ^ 0x55;
    if (++i >= 4) return acc;
    goto *table[(seed + i) & 3];
    STEP(2)
    acc = acc * 5 + 1;
    if (++i >= 4) return acc;
    goto *table[(seed + i) & 3];
    STEP(3)
    acc = acc + 0x123;
    if (++i >= 4) return acc;
    goto *table[(seed + i) & 3];
}

__attribute__((used)) void GUEST_ENTRY(void) {
    unsigned long sum = 0;
    // Every arm, then the whole set again: the first pass is where a target with no dispatch word
    // is translated, and the second says the entry that translation left is the one that runs.
    for (unsigned long round = 0; round < 2; round++) {
        for (unsigned long op = 0; op < 16; op++) {
            volatile unsigned long a = 0x30 + op;
            volatile unsigned long b = 3;
            sum = sum * 31 + arm(op + round * 16, a, b);
        }
    }
    put("switch=");
    putnum(sum);
    put("\n");

    unsigned long w = 0;
    for (unsigned long seed = 0; seed < 6; seed++) {
        volatile unsigned long s = seed;
        w = walk(s);
        put("walk(");
        putnum(seed);
        put(")=");
        putnum(w);
        put("\n");
    }

    flush();
    GUEST_EXIT(0);
}
