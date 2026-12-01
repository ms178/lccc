/* `-mindirect-branch=` and `-mfunction-return=`: every indirect call, every
 * indirect jump and every return of the compiler's own code goes through a
 * thunk -- on IA-32 as on x86-64 -- and the program computes what it
 * computes without the options.
 *
 * IA-32 accepted `-mindirect-branch=thunk-extern` and wrote `call *%eax`:
 * a hardening option that changed nothing, in silence.
 *
 * Compiled with -DEXTERN_THUNKS the file supplies the thunks a kernel would
 * (`thunk-extern`), one for each register and none for a target in memory,
 * and each counts its uses: the counts say that the branches went through
 * them.  Without it the compiler's own thunks are used (`thunk`,
 * `thunk-inline`).  The sidecars choose; the same text is the oracle's.
 */
#ifdef __i386__
#define RP(n) __attribute__((regparm(n)))
/* The C library's functions take their arguments on the stack, whatever
 * -mregparm= says of the unit's own. */
#define LIBC RP(0)
#else
#define LIBC
#endif
extern int printf(const char *, ...);
extern LIBC int puts(const char *);
extern LIBC int abs(int);
extern LIBC __SIZE_TYPE__ strlen(const char *);
extern LIBC void *mmap(void *, __SIZE_TYPE__, int, int, int, long);

#define NI __attribute__((noinline))

#ifdef EXTERN_THUNKS
volatile unsigned branch_hits, return_hits;
#ifdef __i386__
#define COUNT(counter) "\tpushfl\n\tlock incl " #counter "\n\tpopfl\n"
#define BRANCH_THUNK(reg) \
    ".globl __x86_indirect_thunk_" #reg "\n__x86_indirect_thunk_" #reg ":\n" COUNT(branch_hits) "\tjmp *%" #reg "\n"
__asm__(".pushsection .text\n"
        BRANCH_THUNK(eax) BRANCH_THUNK(ebx) BRANCH_THUNK(ecx) BRANCH_THUNK(edx)
        BRANCH_THUNK(esi) BRANCH_THUNK(edi) BRANCH_THUNK(ebp)
        ".globl __x86_return_thunk\n__x86_return_thunk:\n" COUNT(return_hits) "\tret\n"
        ".globl __x86_return_thunk_ecx\n__x86_return_thunk_ecx:\n" COUNT(return_hits) "\tjmp *%ecx\n"
        ".popsection");
#else
#define COUNT(counter) "\tpushfq\n\tlock incl " #counter "(%rip)\n\tpopfq\n"
#define BRANCH_THUNK(reg) \
    ".globl __x86_indirect_thunk_" #reg "\n__x86_indirect_thunk_" #reg ":\n" COUNT(branch_hits) "\tjmp *%" #reg "\n"
__asm__(".pushsection .text\n"
        BRANCH_THUNK(rax) BRANCH_THUNK(rbx) BRANCH_THUNK(rcx) BRANCH_THUNK(rdx)
        BRANCH_THUNK(rsi) BRANCH_THUNK(rdi) BRANCH_THUNK(rbp)
        BRANCH_THUNK(r8) BRANCH_THUNK(r9) BRANCH_THUNK(r10) BRANCH_THUNK(r11)
        BRANCH_THUNK(r12) BRANCH_THUNK(r13) BRANCH_THUNK(r14) BRANCH_THUNK(r15)
        ".globl __x86_return_thunk\n__x86_return_thunk:\n" COUNT(return_hits) "\tret\n"
        ".popsection");
#endif
#endif

/* What the program counts itself: the indirect calls it makes, those of
 * them whose pointer is read from a volatile object (which no compiler
 * turns into a direct call; GCC 16 does that to some of the others, behind
 * a comparison with the function it guesses), and the returns of `leaf`. */
static unsigned calls_made, opaque_made, leaves_returned;
#define VIA(pointer) (calls_made++, (pointer))
#define OPAQUE(pointer) (opaque_made++, VIA(pointer))
/* Both halves of a 64-bit result in the checksum.  (No 64-bit division in
 * this file: under -mregparm=3 GCC calls the library's with its arguments
 * in registers, which the system's library does not take.) */
static inline unsigned fold(long long v) { return (unsigned)v ^ (unsigned)((unsigned long long)v >> 32); }

static NI int leaf(int a) { leaves_returned++; return a * 7 + 3; }
static NI int add0(void) { return 11; }
static NI int add1(int a) { return a + 1; }
static NI int add2(int a, int b) { return a + 2 * b; }
static NI int add3(int a, int b, int c) { return a + 2 * b + 4 * c; }
static NI int add4(int a, int b, int c, int d) { return a + 2 * b + 4 * c + 8 * d; }
static NI long long wide(long long a, int b) { return a * 3 + b; }
static NI int many(int n, ...)
{
    __builtin_va_list ap;
    int sum = 0;
    __builtin_va_start(ap, n);
    while (n-- > 0)
        sum = sum * 3 + __builtin_va_arg(ap, int);
    __builtin_va_end(ap);
    return sum;
}
struct pair { int a, b, c; };
static NI struct pair make(int a, int b) { struct pair p = { a + b, a - b, a * b }; return p; }

struct ops {
    int (*zero)(void);
    int (*one)(int);
    int (*two)(int, int);
    int (*three)(int, int, int);
    int (*four)(int, int, int, int);
    long long (*wide)(long long, int);
    int (*many)(int, ...);
    struct pair (*make)(int, int);
};
static struct ops table = { add0, add1, add2, add3, add4, wide, many, make };
static struct ops *volatile ops = &table;
static int (*volatile global_one)(int) = add1;
static int (*volatile global_three)(int, int, int) = add3;
static int (*volatile row[4])(int) = { add1, leaf, add1, leaf };

static NI int by_parameter(int (*f)(int, int, int), int k)
{
    return OPAQUE(f)(k, k + 1, k + 2) + OPAQUE(f)(k + 2, k + 1, k);
}
static NI int tail(int (*f)(int), int k) { return OPAQUE(f)(k); }
static NI int (*pick(int k))(int) { return k & 1 ? add1 : leaf; }
static NI int nested(struct ops *o, int k) { return VIA(o->two)(VIA(o->one)(k), VIA(o->three)(k, 2, 3)); }

#ifdef __i386__
static NI RP(1) int r1(int a, int b, int c, int d) { return a + 2 * b + 4 * c + 8 * d; }
static NI RP(2) int r2(int a, int b, int c, int d) { return a + 2 * b + 4 * c + 8 * d; }
static NI RP(3) int r3(int a, int b, int c, int d) { return a + 2 * b + 4 * c + 8 * d; }
static NI RP(3) long long r3w(long long a, int b) { return a * 5 + b; }
static NI RP(3) long long r3x(int a, long long b) { return b * 5 + a; }
static NI RP(3) struct pair r3s(int a, int b) { struct pair p = { a + b, a - b, a * b }; return p; }
static NI __attribute__((fastcall)) int fc(int a, int b, int c, int d) { return a + 2 * b + 4 * c + 8 * d; }
struct conventions {
    RP(1) int (*r1)(int, int, int, int);
    RP(2) int (*r2)(int, int, int, int);
    RP(3) int (*r3)(int, int, int, int);
    RP(3) long long (*r3w)(long long, int);
    RP(3) long long (*r3x)(int, long long);
    RP(3) struct pair (*r3s)(int, int);
    __attribute__((fastcall)) int (*fc)(int, int, int, int);
};
static struct conventions conv_table = { r1, r2, r3, r3w, r3x, r3s, fc };
static struct conventions *volatile conv = &conv_table;
/* The target is the function's own argument: every argument register is
 * taken when it is called. */
static NI RP(3) int by_register(RP(3) int (*f)(int, int, int, int), int a, int b)
{
    return VIA(f)(a, b, a + b, a - b) + VIA(f)(b, a, a - b, a + b);
}
static NI unsigned conventions(int k)
{
    struct conventions *c = conv;
    unsigned sum = 0;
    struct pair p;
    sum += VIA(c->r1)(k, k + 1, k + 2, k + 3);
    sum += VIA(c->r2)(k, k + 1, k + 2, k + 3);
    sum += VIA(c->r3)(k, k + 1, k + 2, k + 3);
    sum += fold(VIA(c->r3w)(0x100000000LL * k + 7, k));
    sum += fold(VIA(c->r3x)(k, 0x100000000LL * k + 9));
    p = VIA(c->r3s)(k, 3);
    sum += p.a + 3 * p.b + 5 * p.c;
    sum += VIA(c->fc)(k, k + 1, k + 2, k + 3);
    sum += by_register(c->r3, k, k + 5);
    return sum;
}
#else
static NI unsigned conventions(int k) { return k; }
#endif

/* A call of a constant address.  Under `regparm` the three arguments take
 * every call-clobbered register, and the address has no home to be called
 * through: `call *$536870912` was written, which is no instruction. */
#define FIXED_PAGE 0x20000000
#ifdef __i386__
typedef RP(3) int (*fixed_fn)(int, int, int);
static const unsigned char fixed_code[] = { 0x8d, 0x04, 0x50, 0x8d, 0x04, 0x88, 0xc3 };
typedef RP(0) int (*fixed_cdecl_fn)(int, int, int);
static const unsigned char fixed_cdecl_code[] = { 0x8b, 0x44, 0x24, 0x04, 0x8b, 0x54, 0x24, 0x08, 0x8d, 0x04, 0x50,
                                                  0x8b, 0x54, 0x24, 0x0c, 0x8d, 0x04, 0x90, 0xc3 };
#else
typedef int (*fixed_fn)(int, int, int);
static const unsigned char fixed_code[] = { 0x8d, 0x04, 0x77, 0x8d, 0x04, 0x90, 0xc3 };
typedef int (*fixed_cdecl_fn)(int, int, int);
static const unsigned char fixed_cdecl_code[] = { 0x8d, 0x04, 0x77, 0x8d, 0x04, 0x90, 0xc3 };
#endif
static NI int at_fixed_address(int a, int b, int c)
{
    return VIA(((fixed_fn)FIXED_PAGE))(a, b, c) + VIA(((fixed_cdecl_fn)(FIXED_PAGE + 64)))(c, b, a);
}
static NI int map_fixed_page(void)
{
    /* PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS */
    unsigned char *page = mmap((void *)FIXED_PAGE, 4096, 7, 0x02 | 0x10 | 0x20, -1, 0);
    if (page != (unsigned char *)FIXED_PAGE)
        return 0;
    for (unsigned i = 0; i < sizeof fixed_code; i++)
        page[i] = fixed_code[i];
    for (unsigned i = 0; i < sizeof fixed_cdecl_code; i++)
        page[64 + i] = fixed_cdecl_code[i];
    return 1;
}

/* Indirect jumps: a computed goto, and a `switch` dense enough for a table
 * (which the thunk options turn off unless -fjump-tables asks for it). */
static NI int computed(int k)
{
    static const void *const labels[] = { &&l0, &&l1, &&l2, &&l3 };
    int sum = 0;
    goto *labels[k & 3];
l0: sum += 1;
l1: sum += 10;
l2: sum += 100;
l3: sum += 1000;
    return sum + k;
}
static NI int dense(int k)
{
    switch (k) {
    case 0: return leaf(1);
    case 1: return leaf(22);
    case 2: return leaf(5);
    case 3: return leaf(99);
    case 4: return leaf(7);
    case 5: return leaf(13);
    case 6: return leaf(77);
    case 7: return leaf(41);
    case 8: return leaf(3);
    default: return k;
    }
}

/* Leaving a frame by an indirect jump of the compiler's own. */
static void *jump_buffer[5];
static NI void leave(int k)
{
    if (k & 1)
        __builtin_longjmp(jump_buffer, 1);
}
static NI int unwound(int k)
{
    volatile int seen = k * 2;
    if (__builtin_setjmp(jump_buffer))
        return seen + 1;
    leave(k);
    return seen;
}

int main(void)
{
    unsigned sum = 0;
    int mapped = map_fixed_page();
    for (int k = 1; k <= 40; k++) {
        struct ops *o = ops;
        struct pair p;
        sum += VIA(o->zero)();
        sum += VIA(o->one)(k);
        sum += VIA(o->two)(k, k + 1);
        sum += VIA(o->three)(k, k + 1, k + 2);
        sum += VIA(o->four)(k, k + 1, k + 2, k + 3);
        sum += fold(VIA(o->wide)(0x100000000LL * k + 5, k));
        sum += VIA(o->many)(4, k, k + 1, k + 2, k + 3);
        p = VIA(o->make)(k, 3);
        sum += p.a + 3 * p.b + 5 * p.c;
        sum += OPAQUE(global_one)(k);
        sum += OPAQUE(row[k & 3])(k);
        sum += by_parameter(global_three, k);
        sum += tail(row[1], k);
        sum += VIA(pick(k))(k);
        sum += nested(o, k);
        sum += conventions(k);
        sum += mapped ? at_fixed_address(k, k + 1, k + 2) : 5 * (2 * k + 2) + 2 * 2 * (k + 1);
        sum += computed(k);
        sum += dense(k % 11);
        sum += unwound(k);
        sum += (unsigned)strlen("thunks") + abs(-k);
        sum = sum * 31 + 17;
    }
    printf("sum %u\n", sum);
#ifdef EXTERN_THUNKS
    {
        /* Through a thunk went every indirect call that stayed one -- all
         * of them with -DEVERY_CALL, for a compiler that makes none direct
         * -- and every return of `leaf` (another function may leave by a
         * sibling call). */
        unsigned required = opaque_made;
#ifdef EVERY_CALL
        required = calls_made;
#endif
        if (branch_hits < required || return_hits < leaves_returned) {
            printf("thunks: %u branches for %u calls, %u returns for %u leaves\n", branch_hits, required,
                   return_hits, leaves_returned);
            return 1;
        }
    }
#endif
    puts("thunks: ok");
    return 0;
}
