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
#
# Both without debug information, which names the store paths of headers:
# the sections must not give the file references it would not otherwise
# have.
#
# The second link never fails the build. A file without these sections is
# one the projection takes as machine code only.
set -u

# Whether a library of that name is somewhere this link looks.
have() {
  local previous= arg dir
  for arg in "${all[@]}"; do
    dir=
    case "$previous" in -L | --library-path) dir=$arg ;; esac
    case "$arg" in -L?*) dir=${arg#-L} ;; --library-path=*) dir=${arg#--library-path=} ;; esac
    previous=$arg
    [ -n "$dir" ] || continue
    [ -e "$dir/lib$1.so" ] || [ -e "$dir/lib$1.a" ] || continue
    return 0
  done
  return 1
}

all=("$@")
args=()
# The format that input files are read in, as -b and --format set it.
format=default
previous=
for arg in "$@"; do
  case "$previous" in -b | --format) format=$arg ;; esac
  case "$arg" in --format=*) format=${arg#--format=} ;; esac
  previous=$arg
  # A link that embeds a file as data (--format=binary) names it and
  # nothing else, but the compiler driver of this set adds -lunwind to
  # every link it runs, after the package's own arguments, and the linker
  # would embed that library as data too. A library asked for by name is
  # never data: it is read in the default format.
  case "$format:$arg" in
    binary:-l?*) args+=(--format=default "$arg" --format=binary); continue ;;
  esac
  case "$arg" in
    # The first link is the ordinary one.
    --fat-lto-objects | -plugin-opt=* | --plugin-opt=* | --lto-*) ;;
    # Build systems written for GCC name its runtime libraries. This set
    # has LLVM's: the C++ library is libc++, and what GCC keeps in
    # libatomic the compiler emits inline or takes from compiler-rt. A
    # name the link cannot find is taken as that; a link that needs
    # something those do not have still fails, on the symbol.
    -lstdc++) if have stdc++; then args+=("$arg"); else args+=(-lc++); fi ;;
    -latomic) if have atomic; then args+=("$arg"); fi ;;
    *) args+=("$arg") ;;
  esac
done
# GNU ld accepts a version script that names a symbol the link does not
# define; lld does not unless told to, and packages are written for the
# former (nixpkgs adds the flag to them one at a time).
"$lld" --undefined-version "${args[@]}" || exit $?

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

# The C start files are left out: they are the dynamic loader's side of
# starting a program, which the projection replaces. Without them nothing
# refers to main, so it is named as the entry point to keep it.
second=()
skip=
shared=
for arg in "${args[@]}"; do
  if [ -n "$skip" ]; then skip=; continue; fi
  case "$arg" in
    -o | -e | --entry) skip=1 ;;
    -Map | --Map | --dependency-file | --print-map) skip=1 ;;
    -Map=* | --Map=* | --dependency-file=* | -M | --entry=*) ;;
    */Scrt1.o | */crt1.o | */rcrt1.o | */crti.o | */crtn.o | */clang_rt.crtbegin*.o | */clang_rt.crtend*.o) ;;
    */crtbegin*.o | */crtend*.o) ;;
    -shared | --shared) shared=1; second+=("$arg") ;;
    *) second+=("$arg") ;;
  esac
done
[ -n "$shared" ] || second+=(-e main)
"$lld" --undefined-version "${second[@]}" --fat-lto-objects --lto-emit-llvm --trace -o "$work/module.bc" \
  > "$work/trace" 2> "$work/log" || exit 0
[ -s "$work/module.bc" ] || exit 0
opt --strip-debug "$work/module.bc" -o "$work/module.stripped.bc" 2>> "$work/log" || exit 0

# What had no bitcode: relocatable ELF objects without a .llvm.lto section.
n=0
natives=()
incomplete=
while IFS= read -r input; do
  # compiler-rt's helper routines are the toolchain's, like the start files:
  # the projection brings its own copy, with bitcode.
  case "$input" in */libclang_rt.builtins*) continue ;; esac
  case "$input" in
    *'('*')')
      archive=${input%%(*}
      member=${input##*(}; member=${member%)}
      # libtool names its convenience archives relative to the build
      # directory.
      case "$archive" in /*) ;; *) archive=$PWD/$archive ;; esac
      n=$((n + 1))
      mkdir "$work/m$n"
      if (cd "$work/m$n" && llvm-ar x "$archive" "$member" 2> /dev/null) && [ -f "$work/m$n/$member" ]; then
        object=$work/m$n/$member
      elif [ -f "$(dirname "$archive")/$member" ]; then
        # A thin archive holds only the path of its member.
        object=$(dirname "$archive")/$member
      elif [ -f "$member" ]; then
        object=$member
      else
        echo "cannot read $input" >> "$work/log"
        incomplete=1
        continue
      fi
      ;;
    *) object=$input ;;
  esac
  [ -f "$object" ] || { incomplete=1; continue; }
  # ET_REL only: shared libraries are in the trace as well.
  [ "$(od -An -tu2 -j16 -N2 "$object" 2> /dev/null | tr -d ' ')" = 1 ] || continue
  if llvm-readelf -S "$object" 2> /dev/null | grep -q ' \.llvm\.lto '; then continue; fi
  natives+=("$object")
done < "$work/trace"

# Bitcode without the machine code that goes with it would be a library
# with holes in it. If any input could not be read, the file gets neither
# section and is one the projection reports as having no bitcode.
[ -z "$incomplete" ] || exit 0
sections=(--add-section ".nxm_bitcode=$work/module.stripped.bc")
if [ "${#natives[@]}" -gt 0 ]; then
  "$lld" -r -o "$work/native.o" "${natives[@]}" 2>> "$work/log" || exit 0
  # lld keeps debug sections in a relocatable link whatever it is told,
  # and they name the compiler's own directories: a reference that would
  # bring the toolchain into every closure this file is in.
  llvm-objcopy --strip-debug "$work/native.o" 2>> "$work/log" || exit 0
  sections+=(--add-section ".nxm_native=$work/native.o")
fi
llvm-objcopy "${sections[@]}" "$out" "$work/out" 2>> "$work/log" && cat "$work/out" > "$out"
exit 0
