# Project one file of a source-form closure: an executable or a shared
# library, once, whatever number of programs use it.
#
#   unit.sh file <ELF file> <out directory>
#   unit.sh archive <name> <archive>[:<archive>...] <out directory> <shared library>[:...] <support archive> <file of names>
#   unit.sh module <name> <module> <out directory> <exported name>...
#   unit.sh object <object> <out object>
#
# Environment: TARGET, SYSCALLS (the kernel's calls with their argument
# counts, from nixamura syscall-table), and for a file SUPPORT (a directory
# with the members of compiler-rt's builtins archive and `defines`, a line
# `<name> <member>` for each name they define). On PATH: the LLVM tools,
# ld.lld, nixamura.
#
# A file is one a stock package build produced; source/ld.sh left in it the
# bitcode of its link (.nxm_bitcode) and the objects that had none
# (.nxm_native). Here its module is made fit for the kernel's link in
# everything but its names (nixamura ir-program prepare), and what a dynamic
# loader would read from the file is written down for the step that plays
# the loader at build time (nixamura source-bind):
#
#   path      the file
#   module.bc the module; native.o the machine code, if any
#   defs      names visible outside the module or the machine code, each
#             with where it is defined (M or N) and what it is
#   undef     names it needs from elsewhere: "U name", or "W name" if weak
#   exports   the names other files may bind to
#   aliases   "name function" where a default symbol version stands for one
#   preempt   exported names it reaches through the loader itself, so that
#             another file's definition can take their place
#   types     what each exported name is (typed, below), for a file that
#             has a dynamic symbol table
#   needed    the libraries it names, as files; runpath, where it looks
#   entry     for an executable, the symbol its start code gets
#   sites     the call-site entries its module names (nixamura ir-sites)
#   opaque    present, and little else, for a file without bitcode
#
# An archive is the C library. The image gets one copy of it for all
# programs, made of the members that define the names listed (every name
# some file of the image needs) and of what those need in turn, from it and
# from the support archive (compiler-rt's helpers): what a static link of
# all the image's files at once would take. That matters beyond size. The C
# library is written for it: an image in which nothing cancels a thread
# gets no cancellation points, and its blocking system calls are then
# ordinary calls with a constant number. The shared library says which of
# its names files may bind to and which can be replaced. A module is one
# compiled for the image (userland/dl.c). An object is machine code that is
# only given its place in the image (place below).
set -euo pipefail
export LC_ALL=C

# Machine code goes where a module's does. Writable data to the ranges
# that are copied per address space. Code to a section of its own that is
# not flagged executable: the kernel's linker script puts it in the text,
# and objtool, which checks the kernel's code after the link, does not try
# to hold other people's code to the kernel's rules.
place() {
  local renames=() section type flags
  while read -r section type flags; do
    case "$section" in .nxm_*) continue ;; esac
    case "$type:$flags" in
      PROGBITS:*X*) renames+=(--rename-section "$section=.nxm_ntext,alloc,load,readonly,contents") ;;
      # Thread-local sections keep their names: the kernel's linker script
      # gathers them into the image's thread-local segment.
      PROGBITS:*T* | NOBITS:*T*) ;;
      PROGBITS:*W*) renames+=(--rename-section "$section=.nxm_pdata,alloc,load,data,contents") ;;
      NOBITS:*W*) renames+=(--rename-section "$section=.nxm_pbss") ;;
      # Read-only data under a name the kernel's linker script does not
      # place (a Go program's function and type tables, systemd's error
      # maps in a copy compiled apart from the kernel's link).
      PROGBITS:*A*)
        case "$section" in
          .rodata | .rodata.* | .eh_frame | .note.* | .gcc_except_table*) ;;
          *) renames+=(--rename-section "$section=.nxm_rodata,alloc,load,readonly,contents") ;;
        esac ;;
      INIT_ARRAY:* | FINI_ARRAY:* | PREINIT_ARRAY:*) echo "unit: $1: its native code has constructors ($section)" >&2; return 1 ;;
    esac
  done < <(llvm-readelf -S --wide "$1" | awk '
    /^ *\[ *[1-9][0-9]*\] / {
      sub(/^ *\[ *[0-9]+\] /, "")
      flags = $7
      if (flags ~ /^[0-9]+$/) flags = "-"
      # An object can hold several sections of one name (one for each
      # COMDAT group), and a rename covers them all.
      if (seen[$1]++) next
      print $1, $2, flags
    }')
  # GCC moves a function's unlikely paths to a fragment named after it
  # (`f.cold`), and objtool looks for the function a fragment belongs to by
  # that name, which each copy of a file changes. Nothing refers to the
  # fragments' names, so they go.
  llvm-objcopy --wildcard --strip-unneeded-symbol='*.cold' --strip-unneeded-symbol='*.cold.*' "${renames[@]}" "$1" "$2"
}

kind=$1
shift
case "$kind" in
  object) place "$1" "$2"; exit ;;
  file) file=$1 out=$2 name=$(realpath "$1") ;;
  archive) name=$1 archive=$2 out=$3 shared=$4 support=$5 roots=$6 ;;
  module) name=$1 module=$2 out=$3; shift 3 ;;
  *) echo "unit: unknown kind $kind" >&2; exit 2 ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
die() { echo "unit: $name: $*" >&2; exit 1; }
mkdir -p "$out"
printf '%s\n' "$name" > "$out/path"
: > "$out/needed"
: > "$out/runpath"
: > "$out/preempt"
: > "$out/aliases"

names() { awk '{ print $NF }' | sed 's/@.*//' | sort -u; }
dynamic() { llvm-readelf -d "$1" | sed -n "s/.*($2).*\[\(.*\)\]/\1/p"; }
# What each name a file exports is, as its dynamic symbol table has it:
# `<name> F`, a function, or `<name> O <size> <n> <where>`, an object of
# that many bytes at an address (<where>, with $2 after it to tell files
# apart) that is a multiple of 2^n (n at most 12), so that its alignment
# is no more than that. A name the table has as anything
# else, or as two things (glibc's memcpy: a function in an old version and
# chosen when the program starts in the current one), is left out.
typed() {
  llvm-readelf --dyn-syms --wide "$1" 2> /dev/null | awk -v tag="${2:-}" '
    $7 == "UND" || NF < 8 || $1 !~ /^[0-9]+:$/ { next }
    {
      name = $8; sub(/@.*/, "", name); is = "?"
      if ($4 == "FUNC") is = "F"
      if ($4 == "OBJECT" && $3 ~ /^[1-9][0-9]*$/) {
        n = 0; at = $2
        while (n < 12 && at ~ /0$/) { n += 4; at = substr(at, 1, length(at) - 1) }
        if (n < 12 && at != "") n += substr("010201030102010", index("123456789abcdef", tolower(substr(at, length(at)))), 1)
        is = "O " $3 " " n " " $2 tag
      }
      if (name in what && what[name] != is) is = "?"
      what[name] = is
    }
    END { for (name in what) if (what[name] != "?") print name, what[name] }' | sort
}
# The names a shared object's own code reaches through the loader.
preemptible() {
  llvm-readelf -r --wide "$1" 2> /dev/null | awk 'NF >= 5 && $3 ~ /^R_/ { print $5 }' | sed 's/@.*//' | sort -u \
    | comm -12 - <(llvm-nm -D --defined-only "$1" 2> /dev/null | names)
}

native=
extra=
dl=()
# A shared object that is only data: no code, nothing for the loader to
# relocate, and every name it exports an object in a read-only section. The
# bytes of those sections, under the same names, are all there is to it, and
# they are put in an object as if its link had kept one ($work/native.o).
# Fails, leaving nothing, for a file that is anything else.
data_only() {
  local file=$1 objects=() index name type address offset size flags align at symbols
  [ "$(llvm-readelf -r "$file" 2> /dev/null | grep -c '^[0-9a-f]\{8,\} ')" = 0 ] || return 1
  llvm-readelf --dyn-syms --wide "$file" | awk '$1 ~ /^[0-9]+:$/ && $7 != "UND" { print $2, $4, $7, $8 }' | sed 's/@.*//' > "$work/data.symbols"
  [ -s "$work/data.symbols" ] || return 1
  if awk '$2 != "OBJECT" || $3 !~ /^[0-9]+$/ { bad = 1 } END { exit !bad }' "$work/data.symbols"; then return 1; fi
  llvm-readelf -S --wide "$file" | sed -n 's/^ *\[ *\([0-9]*\)\] */\1 /p' > "$work/data.sections"
  for index in $(awk '{ print $3 }' "$work/data.symbols" | sort -un); do
    read -r _ name type address offset size _ flags _ _ align < <(awk -v i="$index" '$1 == i' "$work/data.sections")
    [ "$type" = PROGBITS ] && [ "$flags" = A ] || return 1
    tail -c "+$((16#$offset + 1))" "$file" | head -c "$((16#$size))" > "$work/data.$index.bin"
    symbols=()
    while read -r at _ _ name; do
      symbols+=(--add-symbol "$name=.rodata:$((16#$at - 16#$address)),global,object")
    done < <(awk -v i="$index" '$3 == i' "$work/data.symbols")
    (cd "$work" && llvm-objcopy -I binary -O elf64-x86-64 --strip-all \
      --rename-section .data=.rodata,alloc,load,readonly,data,contents "data.$index.bin" "data.$index.raw.o") || return 1
    llvm-objcopy --set-section-alignment ".rodata=$align" "${symbols[@]}" "$work/data.$index.raw.o" "$work/data.$index.o" || return 1
    objects+=("$work/data.$index.o")
  done
  ld.lld -r -o "$work/native.o" "${objects[@]}" || return 1
  native=$work/native.o
}
# No code of its own: no .text, or nothing in it but the C start files'
# functions (compiler-rt's crtbegin puts __do_init and __do_fini into
# every shared object, GCC's the tm_clones pair and two more), which the
# projection leaves out of every link. A stripped file cannot show that.
no_code() {
  local functions
  [ -n "$text" ] || return 0
  functions=$(llvm-nm --defined-only "$1" 2> /dev/null | awk '$2 == "t" || $2 == "T" { print $3 }')
  [ -n "$functions" ] || return 1
  ! printf '%s\n' "$functions" | grep -qvx -e __do_init -e __do_fini -e _init -e _fini \
    -e deregister_tm_clones -e register_tm_clones -e __do_global_dtors_aux -e frame_dummy
}
case "$kind" in
  file)
    runpath=$(dynamic "$file" RUNPATH)
    [ -n "$runpath" ] || runpath=$(dynamic "$file" RPATH)
    # $ORIGIN there is the directory the file is in.
    origin=$(dirname "$file")
    printf '%s\n' "$runpath" | tr ':' '\n' | sed '/^$/d' \
      | awk -v origin="$origin" '{ while ((i = index($0, "${ORIGIN}")) || (i = index($0, "$ORIGIN"))) { n = substr($0, i + 1, 1) == "{" ? 9 : 7; $0 = substr($0, 1, i - 1) origin substr($0, i + n) } print }' \
      > "$out/runpath"
    while IFS= read -r needed; do
      [ -n "$needed" ] || continue
      case "$needed" in libc.so | libc.musl-*.so.1 | ld-musl-*.so.1) continue ;; esac
      # glibc's files: all of them are the one C library of the image.
      case "$needed" in libc.so.6 | libm.so.6 | libmvec.so.1 | libresolv.so.2 | libanl.so.1 | libdl.so.2 | libpthread.so.0 | librt.so.1 | libutil.so.1 | ld-linux-x86-64.so.2) continue ;; esac
      found=
      case "$needed" in
        # A name with a slash is a path, which the loader opens as it is
        # (libsoup names sqlite's library so).
        */*) [ -f "$needed" ] || die "it names $needed, which is not there"; found=$(realpath "$needed") ;;
        *)
          while IFS= read -r dir; do
            if [ -f "$dir/$needed" ]; then found=$(realpath "$dir/$needed"); break; fi
          done < "$out/runpath"
          ;;
      esac
      # Not on its RUNPATH: the loader still takes a library of that name
      # that is loaded already, whoever brought it (zeroc-ice's libraries
      # name libIce.so.37 and leave finding it to the program). Which one
      # that is depends on the program: the binder says, or refuses.
      [ -n "$found" ] || found="=$needed"
      printf '%s\n' "$found" >> "$out/needed"
    done < <(dynamic "$file" NEEDED)
    dynamic "$file" SONAME | head -n 1 > "$out/soname"
    llvm-nm -D --defined-only "$file" 2> /dev/null | names > "$work/dynsym"
    typed "$file" > "$out/types"
    text=$(llvm-readelf -S --wide "$file" | awk '$2 == ".text" { print $6 }' | sed 's/^0*//')
    if ! llvm-objcopy --dump-section ".nxm_bitcode=$work/unit.bc" "$file" /dev/null 2> /dev/null || [ ! -s "$work/unit.bc" ]; then
      :
    fi
    if [ ! -s "$work/unit.bc" ] && no_code "$file" && { ! grep -qvx -e _init -e _fini "$work/dynsym" || data_only "$file"; }; then
      # A shared object without code of its own. Either all it does is
      # name other libraries (libpython3.so stands for the versioned one,
      # and exports nothing but the C runtime's _init and _fini),
      # or it holds data that others refer to by name (ICU's libicudata,
      # whose object file is written by a tool, not a compiler), which
      # data_only has made into an object. Its link had no module to keep;
      # an empty one is the whole of it.
      printf 'target datalayout = "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"\ntarget triple = "%s"\n' "$TARGET" \
        | llvm-as -o "$work/unit.bc"
    fi
    if [ ! -s "$work/unit.bc" ]; then
      # Nothing can be taken from it. Whether that matters is decided
      # where something binds to it.
      cp "$work/dynsym" "$out/exports"
      llvm-nm -D --undefined-only "$file" 2> /dev/null | awk '{ print ($1 == "U" ? "U" : "W"), $NF }' | sed 's/@.*//' > "$out/undef"
      : > "$out/defs"
      : > "$out/opaque"
      exit 0
    fi
    if [ -z "$native" ] && llvm-objcopy --dump-section ".nxm_native=$work/native.o" "$file" /dev/null 2> /dev/null && [ -s "$work/native.o" ]; then
      native=$work/native.o
    fi
    preemptible "$file" > "$out/preempt"
    # compiler-rt's helpers. Every file was linked against the archive and
    # got its own copy of the members it needed, which source/ld.sh did not
    # keep: they come from the same archive built with bitcode. What is
    # still undefined picks the members, until nothing more is, as in the
    # file's own link.
    : > "$work/support.taken"
    while :; do
      {
        llvm-nm --undefined-only "$work/unit.bc"
        [ -z "$native" ] || llvm-nm --undefined-only "$native"
        while IFS= read -r member; do llvm-nm --undefined-only "$SUPPORT/$member"; done < "$work/support.taken"
      } 2> /dev/null | awk 'NF == 2 && $1 == "U" { print $2 }' | sort -u > "$work/support.undefined"
      join "$work/support.undefined" "$SUPPORT/defines" | awk '{ print $2 }' | sort -u \
        | comm -23 - "$work/support.taken" > "$work/support.new"
      [ -s "$work/support.new" ] || break
      sort -u -o "$work/support.taken" "$work/support.taken" "$work/support.new"
    done
    if [ -s "$work/support.taken" ]; then
      modules=("$work/unit.bc")
      objects=()
      [ -z "$native" ] || objects+=("$native")
      while IFS= read -r member; do
        if llvm-objcopy --dump-section ".llvm.lto=$work/$member.bc" "$SUPPORT/$member" /dev/null 2> /dev/null && [ -s "$work/$member.bc" ]; then
          modules+=("$work/$member.bc")
        else
          objects+=("$SUPPORT/$member")
        fi
      done < "$work/support.taken"
      llvm-link "${modules[@]}" -o "$work/unit.linked.bc" || die "compiler-rt's helpers do not link with its module"
      mv "$work/unit.linked.bc" "$work/unit.bc"
      if [ "${#objects[@]}" -gt 0 ]; then
        ld.lld -r -d -o "$work/native.linked.o" "${objects[@]}"
        native=$work/native.linked.o
      fi
    fi
    interp=$(llvm-readelf -l "$file" | grep -c INTERP || true)
    # dlsym reads a table of the file's exported names: of a shared
    # object once it is opened, of a program through its own handle.
    dl=(--dl-path "$name" --dl-exports "$work/dl-exports")
    if [ -z "$(dynamic "$file" SONAME)" ] && [ "$interp" -ne 0 ]; then
      extra=main
      hash=$(sha256sum < "$file" | cut -c1-32)
      base=$(basename "$file" | tr -c 'A-Za-z0-9_\n' '_' | cut -c1-40)
      printf 'nxm_prog_%s_%s\n' "$hash" "$base" > "$out/entry"
    fi
    ;;
  archive)
    # The archives go in as their members (--start-lib): an archive may
    # hold two members of one name (the C library has clone.lo twice, one
    # C and one assembly), and the link's trace has to say which it took.
    # Of the members taken, the module of each that has one, and the rest
    # as machine code.
    mkdir "$work/libc" "$work/support" "$work/tmp" "$work/members"
    unpack() {
      llvm-ar t "$1" | awk '{ seen[$0]++; print seen[$0], $0 }' | while read -r nth member; do
        (cd "$work/tmp" && llvm-ar xN "$nth" "$1" "$member")
        mv "$work/tmp/$member" "$2/$3$nth-$member"
      done
    }
    # glibc is several archives (the mathematics and the resolver have
    # their own); the list is separated by colons.
    nth_archive=0
    while IFS= read -r one; do
      nth_archive=$((nth_archive + 1))
      if [ "$nth_archive" = 1 ]; then unpack "$one" "$work/libc" ""; else unpack "$one" "$work/libc" "a$nth_archive-"; fi
    done < <(tr ':' '\n' <<< "$archive")
    unpack "$support" "$work/support" ""
    sed 's/^/--undefined=/' "$roots" > "$work/roots.args"
    first=()
    if [ -n "${LIBC_LINK:-}" ]; then
      clang --target="$TARGET" -c -DNXM_FIRST -o "$work/first.o" "$LIBC_LINK"
      clang --target="$TARGET" -c -DNXM_LAST -o "$work/last.o" "$LIBC_LINK"
      first=("$work/first.o")
    fi
    ld.lld -static -z muldefs --unresolved-symbols=ignore-all --fat-lto-objects --no-dependent-libraries \
      --lto-emit-llvm --lto-O0 --trace "@$work/roots.args" "${first[@]}" \
      --start-lib "$work"/libc/* "$work"/support/* --end-lib -o "$work/link.bc" > "$work/trace" 2> "$work/link.log" \
      || { cat "$work/link.log" >&2; die "the members of $archive do not link"; }
    while IFS= read -r member; do
      case "$member" in "$work"/libc/* | "$work"/support/*) cp "$member" "$work/members/$(basename "$(dirname "$member")")-$(basename "$member")" ;; esac
    done < "$work/trace"
    modules=()
    objects=("${first[@]}")
    : > "$work/ifuncs"
    for member in "$work"/members/*; do
      # (No `grep -q` in these tests: it stops reading at the first match,
      # and the pipeline then fails with the writer.)
      # A member's own constructors, between the two bounds of
      # source/libc-link.S; and notes for the person linking, dropped.
      if llvm-readelf -S --wide "$member" | grep ' INIT_ARRAY ' > /dev/null; then
        # (The type by number: 1 is SHT_PROGBITS. A rename keeps it.)
        llvm-objcopy --set-section-type .init_array=1 "$member"
        llvm-objcopy --rename-section .init_array=.rodata.nxm_init,alloc,load,readonly,data,contents "$member"
      fi
      llvm-objcopy --wildcard --remove-section '.gnu.warning.*' "$member"
      # Indirect functions: the symbol becomes the resolver's own name, and
      # the function a jump through a pointer (below).
      llvm-readelf -s --wide "$member" | awk '$4 == "IFUNC" && $7 != "UND" { print $8, $5 }' > "$work/ifunc"
      if [ -s "$work/ifunc" ]; then
        args=()
        while read -r name binding; do
          ! llvm-readelf -r --wide "$member" | awk '{ print $5 }' | grep -x "$name" > /dev/null \
            || die "$member calls its own indirect function $name"
          args+=(--redefine-sym "$name=__nxm_ifr_$name")
        done < "$work/ifunc"
        llvm-objcopy "${args[@]}" "$member"
        nixamura native-ifunc "$member"
        cat "$work/ifunc" >> "$work/ifuncs"
      fi
      if llvm-objcopy --dump-section ".llvm.lto=$member.bc" "$member" /dev/null 2> /dev/null && [ -s "$member.bc" ]; then
        modules+=("$member.bc")
      else
        objects+=("$member")
      fi
    done
    if [ "${#modules[@]}" -gt 0 ]; then
      llvm-link "${modules[@]}" -o "$work/unit.bc" || die "the modules of $archive do not link"
    else
      printf 'target datalayout = "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"\ntarget triple = "%s"\n' "$TARGET" | llvm-as -o "$work/unit.bc"
    fi
    if [ -s "$work/ifuncs" ]; then
      {
        printf '\t.section .rodata.nxm_irel, "a", @progbits\n\t.balign 8\n\t.globl __rela_iplt_start\n__rela_iplt_start:\n'
        while read -r name binding; do
          case "$binding" in WEAK) directive=.weak ;; *) directive=.globl ;; esac
          printf '\t.section .text.nxm_ifunc, "ax", @progbits\n\t%s %s\n\t.type %s, @function\n%s:\n\tjmp *nxm_ifs_%s(%%rip)\n\t.size %s, . - %s\n' \
            "$directive" "$name" "$name" "$name" "$name" "$name" "$name"
          printf '\t.section .data.nxm_ifunc, "aw", @progbits\n\t.balign 8\nnxm_ifs_%s:\n\t.quad 0\n' "$name"
          # One Elf64_Rela: where, R_X86_64_IRELATIVE, the resolver.
          printf '\t.section .rodata.nxm_irel, "a", @progbits\n\t.quad nxm_ifs_%s, 37, __nxm_ifr_%s\n' "$name" "$name"
        done < "$work/ifuncs"
        printf '\t.section .rodata.nxm_irel, "a", @progbits\n\t.globl __rela_iplt_end\n__rela_iplt_end:\n'
      } > "$work/ifuncs.s"
      clang --target="$TARGET" -c -o "$work/ifuncs.o" "$work/ifuncs.s"
      objects+=("$work/ifuncs.o")
    fi
    [ -z "${LIBC_LINK:-}" ] || objects+=("$work/last.o")
    if [ "${#objects[@]}" -gt 0 ]; then
      ld.lld -r -d -o "$work/native.o" "${objects[@]}"
      # The assembler names the table of addresses in every object that
      # uses one; no relocation here is against the name itself (objcopy
      # refuses to drop it if one is).
      llvm-objcopy --strip-symbol _GLOBAL_OFFSET_TABLE_ "$work/native.o"
      native=$work/native.o
    fi
    while IFS= read -r one; do
      llvm-nm -D --defined-only "$one" | names
    done < <(tr ':' '\n' <<< "$shared") | sort -u > "$work/dynsym"
    while IFS= read -r one; do
      preemptible "$one"
    done < <(tr ':' '\n' <<< "$shared") > "$out/preempt"
    while IFS= read -r one; do
      typed "$one" "/${one##*/}"
    done < <(tr ':' '\n' <<< "$shared") | sort -u > "$out/types"
    ;;
  module)
    cp "$module" "$work/unit.bc"
    printf '%s\n' "$@" | sort -u > "$work/given"
    ;;
esac

# A function a file picks an implementation of when it is loaded (an ifunc:
# rsync's checksums, one per instruction set) is the loader's to resolve,
# and an image has no loader. LLVM has the pass for a target without them:
# a constructor calls each resolver once and stores what it returns, and
# the calls go through that. Its constructor has no name; it is given one.
if llvm-dis -o - "$work/unit.bc" | grep -E -c '^@[^ ]+ = ([a-z_]+ )*ifunc ' > /dev/null; then
  opt -passes=lower-ifunc,name-anon-globals "$work/unit.bc" -o "$work/unit.ifunc.bc"
  mv "$work/unit.ifunc.bc" "$work/unit.bc"
fi

# A file's names that are not in its dynamic symbol table are its own: its
# link bound every use of them inside the file, and the loader never lets
# another file's definition stand in. So the module is reduced to what the
# file exports, to the two sides of its symbol versions, which are named in
# assembly, and to what its machine code refers to.
llvm-nm --defined-only --extern-only "$work/unit.bc" 2> /dev/null | names > "$work/defines"
llvm-dis -o "$work/unit.ll" "$work/unit.bc"
sed -n 's/^module asm "\(\\09\|[[:space:]]\)*\.symver[[:space:]]*\([^,[:space:]]*\)[[:space:]]*,[[:space:]]*\([^@[:space:]]*\)@.*/\2\n\3/p' \
  "$work/unit.ll" | sort -u > "$work/versioned"
: > "$work/wants"
if [ -n "$native" ]; then
  llvm-nm --undefined-only "$native" | names | comm -12 - "$work/defines" > "$work/wants"
fi
if [ -e "$work/dynsym" ]; then
  { cat "$work/dynsym" "$work/versioned" "$work/wants"; [ -z "$extra" ] || echo "$extra"; } | sort -u > "$work/keep"
  opt -passes=internalize -internalize-public-api-file="$work/keep" "$work/unit.bc" -S -o "$work/unit.ll"
fi

# What dlsym can find in it: the exported names that are really defined
# (the start files' _init and _fini are in the dynamic symbols too, and
# were never part of the module).
if [ "${#dl[@]}" -gt 0 ]; then
  {
    cat "$work/defines"
    [ -z "$native" ] || llvm-nm --defined-only --extern-only "$native" | names
  } | sort -u | comm -12 - "$work/dynsym" | grep -x '[A-Za-z_][A-Za-z0-9_.$]*' > "$work/dl-exports" || true
fi

# glibc's atexit is a few instructions linked into every file, and names
# the file's __dso_handle from machine code. The module defines that name
# where it is declared (ir-program prepare), so it is declared.
if [ -n "$native" ] && llvm-nm --undefined-only "$native" | names | grep -x __dso_handle > /dev/null \
  && ! grep -q '^@__dso_handle = ' "$work/unit.ll"; then
  echo '@__dso_handle = external hidden global i8' >> "$work/unit.ll"
fi

# ir-program marks the C library's functions that pass a system call number
# through to be inlined; once they are, each call into the kernel shows its
# number and constant arguments, and those that have any get an entry of
# their own (ir-sites).
nixamura ir-program prepare --unit "${dl[@]}" --aliases "$out/aliases" --labels "$work/labels" --kinds "$work/kinds" \
  < "$work/unit.ll" 2> "$work/prepare.log" \
  | opt -passes=always-inline -S \
  | nixamura ir-sites --table "$SYSCALLS" --list "$out/sites" \
  | llvm-as -o "$out/module.bc" \
  || { cat "$work/prepare.log" >&2; die "its module could not be prepared"; }
grep -v '^ir-program: ' "$work/prepare.log" >&2 || true
sort -u -o "$work/labels" "$work/labels"

# Its machine code goes where the module's does.
if [ -n "$native" ]; then
  # Common symbols (assembly's `.comm`; OpenSSL's OPENSSL_ia32cap_P is one)
  # have no section until a link gives them one, and ld.lld gives them none
  # in a relocatable link. Left as they are, the kernel's link would put
  # them after its own data, outside the range each process has its own
  # copy of. Each gets a definition in .bss here, of its size and
  # alignment, which the common symbol gives way to.
  llvm-readelf -s --wide "$native" | awk '$7 == "COM" { print $8, $2, $3 }' > "$work/commons"
  if [ -s "$work/commons" ]; then
    while read -r symbol align size; do
      printf '\t.bss\n\t.balign %d\n\t.globl %s\n\t.type %s,@object\n%s:\n\t.zero %d\n\t.size %s, %d\n' \
        "$((16#$align))" "$symbol" "$symbol" "$symbol" "$size" "$symbol" "$size"
    done < "$work/commons" > "$work/commons.s"
    clang --target="$TARGET" -c -o "$work/commons.o" "$work/commons.s"
    ld.lld -r -o "$work/native.common.o" "$native" "$work/commons.o"
    native=$work/native.common.o
    ! llvm-readelf -s --wide "$native" | awk '$7 == "COM"' | grep -q . || die "its machine code still has common symbols"
  fi
  place "$native" "$out/native.o"
fi

# The names, as the module and the machine code now have them.
llvm-nm --defined-only --extern-only "$out/module.bc" | names > "$work/defs.module"
: > "$work/defs.native"
: > "$work/undef.native"
if [ -n "$native" ]; then
  llvm-nm --defined-only --extern-only "$out/native.o" | names > "$work/defs.native"
  llvm-nm --undefined-only "$out/native.o" | awk '{ print ($1 == "U" ? "U" : "W"), $NF }' | sed 's/@.*//' > "$work/undef.native"
fi
{
  join -a 1 -e glob -o 0,2.2 "$work/defs.module" <(sort "$work/kinds") | awk '{ print $1, "M", $2 }'
  comm -23 "$work/defs.native" "$work/defs.module" | awk '{ print $1, "N", "native" }'
} | sort -u > "$out/defs"
awk '{ print $1 }' "$out/defs" | sort -u > "$work/defs.all"
{
  llvm-nm --undefined-only "$out/module.bc" | awk '{ print ($1 == "U" ? "U" : "W"), $NF }'
  cat "$work/undef.native"
} | sort -k2,2 -k1,1 | awk '!seen[$2]++' | sort -k2,2 \
  | join -1 2 -v 1 - "$work/defs.all" -o 1.1,1.2 \
  | join -1 2 -v 1 - "$work/labels" -o 1.1,1.2 > "$out/undef"
if [ -e "$work/dynsym" ]; then
  { cat "$work/defs.all"; awk '{ print $1 }' "$out/aliases"; } | sort -u | comm -12 - "$work/dynsym" > "$out/exports"
else
  comm -12 "$work/defs.all" "$work/given" > "$out/exports"
fi
sort -u -o "$out/preempt" "$out/preempt"
