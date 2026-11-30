/* vector_in_struct_call_result.c with AVX2: the same stores are VEX-encoded, and a callee that
   returns in `%xmm0` is reached with the upper halves clean.  */
#include "vector_in_struct_call_result.c"
