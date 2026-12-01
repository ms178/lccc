/* vector_in_struct_call_result.c on i686: a 16-byte vector in a struct is returned in memory and
   a bare one in `%xmm0`, and neither call is marked as a vector carrier.  */
#include "vector_in_struct_call_result.c"
