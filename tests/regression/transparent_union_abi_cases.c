/* Cross-compiler ABI for GCC `transparent_union` parameters whose FIRST member
 * is an aggregate. The parameter is passed exactly as that member (GCC 16.2
 * and the psABI practice), so the eightbyte classes come from the member, not
 * from a merge of every member: `union { struct { float a, b; } s; void *p; }`
 * is one SSE eightbyte, while the merged union would be INTEGER.
 *
 * Built as one program by the runner (both halves, one compiler, checked
 * against GCC). check_transparent_union_abi.sh builds it twice, with
 * -DCALLER_ONLY (the calls, plus main) and -DCALLEE_ONLY (the definitions),
 * and links each half against the other compiler's half, so a caller and a
 * callee that disagree on the class fail the value check. main returns 0 only
 * when every call returned the expected value.
 */
struct SF {
    float a, b;
};
struct F3 {
    float a, b, c;
};
struct II {
    int a, b;
};

/* First member fills the union (8 bytes), so GCC keeps the attribute. */
typedef union {
    struct SF s;
    void *p;
} __attribute__((transparent_union)) TU_SF;

typedef union {
    struct F3 s;
    float v[3];
} __attribute__((transparent_union)) TU_F3;

typedef union {
    struct II s;
    void *p;
} __attribute__((transparent_union)) TU_II;

/* 12-byte first member in a 16-byte union with a pointer. Measured on GCC 16.2:
 * no warning, and the union is passed as its first member (SSE). */
typedef union {
    struct F3 s;
    void *p;
} __attribute__((transparent_union)) TU_F3_ORDINARY;

#ifndef CALLER_ONLY
/* Anonymous spelling in the definition, typedef spelling below: both must
 * agree with the caller's view of the same parameter. */
float tu_sf_anon(union { struct SF s; void *p; } __attribute__((transparent_union)) u) {
    return u.s.a * 10.0f + u.s.b;
}
float tu_sf_td(TU_SF u) {
    return u.s.a * 10.0f + u.s.b;
}
float tu_f3(TU_F3 u) {
    return u.s.a * 100.0f + u.s.b * 10.0f + u.s.c;
}
int tu_ii(TU_II u) {
    return u.s.a * 2 + u.s.b;
}
float tu_ordinary(TU_F3_ORDINARY u) {
    return u.s.a * 100.0f + u.s.b * 10.0f + u.s.c;
}
#endif

#ifdef CALLER_ONLY
/* Prototypes only: in a standalone build the definitions above declare them,
 * and a second, differently-spelled anonymous union would conflict. */
float tu_sf_anon(union { struct SF s; void *p; } __attribute__((transparent_union)) u);
float tu_sf_td(TU_SF u);
float tu_f3(TU_F3 u);
int tu_ii(TU_II u);
float tu_ordinary(TU_F3_ORDINARY u);
#endif

#ifndef CALLEE_ONLY
int main(void) {
    struct SF v = {1.25f, -4.5f};     /* 1.25 * 10 - 4.5 = 8 */
    struct F3 w = {1.0f, 2.0f, 3.0f}; /* 100 + 20 + 3 = 123 */
    struct II k = {7, -9};            /* 14 - 9 = 5 */
    TU_SF uv;
    int bad = 0;

    uv.s = v;
    bad |= tu_sf_anon(v) != 8.0f;
    bad |= tu_sf_td(v) != 8.0f;
    bad |= tu_sf_td(uv) != 8.0f;     /* a union-typed argument */
    bad |= tu_f3(w) != 123.0f;
    bad |= tu_ii(k) != 5;
    {
        TU_F3_ORDINARY o;
        o.s = w;
        bad |= tu_ordinary(o) != 123.0f;
    }
    return bad != 0;
}
#endif
