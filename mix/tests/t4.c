#include <stdio.h>
#include <stdlib.h>
int main(int c, char **v) { printf("%s %d\n", v[1], atoi(v[2]) * 2); return 0; }
