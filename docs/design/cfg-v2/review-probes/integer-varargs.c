/* Only integer variadic arguments. The return values keep the calls observable. */
extern long capture(int, ...);
typedef long (*Variadic)(int, ...);

long tail(long x) {
    return capture(1, x);
}

long direct(long x) {
    return 1 + capture(1, x);
}

long indirect(Variadic f, long x) {
    return 1 + f(1, x);
}
