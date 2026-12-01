/* IA-32 assembly: a bare symbol in operand position is memory at the
 * symbol's address, to every instruction that takes memory.
 *
 * `lock incl counter` -- how 32-bit assembly counts something -- was
 * "expecting lockable instruction after `lock'", and thirty of the first
 * hundred and twenty-seven instruction forms tried on a bare symbol were
 * "unsupported operands" or "requires memory operand": `xchgl %eax, counter`,
 * `shll $1, counter`, `imull counter, %eax`, `sete counter`, `cmovel counter,
 * %eax`, `bsfl counter, %eax`, `fldcw counter`.  Each assembled at -m64 and
 * with any register in the address.
 *
 * Every routine below changes the words by instructions on their bare
 * names, and the program prints what they hold.  The oracle's assembler is
 * GNU as.
 */
extern int printf(const char *, ...);

unsigned bare_a = 5, bare_b = 0x00f0, bare_c = 7, bare_d = 0x80000001u;
unsigned char bare_flag = 0x5a, bare_byte = 0x81;
unsigned short bare_word = 0x1234, bare_cw;
unsigned bare_mxcsr;

__asm__(".text\n"
        ".globl bare_locked\n"
        "bare_locked:\n"
        "\tlock incl bare_a\n"
        "\tlock addl $10, bare_a\n"
        "\tlock decl bare_c\n"
        "\tlock orl $0x100, bare_b\n"
        "\tlock andl $0xfffffff0, bare_d\n"
        "\tlock xorl $0xff, bare_c\n"
        "\tlock negl bare_c\n"
        "\tlock notl bare_c\n"
        "\tlock btsl $4, bare_a\n"
        "\tlock btrl $0, bare_a\n"
        "\tlock btcl $9, bare_b\n"
        "\tmovl $3, %eax\n"
        "\tlock xaddl %eax, bare_a\n"
        "\tmovl bare_d, %eax\n"
        "\tmovl $0x1234, %ecx\n"
        "\tlock cmpxchgl %ecx, bare_d\n"
        "\tlock incw bare_word\n"
        "\tlock incb bare_byte\n"
        "\tlock subl $1, bare_b\n"
        "\tlock adcl $0, bare_b\n"
        "\tlock sbbl $0, bare_b\n"
        "\tret\n"
        ".globl bare_plain\n"
        "bare_plain:\n"
        "\tmovl $0x1111, %eax\n"
        "\txchgl %eax, bare_a\n"
        "\txchgl bare_b, %eax\n"
        "\txchgw %ax, bare_word\n"
        "\txchgb %al, bare_byte\n"
        "\tshll $1, bare_c\n"
        "\tshll bare_c\n"
        "\tmovb $3, %cl\n"
        "\tshrl %cl, bare_d\n"
        "\tsarl $2, bare_c\n"
        "\troll $1, bare_d\n"
        "\trorl $3, bare_a\n"
        "\tmovl $3, %eax\n"
        "\timull bare_c, %eax\n"
        "\timull $5, bare_b, %edx\n"
        "\taddl %edx, %eax\n"
        "\tcmpl $0, bare_a\n"
        "\tsete bare_flag\n"
        "\tsetne bare_byte\n"
        "\tmovl $77, %edx\n"
        "\tcmovnel bare_d, %edx\n"
        "\taddl %edx, %eax\n"
        "\tbsfl bare_b, %edx\n"
        "\taddl %edx, %eax\n"
        "\tbsrl bare_b, %edx\n"
        "\taddl %edx, %eax\n"
        "\tmovzbl bare_flag, %edx\n"
        "\taddl %edx, %eax\n"
        "\tmovswl bare_word, %edx\n"
        "\taddl %edx, %eax\n"
        "\tshldl $4, %eax, bare_a\n"
        "\tshrdl $4, %eax, bare_b\n"
        "\tfnstcw bare_cw\n"
        "\tfldcw bare_cw\n"
        "\tprefetcht0 bare_a\n"
        "\tret\n"
        ".globl bare_segment\n"
        "bare_segment:\n"
        "\tmovw %ds, bare_word\n"
        "\tmovw bare_word, %es\n"
        "\tmovw %es, %ax\n"
        "\tmovw %ds, %dx\n"
        "\tcmpw %ax, %dx\n"
        "\tsete bare_flag\n"
        "\tmovzbl bare_flag, %eax\n"
        "\tmovw $0x4321, bare_word\n"
        "\tret\n");

extern void bare_locked(void);
extern unsigned bare_plain(void);
extern unsigned bare_segment(void);

int main(void)
{
    unsigned result;
    bare_locked();
    printf("locked: %x %x %x %x %x %x\n", bare_a, bare_b, bare_c, bare_d, bare_word, bare_byte);
    result = bare_plain();
    printf("plain: %x; %x %x %x %x %x %x %x\n", result, bare_a, bare_b, bare_c, bare_d, bare_word, bare_byte,
           bare_flag);
    result = bare_segment();
    printf("segment: %u %x\n", result, bare_word);
    return 0;
}
