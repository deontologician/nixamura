# The linker of the source-form package set (source/default.nix puts a
# shebang, PATH and `lld=` in front of this).
#
# Packages in that set are compiled exactly as nixpkgs compiles them, with
# one addition: every object also carries its LLVM bitcode (clang's fat LTO
# objects). This script first does the link that was asked for, from the
# machine code, so the package gets the files it expects. Then, for an
# executable or a shared library, it links the same inputs a second time
# from their bitcode and stores the result in the file just made:
#
#   .nxm_bitcode  one LLVM module: everything in this link that had bitcode
#   .nxm_native   one relocatable object: everything that did not
#                 (hand-written assembly, objects from other compilers)
#   .nxm_inputs   what the second link loaded, for the record
#
# The second link never fails the build. A file without these sections is
# one the projection takes as machine code only.
set -u

args=()
for arg in "$@"; do
  case "$arg" in
    # The first link is the ordinary one.
    --fat-lto-objects | -plugin-opt=* | --plugin-opt=* | --lto-*) ;;
    *) args+=("$arg") ;;
  esac
done
"$lld" "${args[@]}" || exit $?

out=a.out
kind=exe
previous=
for arg in "${args[@]}"; do
  case "$previous" in -o) out=$arg ;; esac
  case "$arg" in
    -r | --relocatable) kind=none ;;
    --version | -v | --help) kind=none ;;
  esac
  previous=$arg
done
[ "$kind" != none ] && [ -f "$out" ] && [ ! -L "$out" ] || exit 0

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

second=()
skip=
for arg in "${args[@]}"; do
  if [ -n "$skip" ]; then skip=; continue; fi
  case "$arg" in
    -o) skip=1 ;;
    -Map | --Map | --dependency-file | --print-map) skip=1 ;;
    -Map=* | --Map=* | --dependency-file=* | -M) ;;
    *) second+=("$arg") ;;
  esac
done
"$lld" "${second[@]}" --fat-lto-objects --lto-emit-llvm --trace -o "$work/module.bc" \
  > "$work/trace" 2> "$work/log" || exit 0
[ -s "$work/module.bc" ] || exit 0

# What had no bitcode: relocatable ELF objects without a .llvm.lto section.
n=0
natives=()
while IFS= read -r input; do
  case "$input" in
    *'('*')')
      archive=${input%%(*}
      member=${input##*(}; member=${member%)}
      n=$((n + 1))
      mkdir "$work/m$n"
      (cd "$work/m$n" && llvm-ar x "$archive" "$member" 2> /dev/null) || continue
      object=$work/m$n/$member
      ;;
    *) object=$input ;;
  esac
  [ -f "$object" ] || continue
  # ET_REL only: shared libraries are in the trace as well.
  [ "$(od -An -tu2 -j16 -N2 "$object" 2> /dev/null | tr -d ' ')" = 1 ] || continue
  if llvm-readelf -S "$object" 2> /dev/null | grep -q ' \.llvm\.lto '; then continue; fi
  natives+=("$object")
done < "$work/trace"

sections=(--add-section ".nxm_bitcode=$work/module.bc" --add-section ".nxm_inputs=$work/trace")
if [ "${#natives[@]}" -gt 0 ] && "$lld" -r -o "$work/native.o" "${natives[@]}" 2>> "$work/log"; then
  sections+=(--add-section ".nxm_native=$work/native.o")
fi
llvm-objcopy "${sections[@]}" "$out" "$work/out" 2>> "$work/log" && cat "$work/out" > "$out"
exit 0
