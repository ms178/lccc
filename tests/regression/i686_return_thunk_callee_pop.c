/* `-m32 -mfunction-return=`: the return that pops its arguments.
 *
 * A `fastcall` function with arguments on the stack, and a function that
 * returns a structure through the caller's pointer, leave by `ret $N`.
 * Under a return thunk GCC writes
 *
 *     popl  %ecx
 *     leal  N(%esp), %esp
 *     jmp   __x86_return_thunk_ecx
 *
 * and so did lccc's code generator, itself -- which its peephole read as a
 * jump out of the function.  A function whose every exit was that jump had
 * no return left in it; nothing read `%eax` at its end, and the copy that
 * put the result there was deleted when no other line read `%eax`:
 *
 *     __attribute__((fastcall)) int first(int a, int b, int c) { return a; }
 *
 * returned whatever `%eax` held, and `make` below did not return the
 * address of the structure it filled.  The same exits were unknown to
 * `-fzero-call-used-regs` and to the placement of `vzeroupper`.
 *
 * Every function here is written so that `%eax` is read nowhere but by the
 * return, has external linkage, and is called with arguments no compiler
 * knows: its convention is the declared one, and it is the function that
 * is called.  With -DEXTERN_THUNKS the file supplies the two thunks a
 * program built with `thunk-extern` needs, and counts what goes through
 * them.
 */
extern int printf(const char *, ...);
extern int puts(const char *);

#define NI __attribute__((noinline))
#if defined(__i386__)
#define FC __attribute__((fastcall))
#else
#define FC
#endif

#ifdef EXTERN_THUNKS
volatile unsigned plain_hits, popping_hits;
#if defined(__i386__)
__asm__(".pushsection .text\n"
        ".globl __x86_return_thunk\n__x86_return_thunk:\n"
        "\tpushfl\n\tlock incl plain_hits\n\tpopfl\n\tret\n"
        ".globl __x86_return_thunk_ecx\n__x86_return_thunk_ecx:\n"
        "\tpushfl\n\tlock incl popping_hits\n\tpopfl\n\tjmp *%ecx\n"
        ".popsection");
#endif
#endif

/* The returns that pop, as the program counts them -- at the call, so that
 * the functions themselves read `%eax` nowhere. */
static unsigned popped;
#define POPS(call) (popped++, (call))

struct pair {
    int a, b, c;
};

FC NI int first(int a, int b, int c)
{
    (void)b, (void)c;
    return a;
}

FC NI int second(int a, int b, int c)
{
    (void)a, (void)c;
    return b;
}

FC NI int third(int a, int b, int c)
{
    (void)a, (void)b;
    return c;
}

/* Both halves of the result, each a plain copy. */
FC NI long long halves(int a, int b, int c)
{
    (void)c;
    return ((long long)b << 32) | (unsigned)a;
}

FC NI unsigned char narrow(int a, int b, int c, int d)
{
    (void)a, (void)b, (void)c;
    return (unsigned char)d;
}

/* The result is on the x87 stack; eight bytes are popped. */
FC NI double real(int a, int b, double c)
{
    return c + a - b;
}

/* Returned in memory: the caller's pointer is popped, and comes back in
 * `%eax`. */
NI struct pair make(int a, int b)
{
    struct pair p = { a + b, a - b, a * b };
    return p;
}

FC NI struct pair fastmake(int a, int b, int c)
{
    struct pair p = { c, b, a };
    return p;
}

NI int opaque(int x) { return x * 3 + 1; }

/* Two exits, one of them behind a call. */
FC NI int two_exits(int a, int b, int c)
{
    if (a > b)
        return c;
    return opaque(a) + b;
}

/* A return that pops nothing, beside them. */
NI int plain(int a) { return a + 1; }

/* What the functions are called with. */
volatile int in[] = { 41, 2, 3, 1, 42, 43, 0x01234567, 0x1ff, 10, 40, 7, 8, 9, 5, 77 };
volatile double in_real = 2.5;

#if defined(__i386__)
static struct pair raw;

/* `make` called by hand: what it leaves in `%eax`. */
NI static struct pair *made_by_hand(void)
{
    struct pair *in_eax;
    __asm__ volatile("pushl $3\n\tpushl $40\n\tpushl %1\n\tcall make\n\taddl $8, %%esp"
                     : "=a"(in_eax)
                     : "r"(&raw)
                     : "ecx", "edx", "memory", "cc");
    return in_eax;
}
#endif

int main(void)
{
    struct pair p = POPS(make(in[9], in[2])), q = POPS(fastmake(in[10], in[11], in[12]));
    printf("first %d second %d third %d\n", POPS(first(in[0], in[1], in[2])), POPS(second(in[3], in[4], in[2])),
           POPS(third(in[3], in[1], in[5])));
    printf("halves %llx narrow %d real %.1f\n", POPS(halves((int)0x89abcdef + in[3] - 1, in[6], in[1])),
           POPS(narrow(in[3], in[1], in[2], in[7])), POPS(real(in[8], in[2], in_real)));
    printf("make %d %d %d fastmake %d %d %d\n", p.a, p.b, p.c, q.a, q.b, q.c);
    printf("two %d %d plain %d\n", POPS(two_exits(in[13], in[3], in[14])), POPS(two_exits(in[3], in[13], in[14])),
           plain(in[0]));
#if defined(__i386__)
    {
        struct pair *in_eax = POPS(made_by_hand());
        printf("by hand: %s, %d %d %d\n", in_eax == &raw ? "the pointer" : "not the pointer", raw.a, raw.b,
               raw.c);
    }
#else
    puts("by hand: the pointer, 43 37 120");
#endif
#if defined(EXTERN_THUNKS) && defined(__i386__)
    if (popping_hits < popped || plain_hits == 0) {
        printf("thunks: %u popping returns through the thunk for %u made, %u plain\n", popping_hits, popped,
               plain_hits);
        return 1;
    }
#endif
    puts("thunks: ok");
    return 0;
}
