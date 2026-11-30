/* A basic `asm` statement -- one without a colon -- is the assembler's text
 * as it is written; an extended one is a template.
 *
 *     asm("kmovw %k1, %eax");
 *
 * was "invalid 'asm': operand number out of range": the `%k1` was read as
 * operand 1 printed as a 32-bit register.  Every reader behind the parser
 * told the two kinds apart by whether the statement had operands, clobbers
 * or labels, and read a template in both.  So the `%%` and the `%=` of a
 * basic statement were rewritten too, and an extended statement with
 * nothing behind its colon kept its `{att|intel}` and its `%{`.
 *
 * The statements below put their own text into strings, and the program
 * prints what the assembler was given.
 */
extern int printf(const char *, ...);
extern int puts(const char *);

extern const char basic_text[], basic_volatile_text[], extended_text[], clobber_text[], operand_text[];

#define STRING(name, text) ".pushsection .rodata\n" #name ": .asciz \"" text "\"\n.popsection"

static void strings(int value)
{
    /* Every character a template gives a meaning to. */
    __asm__(STRING(basic_text, "%k1 %h0 %0 %l1 %c2 %% %= {att|intel} %{ %| %} 100% } | { %"));
    __asm__ volatile(STRING(basic_volatile_text, "%0 %%0 {x} %"));
    /* A colon and nothing else: a template all the same. */
    __asm__(STRING(extended_text, "%% {att|intel} %{ %| %} mov{l}") :);
    __asm__(STRING(clobber_text, "%% {att|intel} %{%%k1%}%{z%}") : : : "memory");
    __asm__(STRING(operand_text, "%% {att|intel} %{ %| %} $%c0") : : "i"(1234));
    (void)value;
}

/* `%=` is one number for each statement, wherever it stands in it. */
static int unique_labels(int a)
{
    __asm__("jmp .Lunique%=\n\taddl $100, %0\n.Lunique%=:\n\taddl $1, %0" : "+r"(a));
    __asm__("jmp .Lunique%=\n\taddl $100, %0\n.Lunique%=:\n\taddl $2, %0" : "+r"(a));
    return a;
}

/* A naked function is its statements' text and nothing else: basic text as
 * written, a template expanded, a constant operand printed. */
#if defined(__x86_64__) || defined(__i386__)
__attribute__((naked, noinline)) static int naked_basic(void)
{
    __asm__("movl $41, %eax # %k1 %0 %% {x|y} %{\n\tincl %eax\n\tret");
}
__attribute__((naked, noinline)) static int naked_extended(void)
{
    __asm__("mov{l|} $41, %%eax # {x|y} %{ %}\n\taddl $2, %%eax\n\tret" :);
}
__attribute__((naked, noinline)) static int naked_clobber(void)
{
    __asm__("movl $41, %%eax # {x|y} %{ %}\n\taddl $3, %%eax\n\tret" : : : "eax");
}
__attribute__((naked, noinline)) static int naked_constant(void)
{
    __asm__("movl $%c0, %%eax # {x|y}\n\tret" : : "i"(1234));
}
#else
static int naked_basic(void) { return 42; }
static int naked_extended(void) { return 43; }
static int naked_clobber(void) { return 44; }
static int naked_constant(void) { return 1234; }
#endif

int main(void)
{
    strings(1);
    printf("basic:    [%s]\n", basic_text);
    printf("volatile: [%s]\n", basic_volatile_text);
    printf("extended: [%s]\n", extended_text);
    printf("clobber:  [%s]\n", clobber_text);
    printf("operand:  [%s]\n", operand_text);
    printf("unique:   %d\n", unique_labels(10));
    printf("naked:    %d %d %d %d\n", naked_basic(), naked_extended(), naked_clobber(), naked_constant());
    return 0;
}
