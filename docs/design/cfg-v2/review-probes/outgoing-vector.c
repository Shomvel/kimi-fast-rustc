/* Cross-call SysV x86-64 ABI: a ninth vector goes on the stack. */
typedef float V __attribute__((vector_size(VECTOR_BYTES)));
extern V g;
extern void sink(V, V, V, V, V, V, V, V, V);

/* No local variable or address-taken object can require stack realignment. */
void wrapper(void) {
    sink(g, g, g, g, g, g, g, g, g);
}
