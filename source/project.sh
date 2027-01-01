# Project a source-form closure onto the kernel link.
#
#   project.sh <store-paths file> <out directory>
#
# Environment: UNIT (source/unit.sh), MUSL (the C library's package, for
# lib/libc.a and lib/libc.so; for glibc LIBC_ARCHIVES and LIBC_SHARED list
# its several, separated by colons, and LIBC_LINK is source/libc-link.S),
# MUSL_INCLUDE (its headers), BUILTINS
# (compiler-rt's builtins archive, built with bitcode), START
# (userland/start.c), DL (userland/dl.c), TARGET, SYSCALLS (the kernel's
# calls with their argument counts, from nixamura syscall-table), and
# optionally ALLOCATOR (a shared library whose malloc replaces the C
# library's), JOBS, and WORK (a directory to work in and leave behind).
# On PATH: clang, the LLVM tools, ld.lld, nixamura.
#
# The closure's programs and shared libraries are files stock package
# builds produced; source/ld.sh left in each the bitcode of its link. What
# a dynamic loader would do each time a program starts is done here, once:
#
#   1. Each file is projected by itself (unit.sh): its module made fit for
#      the kernel's link, and its names written down. The C library is
#      one more: the members of it that those files need.
#   2. For each program the loader's work is done on those names (nixamura
#      source-bind): which files it is linked against, which shared objects
#      it could dlopen, and for every name the definition it binds to. A
#      file is in the image once for all programs that bind its names the
#      same way.
#   3. Each such copy gets names of its own with the bindings written in
#      (nixamura ir-program bind), each program a start module
#      (userland/start.c).
#   4. The copies are linked into one module, in which only the programs'
#      entry points stay visible and what no program can reach is dropped;
#      or some are, and the rest are compiled each on its own.
#   5. The system calls the programs can make are read off the result.
#
# Out come
#
#   index.tsv  <path>\t<entry symbol> for each program
#   module.bc  the module
#   native.o   the machine code of files that had some
#   syscalls   the system call numbers the programs can make, or lines
#              "open <why>"
#   sites      the call-site entries the module names (nixamura ir-sites)
#
# and a non-zero exit, with the reason, when a program cannot be taken.
set -eEuo pipefail
export LC_ALL=C
# No step may stop this script without saying which one it was.
trap 'echo "project: stopped at line $LINENO: $BASH_COMMAND" >&2' ERR

paths=$1
out=$2
jobs=${JOBS:-$(nproc)}
if [ -n "${WORK:-}" ]; then
  work=$WORK
  mkdir -p "$work"
else
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
fi
die() { echo "project: $*" >&2; exit 1; }
export work UNIT

# 1. The files: every program, every shared object (what a program that
# calls dlopen could be asked to load), and whatever those name.
# With CARRY set, a program the projection cannot take (one without
# bitcode, or statically linked) is listed in $out/carried and stays an
# ordinary executable in the image; otherwise it stops the build.
mkdir -p "$out"
# For glibc, LIBC_PATHS lists the C library's store paths: its own programs
# and shared libraries are not the closure's to project.
libc_flag=()
[ -z "${LIBC_PATHS:-}" ] || libc_flag=(--libc "$LIBC_PATHS")
if [ -n "${CARRY:-}" ]; then
  nixamura source-programs --store-paths "$paths" --carried "$out/carried" "${libc_flag[@]}" > "$work/programs"
  sed 's/^/project: carried as machine code: /' "$out/carried" >&2
else
  nixamura source-programs --store-paths "$paths" "${libc_flag[@]}" > "$work/programs"
  : > "$out/carried"
fi
musl=$(realpath "$MUSL")
# The C library's archives and shared libraries: musl has one of each.
libc_archives=${LIBC_ARCHIVES:-$MUSL/lib/libc.a}
libc_shared=${LIBC_SHARED:-$MUSL/lib/libc.so}
while IFS= read -r path; do
  find "$path" -type f -name '*.so*'
done < "$paths" | while IFS= read -r file; do
  [ "$(head -c 4 "$file" | od -An -c | tr -d ' ')" = '177ELF' ] || continue
  real=$(realpath "$file")
  case "$real" in "$musl"/*) continue ;; esac
  if [ -n "${LIBC_PATHS:-}" ] && grep -qxF "$(cut -d/ -f1-4 <<< "$real")" "$LIBC_PATHS"; then continue; fi
  printf '%s\n' "$real"
done | sort -u > "$work/plugins"
{
  while IFS= read -r file; do realpath "$file"; done < "$work/programs"
  cat "$work/plugins"
  [ -z "${ALLOCATOR:-}" ] || realpath "$ALLOCATOR"
} | sort -u > "$work/files"

# compiler-rt's helpers, as members: each file takes the ones it needs.
if [ ! -e "$work/support/defines" ]; then
  mkdir -p "$work/support" "$work/support.tmp"
  llvm-ar t "$BUILTINS" | awk '{ seen[$0]++; print seen[$0], $0 }' | while read -r nth member; do
    (cd "$work/support.tmp" && llvm-ar xN "$nth" "$BUILTINS" "$member")
    mv "$work/support.tmp/$member" "$work/support/$nth-$member"
  done
  # (Written outside the directory first: each part of a pipeline is a
  # process of its own, and the last one creating its output raced the
  # first one listing the directory, which now and then gave llvm-nm the
  # empty output file among the members and stopped the projection.)
  llvm-nm -A --defined-only --extern-only "$work"/support/* 2> "$work/support.err" \
    | awk '{ n = split($1, part, "/"); member = part[n]; sub(/:$/, "", member); print $NF, member }' \
    | sort -k1,1 | awk '!seen[$1]++' > "$work/support.defines" \
    || { cat "$work/support.err" >&2; die "compiler-rt's helpers could not be listed"; }
  mv "$work/support.defines" "$work/support/defines"
fi
export SUPPORT=$work/support

unit_dir() { printf '%s/u/%s' "$work" "$(printf %s "$1" | sha256sum | cut -c1-16)"; }
unit_one() {
  local dir
  dir=$(unit_dir "$1")
  [ -e "$dir/done" ] || { bash "$UNIT" file "$1" "$dir" && : > "$dir/done"; }
}
export -f unit_dir unit_one
: > "$work/seen"
while :; do
  comm -23 "$work/files" "$work/seen" > "$work/todo"
  [ -s "$work/todo" ] || break
  xargs -P "$jobs" -n 1 bash -c 'set -euo pipefail; unit_one "$0"' < "$work/todo" || die "some files could not be projected"
  cat "$work/todo" >> "$work/seen"
  sort -u -o "$work/seen" "$work/seen"
  # (A `=<name>` there is no file: the binder finds it among these.)
  while IFS= read -r file; do sed '/^=/d' "$(unit_dir "$file")/needed"; done < "$work/todo" \
    | sort -u - "$work/files" -o "$work/files"
done
while IFS= read -r file; do unit_dir "$file"; echo; done < "$work/files" > "$work/units"
echo "project: $(wc -l < "$work/programs") programs, $(wc -l < "$work/files") files" >&2

# dlopen, and the C library: the members of it that these files need, with
# the helpers of compiler-rt those use.
cflags=(--target="$TARGET" -O2 -emit-llvm -fno-stack-protector -nostdlibinc -isystem "$MUSL_INCLUDE")
if [ ! -e "$work/dl/done" ]; then
  clang "${cflags[@]}" -c "$DL" -o "$work/dl.bc"
  bash "$UNIT" module dlopen "$work/dl.bc" "$work/dl" dlopen dlsym dladdr dlclose dlerror
  : > "$work/dl/done"
fi
{
  while IFS= read -r dir; do awk '{ print $2 }' "$dir/undef"; done < "$work/units"
  awk '{ print $2 }' "$work/dl/undef"
  # What every program's start code calls.
  printf '%s\n' __libc_start_main __cxa_atexit
} | sort -u > "$work/libc.roots"
if ! cmp -s "$work/libc.roots" "$work/libc/roots" 2> /dev/null; then
  bash "$UNIT" archive libc "$libc_archives" "$work/libc" "$libc_shared" "$BUILTINS" "$work/libc.roots"
  cp "$work/libc.roots" "$work/libc/roots"
fi

# 2. The loader's work.
mkdir -p "$work/bind"
# With LINKED set (a file of program paths, nixamura.linkedPrograms), only
# what those programs start with goes into the kernel's link, and every
# other copy is compiled apart as under SEPARATE.
if [ -n "${LINKED:-}" ]; then
  SEPARATE=1
  xargs -r realpath < "$LINKED" | sort -u > "$work/linked"
fi
nixamura source-bind --units "$work/units" --libc "$work/libc" --dl "$work/dl" \
  ${ALLOCATOR:+--allocator "$(realpath "$ALLOCATOR")"} ${LINKED:+--linked "$work/linked"} ${LATE:+--late 1} ${CARRY:+--carried 1} --plugins "$work/plugins" --out "$work/bind"

# 3. Each copy of a file with its names; each program's start module.
variant_one() {
  local v=$1 n unit
  n=$(basename "$v")
  unit=$(cat "$v/unit")
  # --undefine: its own definition of a name another file's takes the
  # place of (the C library's malloc, with an allocator in front of it).
  llvm-dis -o - "$unit/module.bc" \
    | nixamura ir-program bind --map "$v/map" --prefix "nxu${n}_" --labels "$v/labels" --undefine "$v/undefine" \
    | llvm-as -o "$v/module.bc"
  if [ -e "$unit/native.o" ]; then
    grep -v ' 0$' "$v/map" > "$v/redefine" || true
    # A definition in machine code that another file's takes the place of
    # (glibc's error_message_count, where a program brings its own error())
    # becomes a reference, which the new name then binds; the definition
    # keeps the name bitcode's would.
    awk '$1 == "native" { print $2 }' "$v/undefine" > "$v/undefine.native"
    if [ -s "$v/undefine.native" ]; then
      cp "$unit/native.o" "$v/native.own.o"
      chmod u+w "$v/native.own.o"
      nixamura native-undefine "$v/native.own.o" "$v/undefine.native" "nxu${n}_own."
      llvm-objcopy --redefine-syms="$v/redefine" "$v/native.own.o" "$v/native.o"
    else
      llvm-objcopy --redefine-syms="$v/redefine" "$unit/native.o" "$v/native.o"
    fi
  fi
}
start_one() {
  # -fexceptions: nothing here is marked as unable to unwind. The image's
  # _Unwind_Resume is defined in this code, and a call of a function so
  # marked gets no entry in its caller's exception table, where the C++
  # runtime then ends the program for want of one.
  clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -fexceptions -include "$1/program.h" -c "$START" -o "$1/start.raw.bc"
  llvm-dis -o - "$1/start.raw.bc" | nixamura ir-program prepare 2> /dev/null | llvm-as -o "$1/start.bc"
}
export -f variant_one start_one
# The file of names bound when a process starts, where the binder made one
# (LATE, nixamura.lateBinding), is compiled as the start code is.
if [ -e "$work/bind/late/late.c" ]; then
  clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -c "$work/bind/late/late.c" -o "$work/bind/late/late.raw.bc"
  llvm-dis -o - "$work/bind/late/late.raw.bc" | nixamura ir-program prepare 2> /dev/null | llvm-as -o "$work/bind/late/module.bc"
fi
ls -d "$work"/bind/v/* | xargs -P "$jobs" -n 1 bash -c 'set -euo pipefail; variant_one "$0"' || die "some files could not be given their names"
ls -d "$work"/bind/p/* | xargs -P "$jobs" -n 1 bash -c 'set -euo pipefail; start_one "$0"' || die "some start modules could not be compiled"

ls "$work"/bind/v/*/module.bc "$work"/bind/p/*/start.bc > "$work/modules"

# Before they are put together, each copy loses what nothing outside it
# names: every name is bound by now, so a definition that no other module
# and no machine code refers to, and that is not a program's entry point,
# can only be used from inside its own module. The same is done once more
# below for what is linked into one module, where it removes more; done
# here first, that module is small enough to hold in memory, and a copy
# compiled apart from the kernel's link carries only what can be reached
# in it.
# (One file of names for each module: several llvm-nm writing to one pipe
# at a time would cut each other's lines.)
wants_one() { llvm-nm --undefined-only "$1" | awk 'NF == 2 { print $2 }' > "$1.wants"; }
export -f wants_one
{ cat "$work/modules"; ls "$work"/bind/v/*/native.o 2> /dev/null || true; } \
  | xargs -P "$jobs" -n 1 bash -c 'set -euo pipefail; wants_one "$0"' || die "some files' names could not be read"
{ cat "$work/modules"; ls "$work"/bind/v/*/native.o 2> /dev/null || true; } | sed 's/$/.wants/' | xargs cat | sort -u > "$work/wanted"
{
  cat "$work/wanted"
  cut -f2 "$work/bind/index.tsv"
  printf '%s\n' _Unwind_Resume nxm_unwind_resume
} | sort -u > "$work/named"
export NAMED=$work/named
trim_one() {
  opt -passes='internalize,globaldce' -internalize-public-api-file="$NAMED" "$1" -o "$1.trimmed"
  mv "$1.trimmed" "$1"
}
export -f trim_one
ls "$work"/bind/v/*/module.bc | xargs -P "$jobs" -n 1 bash -c 'set -euo pipefail; trim_one "$0"' || die "some files could not be trimmed"

cut -f2 "$work/bind/index.tsv" | sort -u > "$work/entries"

# 4. The copies are in two parts. One is linked into one module, which
# goes into the kernel's link as bitcode: there the kernel's handlers are
# inlined into the calls of them. The other is compiled here, each copy on
# its own, and joins the machine code: its calls into the kernel stay
# calls. By default the first part is everything. With SEPARATE set
# (nixamura.separatePlugins) it is the copies some program starts with,
# and with LINKED (nixamura.linkedPrograms) the copies those programs
# start with: for a closure whose one module is more than the machine that
# builds the image can hold or link with the kernel. The whole is never
# made in one piece then.
ls -d "$work"/bind/v/* | sed 's|.*/||' | sort > "$work/all"
if [ -n "${SEPARATE:-}" ]; then
  sort "$work/bind/started" | comm -12 - "$work/all" > "$work/hot"
else
  cp "$work/all" "$work/hot"
fi
comm -13 "$work/hot" "$work/all" > "$work/cold"
cold_one() {
  # wcslen: see compiled_for_the_kernel in the tools; a function without
  # an attribute group is not covered there.
  # And the stack as the kernel's own code keeps it, aligned to 8 bytes
  # (the module flag clang's -mstack-alignment=8 leaves): the code that
  # is linked with the kernel is compiled that way and calls this code.
  llvm-link --suppress-warnings "$1/module.bc" "$work/stack8.bc" | opt -O2 --disable-builtin=wcslen -o "$1/cold.bc"
  llc -O2 -filetype=obj --code-model=kernel --relocation-model=static "$1/cold.bc" -o "$1/cold.raw.o"
  bash "$UNIT" object "$1/cold.raw.o" "$1/cold.o"
  : > "$1/cold.bc"; : > "$1/cold.raw.o"
}
export -f cold_one
# (On glibc it is 16 bytes for the whole image: see the end of this file.)
stack=8; [ -z "${LIBC_LINK:-}" ] || stack=16
printf '%s\n' '!llvm.module.flags = !{!0}' "!0 = !{i32 1, !\"override-stack-alignment\", i32 $stack}" | llvm-as -o "$work/stack8.bc"
sed "s|^|$work/bind/v/|" "$work/cold" | xargs -r -P "$jobs" -n 1 bash -c 'set -euo pipefail; cold_one "$0"' \
  || die "some files could not be compiled apart from the kernel's link"
[ ! -s "$work/cold" ] || echo "project: $(wc -l < "$work/cold") of $(wc -l < "$work/all") copies compiled apart from the kernel's link" >&2

{
  ls "$work"/bind/p/*/start.bc
  sed "s|^|$work/bind/v/|; s|\$|/module.bc|" "$work/hot"
} > "$work/modules.hot"
llvm-link "@$work/modules.hot" -o "$work/merged.bc" || die "the modules do not link"
{
  ls "$work"/bind/v/*/native.o 2> /dev/null || true
  sed "s|^|$work/bind/v/|; s|\$|/cold.o|" "$work/cold"
} > "$work/objects"
if [ -s "$work/objects" ]; then
  ld.lld -r -d -o "$work/native.o" "@$work/objects"
else
  echo | clang --target="$TARGET" -x c -c - -o "$work/native.o"
fi

# The programs' entry points stay visible, and what the machine code calls
# back. Then what no program can reach goes.
llvm-nm --undefined-only "$work/native.o" | awk '{ print $NF }' | sort -u > "$work/native.wants"
# So does the one _Unwind_Resume of the image (start.c), which generated
# code calls and no module names.
{ cat "$work/entries" "$work/native.wants"; printf '%s\n' _Unwind_Resume nxm_unwind_resume; } | sort -u > "$work/keep"
opt -passes='internalize,globaldce' -internalize-public-api-file="$work/keep" "$work/merged.bc" -o "$work/module.bc"
: > "$work/merged.bc"

# Nothing may be left for a dynamic loader to find.
defined_in() { local file; for file; do llvm-nm --defined-only --extern-only "$file" | awk '{ print $NF }'; done; }
llvm-nm --undefined-only "$work/module.bc" | awk '$1 == "U" { print $2 }' | sort -u > "$work/undefined.module"
llvm-nm --undefined-only "$work/native.o" | awk '$1 == "U" { print $2 }' | sort -u > "$work/undefined.native"
cat "$work/undefined.module" "$work/undefined.native" | grep -E '^nxm_s[0-9]+_' | sort -u > "$work/sites" || true
# A name that only code generation brought in (memcpy, floor, __udivti3)
# is the image's runtime's or the kernel's, and the kernel's link is
# where that is checked.
sort -u "$work/undefined.module" "$work/undefined.native" | comm -12 - "$work/wanted" > "$work/undefined"
{
  defined_in "$work/module.bc" "$work/native.o"
  # The image's own: the way into the kernel, and the unwind tables.
  echo nxm_sys
  echo __nxm_eh_frame
  cat "$work/sites"
  # Labels in the modules' inline assembly, which no symbol table shows.
  cat "$work"/bind/v/*/labels
} | sort -u > "$work/provided"
missing=$(comm -23 "$work/undefined" "$work/provided" | tr '\n' ' ')
[ -z "$missing" ] || die "nothing defines: $missing"
# Apart from the entry points and the image's one _Unwind_Resume, a visible
# name is one of some file's copy, and carries its prefix. Any other would
# be shared by accident with the kernel.
visible=$(defined_in "$work/module.bc" "$work/native.o" | sort -u | comm -23 - "$work/entries" \
  | grep -v -e '^nxu[0-9]*_' -e '^_Unwind_Resume$' -e '^nxm_unwind_resume$' | tr '\n' ' ' || true)
[ -z "$visible" ] || die "names shared with the rest of the image (file-level assembly?): $visible"

mkdir -p "$out"
# 5. The system calls. They are read off the modules' calls into the
# kernel (the linked module and each copy compiled apart, together: a
# function of one passes a number on for callers in another) and off the
# machine code's syscall instructions.
# The system calls are read off the module's calls
# into the kernel and off the machine code's syscall instructions.
# A file whose machine code does not show its numbers that way (a Go
# program's) is listed in $out/native-open with the reason, and the
# analysis of the closure's ELF files answers for it when the image's set
# of system calls is made (nix/default.nix).
: > "$out/native-open"
{
  sed "s|^|$work/bind/v/|; s|\$|/module.bc|" "$work/cold" | xargs nixamura source-syscalls ir "$work/module.bc"
  for v in "$work"/bind/v/*; do
    [ -e "$v/native.o" ] || continue
    calls=$(llvm-objdump -D --no-show-raw-insn -j .nxm_ntext "$v/native.o" | nixamura source-syscalls native)
    if grep -q '^open ' <<< "$calls"; then
      path=$(cat "$(cat "$v/unit")/path")
      why=$(grep '^open ' <<< "$calls" | head -1)
      if [ "$path" = libc ]; then
        # The C library's machine code (glibc). The numbers that stand
        # next to their syscall instruction are read here. Where one does
        # not (the number comes through a register, or is syscall()'s
        # argument), the function is the same one in the shared libraries,
        # and the analysis of the closure's ELF files, which follows such
        # numbers, answers for it there. So each such function has to be
        # in one of them by name.
        grep -v '^open ' <<< "$calls" || true
        while IFS= read -r one; do
          llvm-nm --defined-only "$one" 2> /dev/null | awk '{ print $NF }'
        done < <(tr ':' '\n' <<< "$libc_shared") | sed -e 's/@.*//' -e 's/\.\(part\|isra\|constprop\|cold\)\.[0-9]*//g' \
          | sort -u > "$work/libc.shared.names"
        grep '^open ' <<< "$calls" | sed -e 's/^open \([^:]*\):.*/\1/' -e 's/^nxu[0-9]*_//' -e 's/\.\(part\|isra\|constprop\|cold\)\.[0-9]*//g' \
          | sort -u > "$work/libc.open"
        only=$(comm -23 "$work/libc.open" "$work/libc.shared.names" | tr '\n' ' ')
        [ -z "$only" ] || die "the C library's machine code makes system calls whose numbers cannot be read, in functions its shared libraries do not have: $only"
        while IFS= read -r one; do
          printf '%s\t%s\n' "$(realpath "$one")" "$why" >> "$out/native-open"
        done < <(tr ':' '\n' <<< "$libc_shared")
      else
        printf '%s\t%s\n' "$path" "$why" >> "$out/native-open"
      fi
    else
      printf '%s\n' "$calls"
    fi
  done
} | { grep . || true; } | sort -u > "$out/syscalls"
sort -u -o "$out/native-open" "$out/native-open"
sed 's/^/project: system calls taken from the ELF analysis: /' "$out/native-open" >&2
cp "$work/bind/index.tsv" "$out/index.tsv"
cp "$work/sites" "$out/sites"
cp "$work/module.bc" "$out/module.bc"
# The kernel is compiled for a stack aligned to 8 bytes, and in its link
# that holds for the programs too. Where the C library is machine code
# (glibc, LIBC_LINK), that code was compiled for the usual 16 and faults on
# less. A function can align its own frame (stack16 in the tools), but the
# arguments of a call are laid out by the rule of the whole link: with an
# odd number of them on the stack the callee starts 8 bytes off (sshd's
# getnameinfo, seven arguments). So there the image is linked for 16 bytes
# throughout, by a flag in this module that overrides the kernel's. The
# kernel's code is correct either way; it uses a little more stack.
if [ -n "${LIBC_LINK:-}" ]; then
  printf '%s\n' '!llvm.module.flags = !{!0}' '!0 = !{i32 4, !"override-stack-alignment", i32 16}' | llvm-as -o "$work/stack16.bc"
  llvm-link --suppress-warnings "$out/module.bc" "$work/stack16.bc" -o "$work/module.16.bc"
  mv "$work/module.16.bc" "$out/module.bc"
fi
# Names the kernel's symbol table cannot hold (a Go program's) are replaced,
# but for those the module refers to.
nixamura elf-names "$work/native.o" "$out/native.o" "$work/undefined.module"
