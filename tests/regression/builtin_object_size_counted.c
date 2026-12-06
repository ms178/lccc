/* GNU counted-by contracts: offset composition, signed counts, branch-local
 * metadata reads and unevaluated suppliers. Freestanding, no allocator. */
typedef __SIZE_TYPE__ size_t;
#define UNKNOWN ((size_t)-1)
#define Q(p, k) __builtin_dynamic_object_size((p), (k))
#define REQUIRE(c, n) do { if (!(c)) return (n); } while (0)
#ifndef TEST_PRECISE_EXTENTS
#define TEST_PRECISE_EXTENTS 0
#endif
struct packet { size_t count; unsigned char data[] __attribute__((counted_by(count))); };
struct words { long long count; unsigned int data[] __attribute__((counted_by(count))); };
static struct packet sample = {12, {1,2,3,4,5,6,7,8,9,10,11,12}};
static struct words word_sample = {5, {11,22,33,44,55}};
static unsigned calls;
static volatile int runtime_choice;

__attribute__((noinline)) struct packet *supplier(void) { ++calls; return &sample; }

__attribute__((noinline)) int counted(struct packet *p, struct words *w, size_t index) {
    REQUIRE(Q(p->data, 0) == p->count, 1);
    /* GCC may leave the pointer-to-incomplete-array form unknown even when
     * its array decay uses counted_by. The candidate proves both directly. */
    size_t whole = Q(&p->data, 0);
    REQUIRE(whole == p->count || (!TEST_PRECISE_EXTENTS && whole == UNKNOWN), 5);
    REQUIRE(Q(p->data+index, 0) == (index <= p->count ? p->count-index : 0), 2);
    REQUIRE(Q(&p->data[index], 1) == (index <= p->count ? p->count-index : 0), 3);
    REQUIRE(Q(w->data+index, 0) == (index <= (size_t)w->count ?
            ((size_t)w->count-index)*sizeof(unsigned int) : 0), 4);
    return 0;
}

__attribute__((noinline)) int conditional_count(int condition, struct packet *p, const size_t *index) {
    unsigned char a[24] = {0};
    REQUIRE(Q(condition ? a : p->data, 0) == (condition ? 24 : p->count), 10);
    REQUIRE(Q(condition ? a : p->data+*index, 0) ==
            (condition ? 24 : (*index <= p->count ? p->count-*index : 0)), 11);
    return 0;
}

__attribute__((noinline)) int constant_prefix(long index) {
    size_t count = sample.count;
    long forward = 8 + index, backward = 8 - index;
    REQUIRE(Q((sample.data+8)+index, 0) ==
            (forward < 0 || (size_t)forward > count ? 0 : count-(size_t)forward), 30);
    REQUIRE(Q((sample.data+8)-index, 0) ==
            (backward < 0 || (size_t)backward > count ? 0 : count-(size_t)backward), 31);
    return 0;
}

__attribute__((noinline)) int volatile_count(volatile struct packet *p) {
    REQUIRE(Q((const void *)p->data, 0) == p->count, 12);
    return 0;
}

int main(void) {
    int result = 0;
    size_t index = 3;
    REQUIRE(Q(supplier()->data, 0) == UNKNOWN && calls == 0, 20);
    REQUIRE(Q(supplier()->data+1, 0) == UNKNOWN && calls == 0, 21);
#if TEST_PRECISE_EXTENTS || defined(__OPTIMIZE__)
    for (size_t i=0; i<20; ++i) {
        result = counted(&sample, &word_sample, i);
        if (result) return result;
    }
    result = conditional_count(!runtime_choice, (struct packet *)0, (const size_t *)0);
    if (result) return result;
    result = conditional_count(runtime_choice, &sample, &index);
    if (result) return result;
    result = volatile_count(&sample);
    if (result) return result;
    sample.count = 3;
    for (long i=-16; i<16; ++i) {
        result = constant_prefix(i);
        if (result) return result;
    }
    word_sample.count = -4294967295LL;
    REQUIRE(Q(word_sample.data, 0) == 0, 22);
#endif
    (void)result;
    (void)index;
    (void)&word_sample;
    (void)runtime_choice;
    REQUIRE(calls == 0, 23);
    return 0;
}
