// For 0..=12 bytes try every mismatch position and eight starting alignments.
// A span ending at the unreadable page detects reads beyond its final byte.
#define _GNU_SOURCE
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

extern int equal(const uint8_t *, const uint8_t *, size_t, size_t);
extern int ordered(const uint8_t *, const uint8_t *, size_t, size_t);

static uint8_t *page(size_t size) {
    uint8_t *p = mmap(NULL, 3 * size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    assert(mprotect(p + size, size, PROT_READ | PROT_WRITE) == 0);
    return p + size;
}

int main(void) {
    size_t pg = (size_t)sysconf(_SC_PAGESIZE);
    uint8_t *p = page(pg), *q = page(pg);
    unsigned cases = 0;
    for (size_t n = 0; n <= 12; n++)
    for (size_t left = 0; left <= 8; left++)
    for (size_t right = 0; right <= 8; right++) {
        uint8_t *a = p + (left == 8 ? pg - n : left);
        uint8_t *b = q + (right == 8 ? pg - n : right);
        for (size_t pos = 0; pos <= n; pos++)
        for (int sign = -1; sign <= 1; sign += 2) {
            memset(a, 128, n);
            memset(b, 128, n);
            if (pos < n) b[pos] += sign;
            for (size_t k = 0; k <= 10; k++) {
                assert(equal(a, b, n, k) == (k == n ? pos == n : 3));
                assert(ordered(a, b, n, k) == (k != n ? 3 : pos == n ? 0 : -sign));
                cases++;
            }
        }
    }
    printf("%u verified pairs\n", cases);
}
