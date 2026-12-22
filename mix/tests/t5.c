#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int main(int c, char **v) {
  const char *x = getenv("X");
  for (int i = 1; i < c; i++) {
    char *d = strdup(v[i]);
    for (char *p = d; *p; p++) if (x && *p == x[0]) *p = '_';
    printf("%d:%s\n", i, d);
    free(d);
  }
  return x ? 1 : 0;
}
