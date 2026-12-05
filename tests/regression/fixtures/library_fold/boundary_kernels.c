typedef __SIZE_TYPE__ size_t;
#define NI __attribute__((noinline))
#define EQUALITY(N) NI int eq_##N(const void *p, const void *q) { return __builtin_memcmp(p,q,N) == 0; }
EQUALITY(2)
EQUALITY(3)
EQUALITY(7)
EQUALITY(8)
EQUALITY(9)
EQUALITY(15)
EQUALITY(16)
NI int empty_length_at_end(const char *p) { return __builtin_strlen(p) == 0; }
NI int search_one_at_end(char *p, int c) { return __builtin_memchr(p,c,1) == p; }
#define COPY(NAME,BODY) NI long NAME(char *p,const char *q,int c) { (void)q;(void)c; BODY }
COPY(copy_string, return __builtin_strcpy(p,"abc")-p;)
COPY(copy_string_end, return __builtin_stpcpy(p,"abc")-p;)
COPY(copy_padded, return __builtin_strncpy(p,"abc",16)-p;)
COPY(copy_padded_end, return __builtin_stpncpy(p,"abc",16)-p;)
COPY(copy_memory_end, return (char*)__builtin_mempcpy(p,q,16)-p;)
COPY(format_literal, return __builtin_sprintf(p,"hello");)
COPY(format_bounded, return __builtin_snprintf(p,4,"hello");)
COPY(format_character, return __builtin_sprintf(p,"%c",c);)
COPY(format_character_one, return __builtin_snprintf(p,1,"%c",c);)
COPY(format_zero, return __builtin_snprintf(p,0,"hello");)
