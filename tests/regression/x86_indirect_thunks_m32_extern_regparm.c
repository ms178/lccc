/* IA-32 as a kernel is built: three arguments in registers leave none of
 * %eax, %edx, %ecx for the target of an indirect call. */
#include "x86_indirect_thunks.c"
