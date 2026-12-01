/* The same program where every function takes three arguments in registers
 * unless its type says otherwise: `regparm(0)` is then the convention a
 * pointer type has to carry (the kernel's `asmlinkage`), and `regparm(3)`
 * written out is the unit's own. */
#define UNIT_REGPARM 3
#include "i686_regparm_pointer_types.c"
