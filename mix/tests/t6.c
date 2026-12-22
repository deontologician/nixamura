#include <stdio.h>
int main(int c, char **v) {
  int n = 0, ch;
  while ((ch = getchar()) != EOF) n += ch == v[1][0];
  printf("%d of %s\n", n, v[1]);
  return 0;
}
