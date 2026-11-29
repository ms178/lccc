/* vector_param_object_home.c at `-O2 -mavx2 -fstack-protector-strong`: a 256-bit parameter object asks for
   no alignment, and under a canary it gets none.  */
#include "vector_param_object_home.c"
