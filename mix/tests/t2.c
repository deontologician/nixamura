#include <string.h>
#include <unistd.h>
int main(int c, char **v) { write(1, v[1], strlen(v[1])); write(1, "\n", 1); return 0; }
