# The routines that generated code calls by name.
#
#   runtime.sh <out.a>
#
# Environment: MUSL (the C library's package), BUILTINS (compiler-rt's
# builtins archive, machine code), TARGET. On PATH: the LLVM tools and clang.
#
# A program's module is complete before code is generated for it, but code
# generation adds calls of its own: floor() for an llvm.floor it cannot do
# in an instruction, __udivti3 for a 128-bit division. Those calls go to the
# plain C names, and by then every program's own copy has another name. So
# the image has one copy of exactly these routines, as machine code, shared
# by all programs: the C library's math functions with what they call, and
# compiler-rt's helpers. They keep no state, which is what makes sharing
# them sound. The kernel's final link searches this archive last.
set -euo pipefail

out=$1
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

names="modf ceil floor trunc rint nearbyint round log log2 log10 log1p exp exp2 exp10 expm1 pow
sin cos tan asin acos atan atan2 sinh cosh tanh fma fmod ldexp frexp scalbn fmin fmax
lround llround lrint llrint sqrt cbrt copysign fabs hypot remainder sincos"

mkdir "$work/objects"
(cd "$work/objects" && llvm-ar x "$MUSL/lib/libc.a")
# symbol -> member, for every global the library defines.
llvm-nm -A --defined-only --extern-only "$work"/objects/* 2> /dev/null \
  | awk '{ n = split($1, part, ":"); print $NF, part[n - 1] }' | sort -u > "$work/defines"

: > "$work/want"
for name in $names; do
  for suffix in "" f l; do echo "$name$suffix"; done
done >> "$work/want"
: > "$work/members"
while :; do
  sort -u "$work/want" | join - "$work/defines" | awk '{ print $2 }' | sort -u > "$work/next"
  if cmp -s "$work/next" "$work/members"; then break; fi
  cp "$work/next" "$work/members"
  while IFS= read -r member; do
    llvm-nm --undefined-only "$member" | awk '{ print $NF }'
  done < "$work/members" >> "$work/want"
done
count=$(wc -l < "$work/members")
# The math library is a few hundred small files that call each other. A
# closure much larger than that has reached something that is not math.
[ "$count" -le 400 ] || { echo "runtime: $count members: the closure left the math library" >&2; exit 1; }
if grep -l 'syscall' $(cat "$work/members") > /dev/null 2>&1; then
  echo "runtime: a member makes system calls: $(grep -l 'syscall' $(cat "$work/members") | tr '\n' ' ')" >&2
  exit 1
fi

mkdir "$work/rt"
(cd "$work/rt" && llvm-ar x "$BUILTINS")
# compiler-rt's helpers are compiled with stack protectors, as nixpkgs
# compiles everything. The check itself works where they run (it reads the
# calling program's thread block); what a failed check calls is by then a
# name of each program's own, so the archive has its own: stop at once.
printf 'void __stack_chk_fail(void) { __builtin_trap(); }\n' \
  | clang --target="$TARGET" -O2 -ffreestanding -fno-stack-protector -x c -c - -o "$work/rt/nxm-stack-chk-fail.o"
rm -f "$out"
llvm-ar rcs "$out" $(cat "$work/members") "$work"/rt/*
echo "runtime: $count C library members, $(ls "$work/rt" | wc -l) compiler-rt members"
