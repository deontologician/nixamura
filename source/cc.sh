# The compiler every compile of the set goes through. The wrapper before
# this text sets `real` (clang or clang++), `llvm` and `coreutils` (the
# directories of their tools). PATH is left alone: the compiler driver
# finds its own tools through it.
#
# The compiler runs as asked. Afterwards, an object that was compiled with
# debug information has that information taken out of its bitcode section
# and left in its machine code. The package's own strip step removes it
# from machine code and knows nothing of the bitcode, where its file names
# would make an installed archive refer to the headers and the compiler it
# was built with.
"$real" "$@" || exit $?

args=("$@")
if [ $# -eq 1 ] && [ "${1:0:1}" = "@" ] && [ -f "${1:1}" ]; then
  # The wrapper's response file: one shell-quoted argument a line.
  args=()
  while IFS= read -r line; do
    eval "args+=($line)"
  done < "${1:1}"
fi

compile= debug= out= sources=()
n=${#args[@]}
for ((i = 0; i < n; i++)); do
  a=${args[i]}
  case "$a" in
    -c) compile=1 ;;
    -E | -S | -M | -MM | -fsyntax-only | --version | -emit-llvm) exit 0 ;;
    -g0) debug= ;;
    -g | -g[1-3] | -ggdb* | -gdwarf* | -gline-tables-only | -gmlt | -gsplit-dwarf*) debug=1 ;;
    -o) i=$((i + 1)); out=${args[i]} ;;
    -o*) out=${a:2} ;;
    *.c | *.cc | *.cpp | *.cxx | *.C | *.c++ | *.m | *.mm | *.i | *.ii) sources+=("$a") ;;
  esac
done
[ -n "$compile" ] && [ -n "$debug" ] || exit 0

outs=()
if [ -n "$out" ]; then
  outs=("$out")
else
  for s in "${sources[@]}"; do
    b=${s##*/}
    outs+=("${b%.*}.o")
  done
fi
for o in "${outs[@]}"; do
  [ -f "$o" ] || continue
  t=$("$coreutils/mktemp" "${TMPDIR:-/tmp}/nxm-cc.XXXXXX") || exit 0
  if "$llvm/llvm-objcopy" --dump-section ".llvm.lto=$t" "$o" 2> /dev/null && [ -s "$t" ] \
    && "$llvm/opt" --strip-debug "$t" -o "$t.s" 2> /dev/null; then
    "$llvm/llvm-objcopy" --update-section ".llvm.lto=$t.s" "$o" 2> /dev/null
  fi
  "$coreutils/rm" -f "$t" "$t.s"
done
exit 0
