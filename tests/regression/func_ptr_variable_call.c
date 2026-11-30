/* A call through a function pointer VARIABLE named directly: `fp(x)`.
 *
 * The callee's value is the variable's value, read the way every other
 * read of that variable is.  The call had a reader of its own
 * (`load_func_ptr_variable`), which knew a local, a static local and a
 * plain global, and read every global by its source name from the default
 * address space:
 *
 *   * `int (*fp)(int) __asm__("storage");` -- the object is `storage`, the
 *     call read `fp`: an undefined symbol at link time, or another object
 *     that happens to have the name;
 *   * `int (*__seg_gs fp)(int);` -- the call read `fp(%rip)` without the
 *     `%gs:` every other read has: the wrong memory, silently.  (Linux
 *     declares its per-CPU variables this way.)
 *
 * One reader now (`lower_identifier`).  Each variable below is called by
 * name, in every storage a named function pointer can have, and the
 * segment-qualified one is given a real GS base so that the plain address
 * holds the WRONG function.
 */
#include <stdio.h>
#include <stdint.h>

#define NI __attribute__((noinline))
static NI int plus1(int x) { return x + 1; }
static NI int plus100(int x) { return x + 100; }

int (*global_fp)(int) = plus1;
static int (*static_fp)(int) = plus1;
int (*labelled_fp)(int) __asm__("labelled_fp_storage") = plus1;
static int (*static_labelled_fp)(int) __asm__("static_labelled_fp_storage") = plus1;
/* The same object under its assembler name. */
extern int (*labelled_again)(int) __asm__("labelled_fp_storage");
__thread int (*tls_fp)(int) = plus1;
static __thread int (*static_tls_fp)(int) = plus1;
int (*volatile volatile_fp)(int) = plus1;
typedef int (*fp_t)(int);
fp_t typedef_labelled_fp __asm__("typedef_labelled_fp_storage") = plus1;

NI int call_global(int x) { return global_fp(x); }
NI int call_static(int x) { return static_fp(x); }
NI int call_labelled(int x) { return labelled_fp(x); }
NI int call_static_labelled(int x) { return static_labelled_fp(x); }
NI int call_labelled_again(int x) { return labelled_again(x); }
NI int call_tls(int x) { return tls_fp(x) + static_tls_fp(x); }
NI int call_volatile(int x) { return volatile_fp(x); }
NI int call_typedef_labelled(int x) { return typedef_labelled_fp(x); }
NI int call_static_local(int x)
{
    static int (*local_static)(int) = plus1;
    int r = local_static(x);
    local_static = plus100;
    return r;
}
NI int call_local(int x)
{
    int (*volatile local)(int) = plus1;
    return local(x);
}
/* Tail position and argument position. */
NI int call_twice(int x) { return labelled_fp(labelled_fp(x)); }

#ifdef __x86_64__
/* The plain storage holds the wrong function; the segment's the right one. */
int (*__seg_gs gs_fp)(int) = plus100;
NI int call_gs(int x) { return gs_fp(x); }
NI int call_gs_twice(int x) { return gs_fp(gs_fp(x)); }

/* SYS_arch_prctl(ARCH_SET_GS, base), without a libc wrapper. */
static long set_gs_base(void *base)
{
    register long code __asm__("rdi") = 0x1001; /* ARCH_SET_GS */
    register void *addr __asm__("rsi") = base;
    register long nr __asm__("rax") = 158;      /* SYS_arch_prctl */
    __asm__ volatile("syscall" : "+r"(nr) : "r"(code), "r"(addr) : "rcx", "r11", "memory");
    return nr;
}
#endif

int main(void)
{
    printf("global %d static %d\n", call_global(1), call_static(1));
    printf("labelled %d static-labelled %d again %d typedef %d\n", call_labelled(1),
           call_static_labelled(1), call_labelled_again(1), call_typedef_labelled(1));
    labelled_fp = plus100;
    printf("after a store: labelled %d again %d twice %d\n", call_labelled(1), call_labelled_again(1),
           call_twice(1));
    printf("tls %d volatile %d local %d\n", call_tls(1), call_volatile(1), call_local(1));
    printf("static local %d", call_static_local(1));
    printf(" then %d\n", call_static_local(1));
#ifdef __x86_64__
    {
        /* `%gs:gs_fp` is `slot`: the segment base is the distance between
         * the two.  The object's own storage keeps `plus100`.  The slot is
         * on the stack, far above the image, so that the distance is an
         * address the kernel accepts as a base. */
        int (*slot)(int) = plus1;
        if (set_gs_base((char *)&slot - (uintptr_t)&gs_fp) != 0) {
            printf("gs: no ARCH_SET_GS here\n");
            return 0;
        }
        printf("gs %d twice %d\n", call_gs(1), call_gs_twice(1));
    }
#endif
    return 0;
}
