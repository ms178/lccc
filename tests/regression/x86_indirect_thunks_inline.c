/* x86-64, the thunks written out at each branch.  The computed goto of
 * this program returned garbage here from -O1: the peephole took the
 * thunk of a jump for a call and a return. */
#include "x86_indirect_thunks.c"
