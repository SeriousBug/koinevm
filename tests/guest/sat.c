/* Saturating vector arithmetic: sqadd/uqadd and sqsub/uqsub, run against a native oracle.
 *
 * Both saturation directions of every width are here, because the signed form saturates at the two
 * ends of the signed range and the unsigned form clamps at zero or at the top of the unsigned one,
 * and a lane that is one off looks like a correct answer to everything but a byte comparison. The
 * 64-bit vector forms are here too: writing them zeroes the upper half of the register, which the
 * print of the whole destination checks. */

#ifdef __APPLE__
extern long write(int, const void *, unsigned long);
extern void exit(int);
#define GUEST_WRITE(fd, buf, n) write((fd), (buf), (unsigned long)(n))
#define GUEST_EXIT(code) exit((int)(code))
#define GUEST_ENTRY sat_main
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
#define GUEST_WRITE(fd, buf, n) guest_syscall3(64, (fd), (long)(buf), (long)(n))
#define GUEST_EXIT(code) guest_exit(code)
#define GUEST_ENTRY _start
#endif

/* ---- output: hex words, one per line, no stdio ---- */

#define OUT_CHUNK 4096
static char out[OUT_CHUNK];
static unsigned long out_n;

static void flush(void) {
    if (out_n) {
        GUEST_WRITE(1, out, out_n);
        out_n = 0;
    }
}

static void put(char c) {
    if (out_n == OUT_CHUNK) flush();
    out[out_n++] = c;
}

static void put_str(const char *s) {
    while (*s) put(*s++);
}

static void put_dec(unsigned long v) {
    char b[8];
    int n = 0;
    if (v == 0) {
        put('0');
        return;
    }
    while (v) {
        b[n++] = (char)('0' + v % 10);
        v /= 10;
    }
    while (n) put(b[--n]);
}

static void put_hex(unsigned long v) {
    static const char digits[] = "0123456789abcdef";
    put('0');
    put('x');
    for (int i = 0; i < 16; i++) put(digits[(v >> (60 - 4 * i)) & 0xf]);
    put('\n');
}

/* ---- inputs ---- */

/* Patterns whose lanes sit at the ends of both signed and unsigned ranges, so an add and a subtract
 * saturate in both directions. Each pattern is 32 bytes: the 16-byte forms read all of it. */
#define NPAT 8
#define PAT_BYTES (NPAT * 32)

static const unsigned long pat[NPAT][4] = {
    {0x0000000000000000ul, 0x0000000000000000ul, 0x0000000000000000ul, 0x0000000000000000ul},
    {0x7f7f7f7f7f7f7f7ful, 0x7f7f7f7f7f7f7f7ful, 0x7fff7fff7fff7ffful, 0x7fff7fff7fff7ffful},
    {0x8080808080808080ul, 0x8080808080808080ul, 0x8000800080008000ul, 0x8000800080008000ul},
    {0xfffffffffffffffful, 0xfffffffffffffffful, 0xfffffffffffffffful, 0xfffffffffffffffful},
    {0x008002fe7e017f80ul, 0x0101ff7fff80fe7ful, 0x7fff800000010001ul, 0x80007ffffffe0001ul},
    {0x0001000100010001ul, 0x0001000100010001ul, 0x0001000100010001ul, 0x0001000100010001ul},
    {0xfefefefefefefefeul, 0xfefefefefefefefeul, 0xfffefffefffefffeul, 0xfffefffefffefffeul},
    {0x0f0f0f0f0f0f0f0ful, 0xf0f0f0f0f0f0f0f0ul, 0x0f0ff0f00f0ff0f0ul, 0xf0f00f0ff0f00f0ful},
};

#define ARENA 4096
static unsigned char arena[ARENA] __attribute__((aligned(16)));
static unsigned char *patr;
static unsigned char *pbuf;
static unsigned char *pa, *pb;

static void put_tag(const char *name, int i, int j) {
    put_str(name);
    put(' ');
    put_dec((unsigned long)i);
    put(',');
    put_dec((unsigned long)j);
    put('\n');
}

static void put_results(void) {
    const volatile unsigned long *w = (const volatile unsigned long *)pbuf;
    put_hex(w[0]);
    put_hex(w[1]);
}

static void setup(void) {
    patr = (unsigned char *)(((unsigned long)arena + 15ul) & ~15ul);
    pbuf = patr + PAT_BYTES;
    for (int i = 0; i < NPAT; i++) {
        volatile unsigned long *w = (volatile unsigned long *)(patr + 32 * i);
        for (int k = 0; k < 4; k++) w[k] = pat[i][k];
    }
}

/* ---- cases ---- */

/* q0 and q1 are the two inputs, q2 the destination: every case is one instruction on 16-byte
 * inputs, and the whole destination is stored so the zeroed upper half of an 8-byte form shows. */
#define CASE(fn, insn)                                                          \
    __attribute__((noinline)) static void fn(void) {                            \
        __asm__ volatile("ldr q0, [%0]\n ldr q1, [%1]\n" insn "\n str q2, [%2]" \
                         :                                                      \
                         : "r"(pa), "r"(pb), "r"(pbuf)                          \
                         : "v0", "v1", "v2", "memory");                         \
    }

#define CASES(X)                                              \
    X(sqadd_16b, "sqadd v2.16b, v0.16b, v1.16b")              \
    X(uqadd_16b, "uqadd v2.16b, v0.16b, v1.16b")              \
    X(sqadd_8b, "sqadd v2.8b, v0.8b, v1.8b")                  \
    X(uqadd_8b, "uqadd v2.8b, v0.8b, v1.8b")                  \
    X(sqadd_8h, "sqadd v2.8h, v0.8h, v1.8h")                  \
    X(uqadd_8h, "uqadd v2.8h, v0.8h, v1.8h")                  \
    X(sqadd_4h, "sqadd v2.4h, v0.4h, v1.4h")                  \
    X(uqadd_4h, "uqadd v2.4h, v0.4h, v1.4h")                  \
    X(sqsub_16b, "sqsub v2.16b, v0.16b, v1.16b")              \
    X(uqsub_16b, "uqsub v2.16b, v0.16b, v1.16b")              \
    X(sqsub_8b, "sqsub v2.8b, v0.8b, v1.8b")                  \
    X(uqsub_8b, "uqsub v2.8b, v0.8b, v1.8b")                  \
    X(sqsub_8h, "sqsub v2.8h, v0.8h, v1.8h")                  \
    X(uqsub_8h, "uqsub v2.8h, v0.8h, v1.8h")                  \
    X(sqsub_4h, "sqsub v2.4h, v0.4h, v1.4h")                  \
    X(uqsub_4h, "uqsub v2.4h, v0.4h, v1.4h")

CASES(CASE)

struct case_entry {
    const char *name;
    void (*fn)(void);
};

#define NAME(fn, insn) {#fn, fn},
static const struct case_entry cases[] = {CASES(NAME)};

/* The pairs: same pattern twice, the ends of the range against each other, and the mixed ones. */
static const int pairs[][2] = {
    {0, 1}, {1, 2}, {2, 3}, {3, 3}, {1, 1}, {2, 2}, {4, 5}, {5, 6}, {7, 7}, {4, 1},
};

void GUEST_ENTRY(void) {
    setup();
    for (unsigned long n = 0; n < sizeof cases / sizeof cases[0]; n++) {
        for (unsigned long p = 0; p < sizeof pairs / sizeof pairs[0]; p++) {
            pa = patr + 32 * pairs[p][0];
            pb = patr + 32 * pairs[p][1];
            volatile unsigned long *w = (volatile unsigned long *)pbuf;
            w[0] = 0;
            w[1] = 0;
            cases[n].fn();
            put_tag(cases[n].name, pairs[p][0], pairs[p][1]);
            put_results();
        }
    }
    flush();
    GUEST_EXIT(0);
}
