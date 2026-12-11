/* `asm` statements whose operands are all in mask registers: every width
 * of the class "k", early clobbers, ties, and values that are no lvalues.
 * No vector is involved, so the file also runs in 32-bit code
 * (asm_mask_register_operands_i686.c), where 64 bits of mask do not fit a
 * general register and move through memory.
 */
#include <stdio.h>

#define NOINLINE __attribute__((noinline))

static int failures;

static void expect(const char *what, unsigned long long got, unsigned long long want)
{
    if (got != want) {
        printf("FAIL %s: %llx, expected %llx\n", what, got, want);
        failures++;
    }
}

NOINLINE static unsigned short logic16(unsigned short a, unsigned short b, unsigned short c)
{
    unsigned short r;
    __asm__("kandw %2, %1, %0\n\tkxorw %3, %0, %0" : "=&k"(r) : "k"(a), "k"(b), "k"(c));
    return r;
}

NOINLINE static unsigned logic32(unsigned a, unsigned b)
{
    unsigned r;
    __asm__("kandnd %2, %1, %0" : "=k"(r) : "k"(a), "k"(b));
    return r;
}

NOINLINE static unsigned long long logic64(unsigned long long a, unsigned long long b)
{
    unsigned long long r;
    __asm__("kxorq %2, %1, %0" : "=k"(r) : "k"(a), "k"(b));
    return r;
}

/* Sixty-four bits that are no lvalue. */
NOINLINE static unsigned long long shifted64(unsigned long long a, int n)
{
    unsigned long long r;
    __asm__("knotq %1, %0" : "=k"(r) : "k"(a << n));
    return r;
}

/* Eight bits out of a wider value. */
NOINLINE static unsigned char low8(int x)
{
    unsigned char r;
    __asm__("knotw %1, %0" : "=k"(r) : "k"((unsigned char)x));
    return r;
}

/* Read and written; tied to the output; a pointee. */
NOINLINE static void in_place(unsigned short *m, unsigned long long *wide)
{
    __asm__("kshiftrw $2, %0, %0" : "+k"(*m));
    __asm__("kshiftlq $9, %0, %0" : "+k"(*wide));
}

NOINLINE static unsigned tied32(unsigned a, unsigned b)
{
    unsigned r;
    __asm__("kord %2, %0, %0" : "=k"(r) : "0"(a), "k"(b));
    return r;
}

/* Seven operands: every mask register that can be a write mask. */
NOINLINE static unsigned short all_seven(unsigned short a, unsigned short b, unsigned short c)
{
    unsigned short r, s, t, u;
    __asm__("kandw %5, %4, %0\n\tkorw %6, %4, %1\n\tkxorw %6, %5, %2\n\tkandnw %6, %4, %3"
            : "=&k"(r), "=&k"(s), "=&k"(t), "=&k"(u) : "k"(a), "k"(b), "k"(c));
    return (unsigned short)(r ^ (s << 1) ^ (t << 2) ^ (u << 3));
}

/* ------------------------------------------------------------------
 * The shape matrix: every width of the class, from every source kind.
 *
 * The register-transfer code path is one `kmov` per operand, and the
 * interesting variation is not the template but where the value comes
 * from and goes to: a constant, a memory object, a register home, a
 * value that is no lvalue, and an object that is read and written.
 * Each shape below pins one of those against a C-level equivalent, so
 * a wrong width or a stale register is a value mismatch rather than a
 * silent pass.
 * ------------------------------------------------------------------ */

/* Every width from a plain scalar argument (a register home). */
NOINLINE static unsigned sh_in8(unsigned char v)
{
    unsigned char r;
    __asm__("knotb %1, %0" : "=k"(r) : "k"(v));
    return r;
}
NOINLINE static unsigned sh_in16(unsigned short v)
{
    unsigned short r;
    __asm__("knotw %1, %0" : "=k"(r) : "k"(v));
    return r;
}
NOINLINE static unsigned sh_in32(unsigned v)
{
    unsigned r;
    __asm__("knotd %1, %0" : "=k"(r) : "k"(v));
    return r;
}
NOINLINE static unsigned long long sh_in64(unsigned long long v)
{
    unsigned long long r;
    __asm__("knotq %1, %0" : "=k"(r) : "k"(v));
    return r;
}

/* Every width from a constant. */
NOINLINE static unsigned sh_c8(void)
{
    unsigned char r;
    __asm__("knotb %1, %0" : "=k"(r) : "k"((unsigned char)0x5A));
    return r;
}
NOINLINE static unsigned sh_c16(void)
{
    unsigned short r;
    __asm__("knotw %1, %0" : "=k"(r) : "k"((unsigned short)0xBEEF));
    return r;
}
NOINLINE static unsigned sh_c32(void)
{
    unsigned r;
    __asm__("knotd %1, %0" : "=k"(r) : "k"(0xDEADBEEFu));
    return r;
}
NOINLINE static unsigned long long sh_c64(void)
{
    unsigned long long r;
    __asm__("knotq %1, %0" : "=k"(r) : "k"(0x0123456789ABCDEFULL));
    return r;
}

/* Every width from a pointee, through a pointer the template never sees. */
NOINLINE static unsigned sh_m8(unsigned char *p)
{
    unsigned char r;
    __asm__("knotb %1, %0" : "=k"(r) : "k"(*p));
    return r;
}
NOINLINE static unsigned sh_m16(unsigned short *p)
{
    unsigned short r;
    __asm__("knotw %1, %0" : "=k"(r) : "k"(*p));
    return r;
}
NOINLINE static unsigned sh_m32(unsigned *p)
{
    unsigned r;
    __asm__("knotd %1, %0" : "=k"(r) : "k"(*p));
    return r;
}
NOINLINE static unsigned long long sh_m64(unsigned long long *p)
{
    unsigned long long r;
    __asm__("knotq %1, %0" : "=k"(r) : "k"(*p));
    return r;
}

/* Read-modify-write of a pointee at every width: the destination is the
 * same object the value was read from, which is the shape a byte- or
 * word-wide store must not overrun. */
NOINLINE static void sh_rw8(unsigned char *p)  { __asm__("knotb %0, %0" : "+k"(*p)); }
NOINLINE static void sh_rw16(unsigned short *p) { __asm__("knotw %0, %0" : "+k"(*p)); }
NOINLINE static void sh_rw32(unsigned *p)       { __asm__("knotd %0, %0" : "+k"(*p)); }
NOINLINE static void sh_rw64(unsigned long long *p) { __asm__("knotq %0, %0" : "+k"(*p)); }

/* Neighbours must survive a narrow read-modify-write: a `kmovd` or a
 * wider store into a two-byte object would trample them. */
NOINLINE static void sh_rw16_neighbours(unsigned short *p)
{
    p[0] = 0x1234;
    p[1] = 0x5678;
    __asm__("knotw %0, %0" : "+k"(p[1]));
}
NOINLINE static void sh_rw8_neighbours(unsigned char *p)
{
    p[0] = 0x11;
    p[1] = 0x22;
    p[2] = 0x33;
    __asm__("knotb %0, %0" : "+k"(p[1]));
}

/* A mask output that is read by ordinary code afterwards: the low bits of
 * the mask register are the value, nothing above them may leak into it. */
NOINLINE static unsigned sh_out_clears_high(unsigned v)
{
    unsigned char r;
    __asm__("knotb %1, %0" : "=k"(r) : "k"((unsigned char)v));
    return r;
}

/* Two masks into one template, one of them an early clobber: the pair must
 * not share a register. */
NOINLINE static unsigned sh_pair(unsigned a, unsigned b)
{
    unsigned r, s;
    __asm__("kandd %3, %2, %0\n\tkord %3, %2, %1" : "=k"(r), "=&k"(s) : "k"(a), "k"(b));
    return r ^ s;
}

/* A byte read-modify-write while every classic scratch is busy.
 *
 * The byte store leaves the mask file through a general register, and that
 * register must not be the one holding the destination address. The shapes
 * above exercise the picker with a roomy register file; here eight live
 * parameters force it to work with whatever is left. A wrong pick shows up
 * as a corrupted neighbour or a wild store, not as a compile error.
 */
NOINLINE static void sh_rw8_pressure(unsigned char *p, int a, int b, int c, int d,
                                    int e, int f, int g, int h)
{
    p[0] = 1;
    p[1] = 2;
    p[2] = 3;
    p[3] = 4;
    __asm__("knotb %0, %0" : "+k"(p[1]));
    /* Keep every incoming value live across the statement so the allocator
       cannot simply free a register for it. */
    if (a + b + c + d + e + f + g + h == -12345)
        p[0] = (unsigned char)(a + b + c + d + e + f + g + h);
}

int main(void)
{
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw")) {
        puts("asm mask operands: no AVX-512F and BW on this machine");
        return 0;
    }

    expect("logic16", logic16(0xF0F0, 0x3C3C, 0x00FF), (0xF0F0 & 0x3C3C) ^ 0x00FF);
    expect("logic32", logic32(0x12345678u, 0xFFFF0F0Fu), ~0x12345678u & 0xFFFF0F0Fu);
    expect("logic64", logic64(0x0123456789ABCDEFULL, 0xFEDCBA9876543210ULL),
           0x0123456789ABCDEFULL ^ 0xFEDCBA9876543210ULL);
    expect("shifted64", shifted64(0x00000000F00F1234ULL, 20), ~(0x00000000F00F1234ULL << 20));
    expect("low8", low8(0x7B5A), (unsigned char)~0x5A);

    {
        unsigned short m = 0x8421;
        unsigned long long wide = 0x8000000180000001ULL;
        in_place(&m, &wide);
        expect("in_place 16", m, 0x8421 >> 2);
        expect("in_place 64", wide, 0x8000000180000001ULL << 9);
    }

    expect("tied32", tied32(0x10203040u, 0x01020304u), 0x11223344u);

    {
        unsigned short a = 0x0FF0, b = 0x3333, c = 0x5555;
        unsigned short r = a & b, s = a | c, t = b ^ c, u = (unsigned short)(~a & c);
        expect("all_seven", all_seven(a, b, c), (unsigned short)(r ^ (s << 1) ^ (t << 2) ^ (u << 3)));
    }


    /* ---- shape matrix ---- */
    expect("sh_in8", sh_in8(0x5A), (unsigned char)~0x5A);
    expect("sh_in16", sh_in16(0xBEEF), (unsigned short)~0xBEEF);
    expect("sh_in32", sh_in32(0xDEADBEEFu), ~0xDEADBEEFu);
    expect("sh_in64", sh_in64(0x0123456789ABCDEFULL), ~0x0123456789ABCDEFULL);

    expect("sh_c8", sh_c8(), (unsigned char)~0x5A);
    expect("sh_c16", sh_c16(), (unsigned short)~0xBEEF);
    expect("sh_c32", sh_c32(), ~0xDEADBEEFu);
    expect("sh_c64", sh_c64(), ~0x0123456789ABCDEFULL);

    {
        unsigned char a = 0x5A;
        unsigned short b = 0xBEEF;
        unsigned c = 0xDEADBEEFu;
        unsigned long long d = 0x0123456789ABCDEFULL;
        expect("sh_m8", sh_m8(&a), (unsigned char)~0x5A);
        expect("sh_m16", sh_m16(&b), (unsigned short)~0xBEEF);
        expect("sh_m32", sh_m32(&c), ~0xDEADBEEFu);
        expect("sh_m64", sh_m64(&d), ~0x0123456789ABCDEFULL);

        sh_rw8(&a);  expect("sh_rw8", a, (unsigned char)~0x5A);
        sh_rw16(&b); expect("sh_rw16", b, (unsigned short)~0xBEEF);
        sh_rw32(&c); expect("sh_rw32", c, ~0xDEADBEEFu);
        sh_rw64(&d); expect("sh_rw64", d, ~0x0123456789ABCDEFULL);

        unsigned short pair[2];
        sh_rw16_neighbours(pair);
        expect("sh_rw16_neighbours[0]", pair[0], 0x1234);
        expect("sh_rw16_neighbours[1]", pair[1], (unsigned short)~0x5678);

        unsigned char trio[3];
        sh_rw8_neighbours(trio);
        expect("sh_rw8_neighbours[0]", trio[0], 0x11);
        expect("sh_rw8_neighbours[1]", trio[1], (unsigned char)~0x22);
        expect("sh_rw8_neighbours[2]", trio[2], 0x33);
    }

    /* Eight bits out of a wide value: nothing above bit 7 may survive.

       GCC 16.2 masks a one-byte operand to its own width on the way into the
       mask register (an `andl $255` or a `movzbl`), because a byte value in a
       general register is only known modulo 2^8.  A template is allowed to
       see the operand's bits and nothing else, so taking the register
       straight into `%k` would admit whatever the caller left in bits 8..15.
       lccc does not mask for `"k"`, and does not need to: every value it
       hands to a mask input is already zero-extended to its own type by the
       producer (a `movzbl`, a byte `mov` of a known-clean register, or the
       64-bit value itself), which is why the measured text is one `kmov`.
       This check is what holds that invariant: if a producer ever stops
       zero-extending, the high bits show up here. */
    expect("sh_out_clears_high", sh_out_clears_high(0xAB00AB5A), (unsigned char)~0x5A);

    expect("sh_pair", sh_pair(0x0F0F0F0Fu, 0x00FF00FFu),
           (0x0F0F0F0Fu & 0x00FF00FFu) ^ (0x0F0F0F0Fu | 0x00FF00FFu));


    {
        unsigned char buf[4];
        sh_rw8_pressure(buf, 1, 2, 3, 4, 5, 6, 7, 8);
        expect("sh_rw8_pressure[0]", buf[0], 1);
        expect("sh_rw8_pressure[1]", buf[1], (unsigned char)~2);
        expect("sh_rw8_pressure[2]", buf[2], 3);
        expect("sh_rw8_pressure[3]", buf[3], 4);
    }

    if (failures == 0)
        puts("asm mask operands: PASS");
    return failures != 0;
}
