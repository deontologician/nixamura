# Project one program of the source-form package set onto the kernel link.
#
#   project.sh <executable> <out directory>
#
# Environment: MUSL (the C library's package, for lib/libc.a), BUILTINS
# (compiler-rt's builtins archive, built with bitcode), START
# (userland/start.c), TARGET.
# On PATH: clang, the LLVM tools, ld.lld, nixamura.
#
# The executable is one a stock package build produced; source/ld.sh left
# in it the bitcode of its link (.nxm_bitcode) and the objects that had none
# (.nxm_native). What a dynamic loader would do when the program starts is
# done here instead: the program, the shared libraries it names and the C
# library become one LLVM module with one visible symbol, plus one native
# object, both with every name made unique to this program. Out come
#
#   entry      the visible symbol
#   module.bc  the module
#   native.o   the native object
#
# and a non-zero exit, with the reason, when the program cannot be taken.
set -euo pipefail

exe=$1
out=$2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
die() { echo "project: $exe: $*" >&2; exit 1; }

section() { llvm-objcopy --dump-section "$1=$2" "$exe" /dev/null 2> /dev/null && [ -s "$2" ]; }
section .nxm_bitcode "$work/exe.bc" \
  || die "it carries no bitcode: it was not built by the source-form package set"
natives=()
if section .nxm_native "$work/exe-native.o"; then natives+=("$work/exe-native.o"); fi

hash=$(sha256sum < "$exe" | cut -c1-32)
base=$(basename "$exe" | tr -c 'A-Za-z0-9_\n' '_' | cut -c1-40)
entry=nxm_prog_${hash}_${base}
prefix=nxmp_$(printf %s "$hash" | cut -c1-12)_

# The C library, whole, in its static form: the one whose start-up code
# expects no dynamic loader. Its bitcode members become one module; its
# assembly members are the ones without a .llvm.lto section.
#
# The same for every program, so it is kept in LIBC_CACHE when that is set.
cache=${LIBC_CACHE:-$work/cache}
if [ ! -e "$cache/done" ]; then
  mkdir -p "$cache/objects"
  ld.lld -shared --whole-archive "$MUSL/lib/libc.a" --fat-lto-objects --lto-emit-llvm --lto-O0 \
    -o "$cache/libc.bc"
  (cd "$cache/objects" && llvm-ar x "$MUSL/lib/libc.a")
  for object in "$cache"/objects/*; do
    # (Not a pipe into grep -q: with pipefail its early exit reads as failure.)
    sections=$(llvm-readelf -S "$object")
    case "$sections" in *' .llvm.lto '*) ;; *) echo "$object" ;; esac
  done > "$cache/natives"
  # compiler-rt's helper routines, the same way, except that nothing names
  # them until code is generated: their bitcode members join every module
  # (and go again if unused), their assembly members stay an archive that
  # is searched.
  mkdir -p "$cache/rt" "$cache/rt-bc"
  (cd "$cache/rt" && llvm-ar x "$BUILTINS")
  for object in "$cache"/rt/*; do
    if llvm-objcopy --dump-section ".llvm.lto=$cache/rt-bc/$(basename "$object").bc" "$object" /dev/null 2> /dev/null; then
      :
    else
      llvm-ar rc "$cache/rt-native.a" "$object"
    fi
  done
  [ -e "$cache/rt-native.a" ] || llvm-ar rc "$cache/rt-native.a"
  if ls "$cache"/rt-bc/*.bc > /dev/null 2>&1; then
    llvm-link "$cache/libc.bc" "$cache"/rt-bc/*.bc -o "$cache/base.bc"
  else
    cp "$cache/libc.bc" "$cache/base.bc"
  fi
  : > "$cache/done"
fi
cp "$cache/base.bc" "$work/libc.bc"
while IFS= read -r object; do natives+=("$object"); done < "$cache/natives"

# Shared libraries, found the way the dynamic loader would find them: each
# file's own RUNPATH, breadth first from the program. That order is also
# the order in which a symbol defined twice is looked up, so the modules are
# merged from the last library to the program, each overriding what came
# before. The C library is last of all, in its static form.
dynamic() { llvm-readelf -d "$1" | sed -n "s/.*($2).*\[\(.*\)\]/\1/p"; }
queue=("$exe")
loaded=()
unused=()
i=0
while [ "$i" -lt "${#queue[@]}" ]; do
  file=${queue[$i]}
  i=$((i + 1))
  runpath=$(dynamic "$file" RUNPATH)
  [ -n "$runpath" ] || runpath=$(dynamic "$file" RPATH)
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    case "$name" in libc.so | libc.musl-*.so.1 | ld-musl-*.so.1) continue ;; esac
    found=
    IFS=: read -r -a dirs <<< "$runpath"
    for dir in "${dirs[@]}"; do
      if [ -f "$dir/$name" ]; then found=$(realpath "$dir/$name"); break; fi
    done
    [ -n "$found" ] || die "$file names $name, which is not on its RUNPATH"
    case " ${queue[*]} " in *" $found "*) continue ;; esac
    queue+=("$found")
    loaded+=("$found")
  done < <(dynamic "$file" NEEDED)
done

clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -DNXM_ENTRY="$entry" \
  -c "$START" -o "$work/start.bc"
cp "$work/libc.bc" "$work/merged.bc"
n=${#loaded[@]}
while [ "$n" -gt 0 ]; do
  n=$((n - 1))
  library=${loaded[$n]}
  if llvm-objcopy --dump-section ".nxm_bitcode=$work/lib$n.bc" "$library" /dev/null 2> /dev/null \
    && [ -s "$work/lib$n.bc" ]; then
    llvm-link "$work/merged.bc" --override "$work/lib$n.bc" -o "$work/next.bc"
    mv "$work/next.bc" "$work/merged.bc"
    if llvm-objcopy --dump-section ".nxm_native=$work/lib$n-native.o" "$library" /dev/null 2> /dev/null \
      && [ -s "$work/lib$n-native.o" ]; then
      natives+=("$work/lib$n-native.o")
    fi
  else
    # No bitcode: it can only be left out, which is right exactly when
    # nothing is missing in the end.
    unused+=("$library")
  fi
done
llvm-link "$work/merged.bc" --override "$work/exe.bc" -o "$work/next.bc"
llvm-link "$work/next.bc" "$work/start.bc" -o "$work/merged.bc"

# Native code: what the module does not define and compiler-rt has comes
# out of its archive.
wanted=()
while IFS= read -r symbol; do wanted+=(-u "$symbol"); done \
  < <(llvm-nm --undefined-only "$work/merged.bc" | awk '$1 == "U" { print $2 }' | sort -u)
ld.lld -r -d -o "$work/native.o" "${natives[@]}" "${wanted[@]}" "$cache/rt-native.a"

# One visible symbol; what the native object calls back stays reachable.
llvm-nm --undefined-only "$work/native.o" | awk '{ print $NF }' | sort -u > "$work/native.wants"
keep=$( (echo "$entry"; cat "$work/native.wants") | paste -sd, )
# Then what the program cannot reach goes: most of the C library, for most
# programs.
opt -passes='internalize,globaldce' -internalize-public-api-list="$keep" "$work/merged.bc" -o "$work/internal.bc"

llvm-nm --defined-only "$work/internal.bc" | awk '{ print $NF }' > "$work/defined.module"
llvm-nm --defined-only "$work/native.o" | awk '$2 != "t" && $2 != "d" && $2 != "r" && $2 != "b" { print $NF }' > "$work/defined.native"
cat "$work/defined.module" "$work/defined.native" | grep -vx "$entry" | sort -u > "$work/own"

llvm-dis -o - "$work/internal.bc" \
  | nixamura ir-program --stock "$prefix" "$work/own" > "$work/module.ll"
llvm-as "$work/module.ll" -o "$work/module.bc"

# The same names in the native object.
awk -v p="$prefix" '{ print $0, p $0 }' "$work/own" > "$work/renames"
llvm-objcopy --redefine-syms="$work/renames" "$work/native.o" "$work/native.named.o"

# And its sections sent where the module's go. Writable data to the ranges
# that are copied per address space. Code to a section of its own that is
# not flagged executable: the kernel's linker script puts it in the text,
# and objtool, which checks the kernel's code after the link, does not try
# to hold hand-written assembly to the kernel's rules.
renames=()
while read -r name type flags; do
  case "$name" in .nxm_*) continue ;; esac
  case "$type:$flags" in
    PROGBITS:*X*) renames+=(--rename-section "$name=.nxm_ntext,alloc,load,readonly,contents") ;;
    PROGBITS:*T* | NOBITS:*T*) die "its native code has thread-local data ($name), which is not supported yet" ;;
    PROGBITS:*W*) renames+=(--rename-section "$name=.nxm_pdata,alloc,load,data,contents") ;;
    NOBITS:*W*) renames+=(--rename-section "$name=.nxm_pbss") ;;
    INIT_ARRAY:* | FINI_ARRAY:* | PREINIT_ARRAY:*) die "its native code has constructors ($name)" ;;
  esac
done < <(llvm-readelf -S --wide "$work/native.named.o" | awk '
  /^ *\[ *[0-9]+\] \./ {
    sub(/^ *\[ *[0-9]+\] /, "")
    flags = $7
    if (flags ~ /^[0-9]+$/) flags = "-"
    print $1, $2, flags
  }')
[ "${#renames[@]}" -gt 0 ] || die "its native object has no code or data sections: the section listing was not understood"
llvm-objcopy "${renames[@]}" "$work/native.named.o" "$work/native.renamed.o"

# Nothing may be left for a dynamic loader to find.
{
  llvm-nm --undefined-only "$work/module.bc" | awk '$1 == "U" { print $2 }'
  llvm-nm --undefined-only "$work/native.renamed.o" | awk '$1 == "U" { print $2 }'
} | sort -u > "$work/undefined"
{
  llvm-nm --defined-only --extern-only "$work/module.bc" | awk '{ print $NF }'
  llvm-nm --defined-only --extern-only "$work/native.renamed.o" | awk '{ print $NF }'
  echo nxm_sys
} | sort -u > "$work/provided"
missing=$(comm -23 "$work/undefined" "$work/provided" | tr '\n' ' ')
[ -z "$missing" ] || die "nothing defines: $missing(shared libraries without bitcode: ${unused[*]:-none})"
# Apart from the entry point, a visible name is one the native object calls,
# and carries the program's prefix. Any other would be shared by accident
# with the kernel and with every other program.
visible=$(llvm-nm --defined-only --extern-only "$work/module.bc" | awk '{ print $NF }' \
  | grep -vx "$entry" | grep -v "^$prefix" | tr '\n' ' ' || true)
[ -z "$visible" ] || die "its module defines names it shares with the rest of the image (file-level assembly?): $visible"
if grep -qE '^@[^ ]+ = .*\bthread_local\b' "$work/module.ll"; then
  die "it has thread-local variables, which are not supported yet"
fi

mkdir -p "$out"
printf '%s\n' "$entry" > "$out/entry"
cp "$work/module.bc" "$out/module.bc"
cp "$work/native.renamed.o" "$out/native.o"
[ "${#unused[@]}" -eq 0 ] || echo "project: $exe: left out, unused and without bitcode: ${unused[*]}" >&2
