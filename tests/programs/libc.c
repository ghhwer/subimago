// As much of a C library as the self-checking programs need.
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>

void exit(int) __attribute__((noreturn));
static volatile uint8_t *const uart = (uint8_t *)0x09000000;

int putchar(int c) { *uart = c; return c; }
int puts(const char *s) { while (*s) putchar(*s++); putchar('\n'); return 0; }
void abort(void) { puts("abort"); exit(1); }
void __stack_chk_fail(void) { abort(); }

static void hex(unsigned long v) { for (int i = 60; i >= 0; i -= 4) putchar("0123456789abcdef"[v >> i & 15]); }
void report_fault(unsigned long esr, unsigned long elr, unsigned long far) {
  puts("fault: esr, elr, far"); hex(esr); putchar(' '); hex(elr); putchar(' '); hex(far); putchar('\n');
}

void *memcpy(void *d, const void *s, size_t n) { char *a = d; const char *b = s; while (n--) *a++ = *b++; return d; }
void *mempcpy(void *d, const void *s, size_t n) { return (char *)memcpy(d, s, n) + n; }
void *memmove(void *d, const void *s, size_t n) {
  char *a = d; const char *b = s;
  if (a < b) while (n--) *a++ = *b++; else while (n--) a[n] = b[n];
  return d;
}
void *memset(void *d, int c, size_t n) { char *a = d; while (n--) *a++ = c; return d; }
int memcmp(const void *x, const void *y, size_t n) {
  const unsigned char *a = x, *b = y;
  for (; n--; a++, b++) if (*a != *b) return *a - *b;
  return 0;
}
void *memchr(const void *x, int c, size_t n) { const unsigned char *a = x; for (; n--; a++) if (*a == (unsigned char)c) return (void *)a; return 0; }
size_t strlen(const char *s) { size_t n = 0; while (s[n]) n++; return n; }
size_t strnlen(const char *s, size_t m) { size_t n = 0; while (n < m && s[n]) n++; return n; }
char *strcpy(char *d, const char *s) { char *r = d; while ((*d++ = *s++)); return r; }
char *stpcpy(char *d, const char *s) { while ((*d = *s++)) d++; return d; }
char *strncpy(char *d, const char *s, size_t n) { size_t i = 0; for (; i < n && s[i]; i++) d[i] = s[i]; for (; i < n; i++) d[i] = 0; return d; }
char *strcat(char *d, const char *s) { strcpy(d + strlen(d), s); return d; }
char *strncat(char *d, const char *s, size_t n) { char *e = d + strlen(d); while (n-- && *s) *e++ = *s++; *e = 0; return d; }
int strcmp(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *(unsigned char *)a - *(unsigned char *)b; }
int strncmp(const char *a, const char *b, size_t n) { while (n && *a && *a == *b) a++, b++, n--; return n ? *(unsigned char *)a - *(unsigned char *)b : 0; }
char *strchr(const char *s, int c) { for (;; s++) { if (*s == (char)c) return (char *)s; if (!*s) return 0; } }
char *strrchr(const char *s, int c) { char *r = 0; for (;; s++) { if (*s == (char)c) r = (char *)s; if (!*s) return r; } }
size_t strspn(const char *s, const char *a) { size_t n = 0; while (s[n] && strchr(a, s[n])) n++; return n; }
size_t strcspn(const char *s, const char *a) { size_t n = 0; while (s[n] && !strchr(a, s[n])) n++; return n; }
char *strpbrk(const char *s, const char *a) { s += strcspn(s, a); return *s ? (char *)s : 0; }
char *strstr(const char *s, const char *a) { size_t n = strlen(a); for (;; s++) { if (!strncmp(s, a, n)) return (char *)s; if (!*s) return 0; } }
int abs(int x) { return x < 0 ? -x : x; }
long labs(long x) { return x < 0 ? -x : x; }
long strtol(const char *s, char **e, int b) { long v = 0; int n = *s == '-'; if (n) s++; if (!b) b = 10; while (*s >= '0' && *s < '0' + b) v = v * b + *s++ - '0'; if (e) *e = (char *)s; return n ? -v : v; }
int atoi(const char *s) { return strtol(s, 0, 10); }

extern char heap_start[];
static char *brk_ = 0;
void *malloc(size_t n) {
  if (!brk_) brk_ = heap_start;
  size_t *p = (size_t *)brk_;
  char *end = brk_ + 16 + ((n + 15) & -16);
  if (n > 0x800000 || end > (char *)0x40c00000) return 0;
  brk_ = end; *p = n; return p + 2;
}
void free(void *p) {}
void *calloc(size_t a, size_t b) { void *p = malloc(a * b); return p ? memset(p, 0, a * b) : 0; }
void *realloc(void *p, size_t n) { void *q = malloc(n); if (p && q) { size_t o = ((size_t *)p)[-2]; memcpy(q, p, o < n ? o : n); } return q; }

// %d %u %x %c %s %p %f (roughly), with widths, l, h, z.
static int format(char *out, size_t max, const char *f, va_list ap) {
  size_t n = 0;
#define PUT(c) do { char c_ = (c); if (!out) putchar(c_); else if (n + 1 < max) out[n] = c_; n++; } while (0)
  for (; *f; f++) {
    if (*f != '%') { PUT(*f); continue; }
    char pad = ' '; int width = 0, prec = -1, l = 0, left = 0, plus = 0, alt = 0;
    for (f++; ; f++) { if (*f == '0') pad = '0'; else if (*f == '-') left = 1; else if (*f == '+') plus = 1; else if (*f == '#') alt = 1; else if (*f != ' ') break; }
    if (*f == '*') { width = va_arg(ap, int); f++; } else while (*f >= '0' && *f <= '9') width = width * 10 + *f++ - '0';
    if (*f == '.') { f++; prec = 0; if (*f == '*') { prec = va_arg(ap, int); f++; } else while (*f >= '0' && *f <= '9') prec = prec * 10 + *f++ - '0'; }
    for (; *f == 'l' || *f == 'h' || *f == 'z' || *f == 'j' || *f == 't'; f++) l += *f == 'h' ? -1 : *f == 'l' ? 1 : 2;
    char b[80]; int k = 0; const char *s = b; int len;
    if (*f == 'c') { b[0] = va_arg(ap, int); s = b; len = 1; }
    else if (*f == 's') { s = va_arg(ap, char *); if (!s) s = "(null)"; len = prec >= 0 ? strnlen(s, prec) : strlen(s); }
    else if (*f == '%') { b[0] = '%'; len = 1; }
    else if (*f == 'f' || *f == 'g' || *f == 'e') {
      double d = va_arg(ap, double); char t[80]; if (prec < 0) prec = 6;
      if (d < 0) { b[k++] = '-'; d = -d; }
      double r = 0.5; for (int i = 0; i < prec; i++) r /= 10; d += r;
      unsigned long w = d; int m = 0; d -= w; do t[m++] = '0' + w % 10; while (w /= 10); while (m) b[k++] = t[--m];
      if (prec) { b[k++] = '.'; while (prec-- && k < 78) { d *= 10; b[k++] = '0' + (int)d; d -= (int)d; } }
      if (*f == 'g') { while (k && b[k - 1] == '0' && prec) k--; char *q = b; int m2 = 0; for (int i = 0; i < k; i++) if (q[i] == '.') m2 = 1; if (m2) { while (b[k - 1] == '0') k--; if (b[k - 1] == '.') k--; } }
      len = k;
    } else {
      unsigned long v; int neg = 0, base = *f == 'x' || *f == 'X' || *f == 'p' ? 16 : *f == 'o' ? 8 : 10;
      if (*f == 'p') { l = 1; alt = 1; }
      if (*f == 'd' || *f == 'i') { long x = l > 0 ? va_arg(ap, long) : l == 0 ? va_arg(ap, int) : l == -1 ? (short)va_arg(ap, int) : (signed char)va_arg(ap, int); neg = x < 0; v = neg ? -x : x; }
      else v = l > 0 ? va_arg(ap, unsigned long) : l == 0 ? va_arg(ap, unsigned) : l == -1 ? (unsigned short)va_arg(ap, int) : (unsigned char)va_arg(ap, int);
      unsigned long v0 = v; char t[40]; int m = 0; do t[m++] = (*f == 'X' ? "0123456789ABCDEF" : "0123456789abcdef")[v % base]; while (v /= base);
      while (m < prec) t[m++] = '0';
      if (alt && base == 8 && v0) t[m++] = '0';
      if (alt && base == 16 && (v0 || *f == 'p')) { t[m++] = 'x'; t[m++] = '0'; }
      if (neg) b[k++] = '-'; else if (plus) b[k++] = '+';
      if (pad == '0' && !left && prec < 0) while (m + k < width) t[m++] = '0';
      while (m) b[k++] = t[--m];
      len = k;
    }
    if (!left) for (int i = len; i < width; i++) PUT(' ');
    for (int i = 0; i < len; i++) PUT(s[i]);
    if (left) for (int i = len; i < width; i++) PUT(' ');
  }
  if (out && max) out[n < max ? n : max - 1] = 0;
  return n;
}
int vprintf(const char *f, va_list ap) { return format(0, 0, f, ap); }
int printf(const char *f, ...) { va_list ap; va_start(ap, f); int n = format(0, 0, f, ap); va_end(ap); return n; }
int vsnprintf(char *o, size_t m, const char *f, va_list ap) { return format(o, m, f, ap); }
int snprintf(char *o, size_t m, const char *f, ...) { va_list ap; va_start(ap, f); int n = format(o, m, f, ap); va_end(ap); return n; }
int vsprintf(char *o, const char *f, va_list ap) { return format(o, 1 << 30, f, ap); }
int sprintf(char *o, const char *f, ...) { va_list ap; va_start(ap, f); int n = format(o, 1 << 30, f, ap); va_end(ap); return n; }
int *__errno_location(void) { static int e; return &e; }
void *stdout, *stderr;
int fflush(void *f) { return 0; }
int fprintf(void *f, const char *t, ...) { va_list ap; va_start(ap, t); int n = format(0, 0, t, ap); va_end(ap); return n; }
double fabs(double x) { return __builtin_fabs(x); }
float fabsf(float x) { return __builtin_fabsf(x); }
double sqrt(double x) { __asm__("fsqrt %d0, %d0" : "+w"(x)); return x; }
double copysign(double x, double y) { return __builtin_copysign(x, y); }
void __assert_fail(const char *a, const char *f, unsigned l, const char *g) { puts(a); exit(1); }
