#include <stdint.h>
#include <stdio.h>
#include <inttypes.h>
#include <stddef.h>

// This no_std staticlib and harness abort on panic and never unwind.
void rust_eh_personality(void) {}

extern uint64_t exercise(size_t, size_t, size_t, uint32_t);
int main(void) {
    uint32_t slots[] = {3,7}, aliases[] = {0,1,0}, salts[] = {19,23,43};
    uint32_t words[3][4] = {{3,11,17,41},{2,7,37,31},{5,13,29,47}};
    uint64_t hash = UINT64_C(14695981039346656037);
    for (unsigned i = 0; i < 9216; i++) {
        size_t x = i % 3, y = i / 3 % 3, w = i / 9 % 4;
        uint32_t old = slots[aliases[x]];
        slots[aliases[y]] = old * 3u + i + words[x][w];
        uint64_t want = ((uint64_t)slots[aliases[x]] << 32) | (uint32_t)(old + salts[x]);
        uint64_t got = exercise(x, y, w, i);
        if (got != want) {
            fprintf(stderr,"step=%u x=%zu y=%zu w=%zu got=%" PRIx64 " expected=%" PRIx64 "\n",
                    i,x,y,w,got,want);
            return 1;
        }
        hash = (hash ^ got) * UINT64_C(1099511628211);
    }
    printf("9216 cases, checksum=%016" PRIx64 "\n",hash);
    return 0;
}
