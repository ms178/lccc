/* IA-32: `regparm(N)` is part of the function TYPE.
 *
 * A call through a pointer passes its arguments by the pointer's type --
 * a typedef, a struct member, an array element, a parameter, a local, a
 * returned pointer, a cast.  lccc recorded `regparm` by function NAME only,
 * so every such call used the unit's own convention (the stack, or what
 * `-mregparm=` says) whatever the type said: wrong arguments, silently, in
 * all fifteen places a pointer type can be written.
 *
 * And an attribute is the attribute of the declaration it is written in:
 * a parameter `int regparm(3) (*f)(int)` says nothing about the function
 * that takes it, a member nothing about the function that returns the
 * struct, and a member nothing about the next member.  All three leaked.
 *
 * The callees and two of the callers are assembly, so that a compiler
 * cannot be wrong twice and agree with itself: each probe computes its
 * result from the registers and stack words its convention names, and
 * answers 4321 for the arguments (1, 2, 3, 4) -- scaled by the loop below
 * -- only if each argument is where the convention puts it.
 *
 * Every function is given its convention explicitly, so the same text is
 * the test under `-mregparm=3` (i686_regparm_pointer_types_base3.c), where
 * `regparm(0)` is the convention that differs from the unit's -- the
 * kernel's `asmlinkage`.  That includes the one library function called:
 * a C library is not compiled with `-mregparm=3`, and its headers do not
 * say so.
 */
#define RP(n) __attribute__((regparm(n)))
extern int RP(0) puts(const char *);
/* The count a function has without the attribute: what `-mregparm=` says.
 * (i686_regparm_pointer_types_base3.c defines it; no macro predefines it.) */
#ifndef UNIT_REGPARM
#define UNIT_REGPARM 0
#endif
#define FC __attribute__((fastcall))
#define NI __attribute__((noinline))

typedef int RP(3) R3(int, int, int, int);
typedef int RP(2) R2(int, int, int, int);
typedef int RP(1) R1(int, int, int, int);
typedef int RP(0) R0(int, int, int, int);
typedef int FC F4(int, int, int, int);
typedef int RP(3) RW(long long, int);
typedef int RP(3) RV(int, ...);
struct rec { int a, b, c, d, e; };
typedef struct rec RP(3) RS(int, int);

_Static_assert(!__builtin_types_compatible_p(R3 *, R0 *), "regparm is part of the function type");
_Static_assert(!__builtin_types_compatible_p(R3 *, R2 *), "and so is its count");
_Static_assert(!__builtin_types_compatible_p(R2 *, R1 *), "and so is its count");
_Static_assert(!__builtin_types_compatible_p(R3 *, F4 *), "regparm(3) is not fastcall");

extern R3 probe3;
extern R2 probe2;
extern R1 probe1;
extern R0 probe0;
extern F4 probef;
extern RW probew;
extern RV probev;
extern RS probes;
/* Assembly callers that pass on the stack: for C functions that must be
 * `regparm(0)` whatever their parameters and return types say. */
extern int RP(0) call_stack3(void *callee, void *f, int a, int b);

/* The probes.  Each checks that the stack is aligned as the ABI has it at
 * a call (%esp + 4 a multiple of 16) and answers -999 if not. */
__asm__(".text\n"
        ".globl probe3\nprobe3:\n"     /* eax, edx, ecx, 4(%esp) */
        "pushl %esi\n leal 8(%esp),%esi\n testl $15,%esi\n popl %esi\n jnz 9f\n"
        "imull $10,%edx,%edx\n addl %edx,%eax\n imull $100,%ecx,%ecx\n addl %ecx,%eax\n"
        "imull $1000,4(%esp),%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probe2\nprobe2:\n"     /* eax, edx, 4(%esp), 8(%esp) */
        "leal 4(%esp),%ecx\n testl $15,%ecx\n jnz 9f\n"
        "imull $10,%edx,%edx\n addl %edx,%eax\n imull $100,4(%esp),%ecx\n addl %ecx,%eax\n"
        "imull $1000,8(%esp),%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probe1\nprobe1:\n"     /* eax, 4(%esp), 8(%esp), 12(%esp) */
        "leal 4(%esp),%ecx\n testl $15,%ecx\n jnz 9f\n"
        "imull $10,4(%esp),%edx\n addl %edx,%eax\n imull $100,8(%esp),%ecx\n addl %ecx,%eax\n"
        "imull $1000,12(%esp),%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probe0\nprobe0:\n"     /* 4(%esp) ... 16(%esp) */
        "leal 4(%esp),%ecx\n testl $15,%ecx\n jnz 9f\n"
        "movl 4(%esp),%eax\n imull $10,8(%esp),%edx\n addl %edx,%eax\n"
        "imull $100,12(%esp),%ecx\n addl %ecx,%eax\n imull $1000,16(%esp),%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probef\nprobef:\n"     /* ecx, edx, 4(%esp), 8(%esp); pops 8 */
        "leal 4(%esp),%eax\n testl $15,%eax\n jnz 8f\n"
        "movl %ecx,%eax\n imull $10,%edx,%edx\n addl %edx,%eax\n imull $100,4(%esp),%ecx\n addl %ecx,%eax\n"
        "imull $1000,8(%esp),%ecx\n addl %ecx,%eax\n ret $8\n"
        ".globl probew\nprobew:\n"     /* a 64-bit argument in eax:edx, then ecx */
        "imull $10,%edx,%edx\n addl %edx,%eax\n imull $100,%ecx,%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probev\nprobev:\n"     /* variable arguments: all on the stack */
        "movl 4(%esp),%eax\n imull $10,8(%esp),%edx\n addl %edx,%eax\n"
        "imull $100,12(%esp),%ecx\n addl %ecx,%eax\n ret\n"
        ".globl probes\nprobes:\n"     /* the result's address in eax, then edx, ecx; nothing popped */
        "movl %edx,(%eax)\n movl %ecx,4(%eax)\n addl %ecx,%edx\n movl %edx,8(%eax)\n"
        "movl $7,12(%eax)\n movl $9,16(%eax)\n ret\n"
        "8: movl $-999,%eax\n ret $8\n"
        "9: movl $-999,%eax\n ret\n"
        /* call_stack3(callee, f, a, b): callee(f, a, b), all on the stack */
        ".globl call_stack3\ncall_stack3:\n"
        "pushl 16(%esp)\n pushl 16(%esp)\n pushl 16(%esp)\n call *16(%esp)\n addl $12,%esp\n ret\n");

/* The places a pointer to such a function is written. */
static R3 *volatile p3 = probe3;
static R2 *volatile p2 = probe2;
static R1 *volatile p1 = probe1;
static R0 *volatile p0 = probe0;
static F4 *volatile pf = probef;
static RW *volatile pw = probew;
static RV *volatile pv = probev;
static RS *volatile ps = probes;
struct hooks {
    R3 *by_typedef;
    int RP(3) (*spelled)(int, int, int, int);
    int (RP(2) *inside)(int, int, int, int);
    int (*behind)(int, int, int, int) RP(1);
    RP(0) int (*in_front)(int, int, int, int);
    R3 *table[2];
};
static volatile struct hooks hooks = {probe3, probe3, probe2, probe1, probe0, {probe3, probe3}};
static int RP(3) (*volatile global_spelled)(int, int, int, int) = probe3;
static R2 *volatile table[2] = {probe2, probe2};

static NI int by_parameter(int RP(3) (*f)(int, int, int, int), R1 *g, int k)
{
    return f(k, 2 * k, 3 * k, 4 * k) - g(k, 2 * k, 3 * k, 4 * k);
}
static NI R3 *choose(int n) { return n ? p3 : probe3; }
static NI int by_cast(void *f, int k)
{
    return ((R0 *)f)(k, 2 * k, 3 * k, 4 * k) + ((int RP(0) (*)(int, int, int, int))f)(k, 2 * k, 3 * k, 4 * k);
}

/* A convention in a parameter, or in the struct a function returns, is not
 * the function's: these take their arguments on the stack, as declared,
 * and the assembly caller passes them there. */
NI int RP(0) takes_regparm(int RP(3) (*f)(int, int, int, int), int a, int b) { return f(a, 2 * a, 3 * a, 4 * a) + b; }
NI int RP(0) takes_fastcall(int FC (*f)(int, int, int, int), int a, int b) { return f(a, 2 * a, 3 * a, 4 * a) + b; }
static int holder_calls;
RP(0) struct holder { int FC (*f)(int, int, int, int); } *NI make_holder(void *f, int a, int b)
{
    static struct holder h;
    h.f = (F4 *)f;
    holder_calls += a + b;
    return &h;
}
/* Nor is one written behind a struct's body: it is the struct's, which has
 * none, and is ignored (GCC warns).  The function's is the one in front. */
RP(0) struct tagged { int x; } RP(3) *NI make_tagged(void *unused, int a, int b)
{
    static struct tagged t;
    (void)unused;
    t.x = a * 1000 + b;
    return &t;
}
/* ... and a member's is not the next member's. */
struct both { int FC not_a_function; int RP(0) (*plain)(int, int, int, int); };
static volatile struct both both = {0, probe0};

/* Where the attribute is written decides whose it is (GCC applies it to
 * the type built when it is reached).  Among the specifiers it is the
 * declared entity's: the function `get_outer`, not the function it returns
 * a pointer to.  Inside the parentheses it is written for the type they are
 * derived from: the function `get_inner` returns a pointer to, and the
 * functions the elements of `in_table` point to.  And for an array of
 * pointers it is written for nothing among the specifiers (GCC warns). */
typedef int plain4(int, int, int, int);
NI int plain_sum(int a, int b, int c, int d) { return a + 10 * b + 100 * c + 1000 * d; }
NI int RP(2) (*get_outer(int a, int b, int c))(int, int, int, int) { return a + 2 * b + 3 * c == 14 ? plain_sum : 0; }
NI int (RP(3) *get_inner(void *f, int a, int b))(int, int, int, int) { return a + 2 * b == 5 ? (R3 *)f : 0; }
typedef RP(2) plain4 *outer_fn(int, int, int);
typedef R3 *inner_fn(void *, int, int);
_Static_assert(__builtin_types_compatible_p(__typeof__(get_outer), outer_fn), "the declared function's");
_Static_assert(__builtin_types_compatible_p(__typeof__(get_inner), inner_fn), "the returned pointer's");
static outer_fn *volatile p_outer = get_outer;
static inner_fn *volatile p_inner = get_inner;
static int (RP(3) *volatile in_table[2])(int, int, int, int) = {probe3, probe3};
static int RP(3) (*volatile ignored_table[2])(int, int, int, int) = {plain_sum, plain_sum};
_Static_assert(__builtin_types_compatible_p(__typeof__(in_table[0]), R3 *volatile), "the elements' functions");
_Static_assert(__builtin_types_compatible_p(__typeof__(ignored_table[0]), plain4 *volatile), "nobody's");

/* A function type that the specifiers name instead of the declarator
 * deriving it: the attribute is the named function's, or the function's a
 * typedef'd pointer points to. */
extern plain4 RP(3) probe3_by_name;
__asm__(".globl probe3_by_name\n.set probe3_by_name, probe3\n");
typedef plain4 RP(3) *named_r3;
_Static_assert(__builtin_types_compatible_p(__typeof__(probe3_by_name), R3), "a function declared by a typedef");
_Static_assert(__builtin_types_compatible_p(named_r3, R3 *), "a pointer typedef of a function typedef");
static named_r3 volatile p_named = probe3;

/* A type name's convention ends with the type name: the cast behind it,
 * the declaration behind it, are not `fastcall` for it. */
static NI int two_casts(void *fast, void *plain, int k)
{
    return ((int FC (*)(int, int, int, int))fast)(k, 2 * k, 3 * k, 4 * k)
         - ((int (*)(int, int, int, int))plain)(k, 2 * k, 3 * k, 4 * k);
}
static NI int cast_then_declaration(void *fast, void *plain, int k)
{
    int a = ((int FC (*)(int, int, int, int))fast)(k, 2 * k, 3 * k, 4 * k);
    int (*f)(int, int, int, int) = plain;
    return a - f(k, 2 * k, 3 * k, 4 * k);
}
static NI int sizeof_then_cast(void *plain, int k)
{
    return (int)sizeof(int FC (*)(int)) - (int)sizeof(void *)
         + ((int (*)(int, int, int, int))plain)(k, 2 * k, 3 * k, 4 * k);
}
/* ... and one written for an object, which has none (GCC warns), is not
 * the convention of a function type in its initializer. */
static NI int object_then_cast(void *plain, int k)
{
    int FC x = ((int (*)(int, int, int, int))plain)(k, 2 * k, 3 * k, 4 * k);
    return x;
}
/* Nor is a parameter's the next parameter's: `fastcall` here and `regparm`
 * there are not the two on one function that is an error. */
static NI int two_parameters(int FC (*f)(int, int, int, int), int RP(1) (*g)(int, int, int, int), int k)
{
    return f(k, 2 * k, 3 * k, 4 * k) - g(k, 2 * k, 3 * k, 4 * k);
}

/* The unit's own convention, as an assembly callee: for a function type
 * that must have been given no attribute at all. */
extern plain4 probe_default;
#if UNIT_REGPARM == 3
__asm__(".globl probe_default\n.set probe_default, probe3\n");
#else
__asm__(".globl probe_default\n.set probe_default, probe0\n");
#endif
#define ARGS_OF(k) (k), 2 * (k), 3 * (k), 4 * (k)

/* Behind an asm label the attribute is the declaration's all the same. */
extern int labelled(int, int, int, int) __asm__("probe2") RP(2);
static int (*volatile labelled_pointer)(int, int, int, int) __asm__("labelled_pointer_storage") RP(2) = probe2;
_Static_assert(__builtin_types_compatible_p(__typeof__(labelled), R2), "behind an asm label");

/* One written behind a declarator is that declarator's; the specifiers'
 * is every declarator's -- at file scope and in a block. */
extern int behind_first(int, int, int, int) __asm__("probe1") RP(1),
           behind_second(int, int, int, int) __asm__("probe_default");
extern int RP(1) in_front_first(int, int, int, int) __asm__("probe1"),
                 in_front_second(int, int, int, int) __asm__("probe1");
_Static_assert(__builtin_types_compatible_p(__typeof__(behind_second), plain4), "not the next declarator's");
_Static_assert(__builtin_types_compatible_p(__typeof__(in_front_second), R1), "every declarator's");
static NI int in_a_block(void *one, void *unit, int k)
{
    int RP(1) (*a)(int, int, int, int) = one, (*b)(int, int, int, int) = one;
    int (*c)(int, int, int, int) RP(1) = one, (*d)(int, int, int, int) = unit;
    return a(ARGS_OF(k)) + b(ARGS_OF(k)) + c(ARGS_OF(k)) + d(ARGS_OF(k));
}
/* A declaration inside an initializer is not the declaration it initializes. */
static NI int in_an_initializer(void *one, void *unit, int k)
{
    int RP(1) (*a)(int, int, int, int) = ({ plain4 *inner = unit; inner(ARGS_OF(k)) == 4321 * k ? one : 0; });
    return a(ARGS_OF(k));
}
/* Nor is a definition's convention that of the declarations in its body. */
static NI int RP(1) a_regparm_definition(void *unit, int k)
{
    plain4 *inner = unit;
    int (*spelled)(int, int, int, int) = unit;
    return inner(ARGS_OF(k)) + spelled(ARGS_OF(k));
}

/* Inherited from a previous declaration. */
int RP(3) inherited(int, int, int, int);
NI int inherited(int a, int b, int c, int d) { return a + 10 * b + 100 * c + 1000 * d; }
static R3 *volatile pi = inherited;

int main(void)
{
    for (int k = 1; k < 200; k++) {
        int want = 4321 * k;
        R3 *local = p3;
        R2 *row[2] = {p2, p2};
        struct rec r = ps(k, 2 * k);
#define ARGS k, 2 * k, 3 * k, 4 * k
        if (p3(ARGS) != want) return 1;
        if (p2(ARGS) != want) return 2;
        if (p1(ARGS) != want) return 3;
        if (p0(ARGS) != want) return 4;
        if (pf(ARGS) != want) return 5;
        if (hooks.by_typedef(ARGS) != want) return 6;
        if (hooks.spelled(ARGS) != want) return 7;
        if (hooks.inside(ARGS) != want) return 8;
        if (hooks.behind(ARGS) != want) return 9;
        if (hooks.in_front(ARGS) != want) return 10;
        if (hooks.table[k & 1](ARGS) != want) return 11;
        if (global_spelled(ARGS) != want) return 12;
        if (table[k & 1](ARGS) != want) return 13;
        if (local(ARGS) != want) return 14;
        if (row[k & 1](ARGS) != want) return 15;
        if (by_parameter(p3, p1, k) != 0) return 16;
        if (choose(k & 1)(ARGS) != want) return 17;
        if ((k & 1 ? p3 : local)(ARGS) != want) return 18;
        if ((*p3)(ARGS) != want || (**local)(ARGS) != want) return 19;
        if (by_cast((void *)probe0, k) != 2 * want) return 20;
        if (pw(((long long)(2 * k) << 32) | (unsigned)k, 3 * k) != 321 * k) return 21;
        if (pv(k, 2 * k, 3 * k) != 321 * k) return 22;
        if (r.a != k || r.b != 2 * k || r.c != 3 * k || r.d != 7 || r.e != 9) return 23;
        if (pi(ARGS) != want || inherited(ARGS) != want) return 24;
        if (both.plain(ARGS) != want) return 25;
        if (call_stack3((void *)takes_regparm, (void *)probe3, k, 5) != want + 5) return 26;
        if (call_stack3((void *)takes_fastcall, (void *)probef, k, 6) != want + 6) return 27;
        struct holder *h = (struct holder *)call_stack3((void *)make_holder, (void *)probef, k, 1);
        if (h->f(ARGS) != want) return 28;
        struct tagged *t = (struct tagged *)call_stack3((void *)make_tagged, 0, k, 3);
        if (t->x != k * 1000 + 3) return 29;
        if (p_outer(2, 3, 2)(ARGS) != want) return 31;
        if (p_inner((void *)probe3, 1, 2)(ARGS) != want) return 32;
        if (get_outer(2, 3, 2)(ARGS) != want || get_inner((void *)probe3, 1, 2)(ARGS) != want) return 33;
        if (in_table[k & 1](ARGS) != want || ignored_table[k & 1](ARGS) != want) return 34;
        if (probe3_by_name(ARGS) != want || p_named(ARGS) != want) return 35;
        if (two_casts((void *)probef, (void *)plain_sum, k) != 0) return 36;
        if (cast_then_declaration((void *)probef, (void *)plain_sum, k) != 0) return 37;
        if (sizeof_then_cast((void *)plain_sum, k) != want) return 38;
        if (object_then_cast((void *)plain_sum, k) != want) return 39;
        if (two_parameters(probef, probe1, k) != 0) return 40;
        if (labelled(ARGS) != want || labelled_pointer(ARGS) != want) return 41;
        if (behind_first(ARGS) != want || behind_second(ARGS) != want) return 42;
        if (in_front_first(ARGS) != want || in_front_second(ARGS) != want) return 43;
        if (in_a_block((void *)probe1, (void *)probe_default, k) != 4 * want) return 44;
        if (in_an_initializer((void *)probe1, (void *)probe_default, k) != want) return 45;
        if (a_regparm_definition((void *)probe_default, k) != 2 * want) return 46;
    }
    if (holder_calls != 199 * 200 / 2 + 199) return 30;
    puts("regparm pointer types: ok");
    return 0;
}
