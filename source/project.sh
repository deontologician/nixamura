# Project one program of the source-form package set onto the kernel link.
#
#   project.sh <executable> <out directory>
#
# Environment: MUSL (the C library's package, for lib/libc.a), MUSL_INCLUDE
# (its headers), BUILTINS
# (compiler-rt's builtins archive, built with bitcode), START
# (userland/start.c), TARGET, SYSCALLS (the kernel's calls with their argument
# counts, from nixamura syscall-table), and optionally ALLOCATOR (a shared library
# whose malloc replaces the C library's), and DL (userland/dl.c) with
# PLUGINS (a file listing the closure's shared objects) for dlopen.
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
#   syscalls   the system call numbers it can make, or lines "open <why>"
#   sites      the call-site entries its module names (nixamura ir-sites)
#
# and a non-zero exit, with the reason, when the program cannot be taken.
set -euo pipefail

exe=$1
out=$2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
die() { echo "project: $exe: $*" >&2; exit 1; }

# Whether a file carries bitcode. The count reads the whole listing: a grep
# that stops at the first match would kill the lister, and under pipefail
# that reads as "no".
has_bitcode() { [ "$(llvm-readelf -S --wide "$1" 2> /dev/null | grep -c ' \.nxm_bitcode ' || true)" -gt 0 ]; }
section() { llvm-objcopy --dump-section "$1=$2" "$exe" /dev/null 2> /dev/null && [ -s "$2" ]; }
section .nxm_bitcode "$work/exe.bc" \
  || die "it carries no bitcode: it was not built by the source-form package set"
natives=()
if section .nxm_native "$work/exe-native.o"; then natives+=("$work/exe-native.o"); fi

# A file's names that are not in its dynamic symbol table are its own: its
# link bound every use of them inside the file, and the loader never lets
# another file's definition stand in. Two libraries of one program may each
# have a helper of the same name (gnutls and OpenSSL both carry
# `aesni_ecb_encrypt`). So before the modules meet, each is reduced to what
# its file exports. The names its module and its machine code share without
# exporting them cannot become invisible; they get a prefix of the file's
# own on both sides instead.
#   own_names <file> <module> <native object or ''> <prefix> [<name to keep>]
own_names() {
  local file=$1 bc=$2 native=$3 tag=$4 extra=${5:-}
  llvm-nm -D --defined-only "$file" 2> /dev/null | awk '{ print $NF }' | sed 's/@.*//' | sort -u > "$bc.exports"
  llvm-nm --defined-only --extern-only "$bc" | awk '{ print $NF }' | sort -u > "$bc.defines"
  # Both sides of a symbol version are named in assembly, which a rename
  # of the module would not reach.
  llvm-dis -o - "$bc" | sed -n 's/^module asm "\(\\09\|[[:space:]]\)*\.symver[[:space:]]*\([^,[:space:]]*\)[[:space:]]*,[[:space:]]*\([^@[:space:]]*\)@.*/\2\n\3/p' \
    | sort -u > "$bc.versioned"
  : > "$bc.wants"
  : > "$bc.shared"
  if [ -n "$native" ]; then
    llvm-nm --undefined-only "$native" | awk '{ print $NF }' | sort -u | comm -12 - "$bc.defines" > "$bc.wants"
    { llvm-nm --defined-only --extern-only "$native" | awk '{ print $NF }'; cat "$bc.wants"; } \
      | sort -u | comm -23 - "$bc.exports" | comm -23 - "$bc.versioned" > "$bc.shared"
  fi
  if [ -s "$bc.shared" ]; then
    awk -v p="$tag" '{ print $1, p $1 }' "$bc.shared" > "$bc.redefine"
    llvm-objcopy --redefine-syms="$bc.redefine" "$native" "$native.private"
    mv "$native.private" "$native"
    llvm-dis -o - "$bc" | nixamura ir-rename "$tag" "$bc.shared" | llvm-as -o "$bc.private"
    mv "$bc.private" "$bc"
  fi
  {
    cat "$bc.exports" "$bc.versioned"
    comm -23 "$bc.wants" "$bc.shared"
    comm -12 "$bc.wants" "$bc.shared" | awk -v p="$tag" '{ print p $1 }'
    [ -z "$extra" ] || echo "$extra"
  } | sort -u > "$bc.keep"
  opt -passes=internalize -internalize-public-api-file="$bc.keep" "$bc" -o "$bc.own"
  mv "$bc.own" "$bc"
}
own_names "$exe" "$work/exe.bc" "${natives[0]:-}" nxm_x_ main

hash=$(sha256sum < "$exe" | cut -c1-32)
base=$(basename "$exe" | tr -c 'A-Za-z0-9_\n' '_' | cut -c1-40)
entry=nxm_prog_${hash}_${base}
prefix=nxmp_$(printf %s "$hash" | cut -c1-12)_

# Shared libraries, found the way the dynamic loader would find them: each
# file's own RUNPATH, breadth first from the program. That order is also
# the order in which a symbol defined twice is looked up.
dynamic() { llvm-readelf -d "$1" | sed -n "s/.*($2).*\[\(.*\)\]/\1/p"; }
queue=("$exe")
loaded=()
unused=()
plugins=()
i=0
load_queue() {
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
    # Taken earlier as something to dlopen, and now something links
    # against it: it is one of the program's libraries after all.
    case " ${plugins[*]:-} " in
      *" $found "*)
        kept=()
        for plugin in "${plugins[@]}"; do [ "$plugin" = "$found" ] || kept+=("$plugin"); done
        plugins=("${kept[@]}")
        loaded+=("$found")
        ;;
    esac
    case " ${queue[*]} " in *" $found "*) continue ;; esac
    queue+=("$found")
    loaded+=("$found")
  done < <(dynamic "$file" NEEDED)
done
}
load_queue

# The allocator, when one replaces the C library's: a shared library that
# defines malloc and its family. It comes after the program's own libraries
# and before the C library, so it replaces the C library's and anything the
# program or its libraries define replaces it in turn.
if [ -n "${ALLOCATOR:-}" ]; then
  allocator=$(realpath "$ALLOCATOR")
  has_bitcode "$allocator" \
    || die "the allocator $ALLOCATOR carries no bitcode"
  case " ${loaded[*]} " in *" $allocator "*) ;; *) loaded+=("$allocator") ;; esac
fi

# dlopen. A program that imports it may load shared objects at run time.
# Where every call passes a constant file name, those files are the
# answer. Where some call computes the name it may be any shared object the
# program can find, and the answer is every one in the closure (PLUGINS
# lists them). Either way the loader's own test applies: an object whose
# undefined symbols this program, its libraries, the object's own
# libraries and the C library can supply could be loaded, and is built in.
# The libraries it names join the program's.
# Its own names stay its own, as with RTLD_LOCAL: its module is internalized
# down to one descriptor, which userland/dl.c finds by path.
dynsyms() { llvm-nm -D "$1" "$2" 2> /dev/null | awk '{ print $NF }' | sed 's/@.*//' | sort -u; }
imports=$(for file in "${queue[@]}"; do llvm-nm -D --undefined-only "$file" 2> /dev/null || true; done)
# consider <shared object>: take it for dlopen if it could be loaded.
consider() {
  local candidate
  candidate=$(realpath "$1")
  case " ${queue[*]} " in *" $candidate "*) return 0 ;; esac
  has_bitcode "$candidate" || return 0
  # What it would bring along, without committing to it yet.
  saved_queue=("${queue[@]}"); saved_loaded=("${loaded[@]}"); saved_plugins=("${plugins[@]}"); saved_i=$i
  queue+=("$candidate")
  if ! (load_queue) > /dev/null 2>&1; then
    queue=("${saved_queue[@]}"); loaded=("${saved_loaded[@]}"); plugins=("${saved_plugins[@]}"); i=$saved_i
    return 0
  fi
  load_queue
  # What became one of the program's libraries on its account (new
  # ones, and any taken earlier for dlopen alone that it links against)
  # supplies names from here on; the candidate's own names supply
  # nothing to anyone.
  {
    cat "$work/provided"
    for file in "${loaded[@]}"; do
      [ "$file" != "$candidate" ] || continue
      case " ${saved_loaded[*]} " in *" $file "*) ;; *) dynsyms --defined-only "$file" ;; esac
    done
  } \
    | sort -u > "$work/provided.with"
  llvm-nm -D --undefined-only "$candidate" | awk '$1 == "U" { print $2 }' | sed 's/@.*//' | sort -u > "$work/needs"
  if [ -n "$(comm -23 "$work/needs" "$work/provided.with")" ]; then
    queue=("${saved_queue[@]}"); loaded=("${saved_loaded[@]}"); plugins=("${saved_plugins[@]}"); i=$saved_i
    return 0
  fi
  mv "$work/provided.with" "$work/provided"
  # The candidate itself is not one of the program's libraries.
  kept=()
  for file in "${loaded[@]}"; do [ "$file" = "$candidate" ] || kept+=("$file"); done
  loaded=("${kept[@]}")
  plugins+=("$candidate")
}
# The file names the program's code passes to dlopen, read off the modules
# of the program, its libraries and the objects taken so far (nixamura
# source-dlopen): "$work/dl-targets".
dl_scan() {
  local file key list=()
  mkdir -p "$work/dlscan"
  for file in "$exe" "${loaded[@]}" "${plugins[@]}"; do
    key=$(printf %s "$file" | sha256sum | cut -c1-16)
    if [ ! -e "$work/dlscan/$key.ll" ]; then
      if llvm-objcopy --dump-section ".nxm_bitcode=$work/dlscan/$key.bc" "$file" /dev/null 2> /dev/null \
        && [ -s "$work/dlscan/$key.bc" ]; then
        llvm-dis "$work/dlscan/$key.bc" -o "$work/dlscan/$key.ll"
      else
        : > "$work/dlscan/$key.ll"
      fi
    fi
    list+=("$work/dlscan/$key.ll")
  done
  nixamura source-dlopen "${list[@]}" > "$work/dl-targets"
}
# name=object, for the names without a directory that were found.
dl_names=()
if [ -n "${PLUGINS:-}" ] && [ -n "${DL:-}" ] && [[ $imports == *" dlopen"* ]]; then
  dynsyms --defined-only "$MUSL/lib/libc.so" > "$work/provided"
  for file in "${queue[@]}"; do dynsyms --defined-only "$file"; done | sort -u -o "$work/provided" - "$work/provided"
  while IFS= read -r candidate; do realpath "$candidate"; done < "$PLUGINS" | sort -u > "$work/plugins.real"
  tried=' '
  while :; do
    dl_scan
    count_before=$(( ${#plugins[@]} + ${#loaded[@]} ))
    # A name with a directory is that file. One without is looked for as
    # the loader would for a library some object of the program asks for:
    # on the RUNPATH of each. (LD_LIBRARY_PATH and the system directories
    # are not part of a closure.)
    while IFS= read -r name; do
      found=()
      case "$name" in
        */*) [ ! -e "$name" ] || found+=("$name") ;;
        *)
          for file in "${queue[@]}" "${plugins[@]}"; do
            runpath=$(dynamic "$file" RUNPATH)
            [ -n "$runpath" ] || runpath=$(dynamic "$file" RPATH)
            IFS=: read -r -a dirs <<< "$runpath"
            for dir in "${dirs[@]}"; do
              if [ -e "$dir/$name" ]; then found+=("$dir/$name"); break 2; fi
            done
          done
          ;;
      esac
      [ "${#found[@]}" -gt 0 ] || continue
      real=$(realpath "${found[0]}")
      [ "$(grep -cFx -- "$real" "$work/plugins.real" || true)" -gt 0 ] || continue
      case "$name" in */*) ;; *) case " ${dl_names[*]:-} " in *" $name=$real "*) ;; *) dl_names+=("$name=$real") ;; esac ;; esac
      case "$tried" in *" $real "*) continue ;; esac
      tried+="$real "
      consider "$real"
    done < <(sed -n 's/^name //p' "$work/dl-targets")
    if [ "$(grep -c '^open ' "$work/dl-targets" || true)" -gt 0 ]; then
      # Some call computes the name: which objects is not knowable here,
      # so the answer is the loader's own test applied to every shared
      # object of the closure.
      while IFS= read -r candidate; do consider "$candidate"; done < "$work/plugins.real"
      break
    fi
    # An object just taken may itself load others.
    [ "$(( ${#plugins[@]} + ${#loaded[@]} ))" -ne "$count_before" ] || break
  done
fi

plugin_inputs=()
if [ "${#plugins[@]}" -gt 0 ]; then
  {
    echo 'struct nxm_dl_lib;'
    n=0
    for plugin in "${plugins[@]}"; do echo "extern const struct nxm_dl_lib nxm_dl_lib_$n;"; n=$((n + 1)); done
    echo 'const struct nxm_dl_lib *const nxm_dl_libs[] = {'
    n=0
    for plugin in "${plugins[@]}"; do echo "  &nxm_dl_lib_$n,"; n=$((n + 1)); done
    echo '};'
    echo "const unsigned long nxm_dl_count = $n;"
    echo 'struct nxm_dl_name { const char *name; const struct nxm_dl_lib *lib; };'
    echo 'const struct nxm_dl_name nxm_dl_names[] = {'
    names=0
    for pair in "${dl_names[@]}"; do
      n=0
      for plugin in "${plugins[@]}"; do
        if [ "$plugin" = "${pair#*=}" ]; then
          echo "  { \"${pair%%=*}\", &nxm_dl_lib_$n },"
          names=$((names + 1))
        fi
        n=$((n + 1))
      done
    done
    echo '  { 0, 0 } };'
    echo "const unsigned long nxm_dl_name_count = $names;"
  } > "$work/dl-table.c"
  clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -nostdlibinc -isystem "$MUSL_INCLUDE" -c "$work/dl-table.c" -o "$work/dl-table.bc"
  clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -nostdlibinc -isystem "$MUSL_INCLUDE" -c "$DL" -o "$work/dl.bc"
  plugin_inputs+=("$work/dl.bc" "$work/dl-table.bc")
  n=0
  for plugin in "${plugins[@]}"; do
    llvm-objcopy --dump-section ".nxm_bitcode=$work/plugin$n.bc" "$plugin" /dev/null
    # Its constructors run when it is opened, not when the program starts.
    llvm-dis "$work/plugin$n.bc" -o - | awk -v n="$n" '
      match($0, /^@llvm\.global_(ctors|dtors) = appending global \[[0-9]+ x/) {
        kind = ($0 ~ /^@llvm\.global_ctors/) ? "ctors" : "dtors"
        count = $0; sub(/^[^[]*\[/, "", count); sub(/ x.*/, "", count)
        sub(/^@llvm\.global_(ctors|dtors) = appending global/, "@nxm_dl_" kind "_" n " = constant")
        have[kind] = count
      }
      { print }
      END {
        for (kind in want) if (!(kind in have)) {
          print "@nxm_dl_" kind "_" n " = constant [0 x { i32, ptr, ptr }] zeroinitializer"
          have[kind] = 0
        }
        for (kind in have) print "@nxm_dl_" kind "_" n "_count = constant i64 " have[kind]
      }
      BEGIN { want["ctors"]; want["dtors"] }' > "$work/plugin$n.ll"
    # What it exports and really defines: the start files' _init and _fini
    # are in its dynamic symbols too, and were never part of its module.
    {
      llvm-nm --defined-only --extern-only "$work/plugin$n.bc" | awk '{ print $NF }'
      if llvm-objcopy --dump-section ".nxm_native=$work/plugin$n-native.o" "$plugin" /dev/null 2> /dev/null \
        && [ -s "$work/plugin$n-native.o" ]; then
        llvm-nm --defined-only --extern-only "$work/plugin$n-native.o" | awk '{ print $NF }'
      fi
    } | sort -u > "$work/plugin$n.defined"
    llvm-nm -D --defined-only "$plugin" | awk '$3 !~ /@/ && $3 ~ /^[A-Za-z_][A-Za-z0-9_]*$/ { print $3, $2 }' \
      | sort -u | join - "$work/plugin$n.defined" > "$work/plugin$n.exports"
    {
      cat << EOT
struct nxm_ctor { int priority; void (*fn)(void); void *data; };
struct nxm_dl_sym { const char *name; void *addr; };
struct nxm_dl_lib {
  const char *path; const struct nxm_dl_sym *syms; unsigned long sym_count;
  const struct nxm_ctor *ctors, *dtors; const unsigned long *ctor_count, *dtor_count; int *state;
};
extern const struct nxm_ctor nxm_dl_ctors_$n[], nxm_dl_dtors_$n[];
extern const unsigned long nxm_dl_ctors_${n}_count, nxm_dl_dtors_${n}_count;
EOT
      awk '{ if ($2 ~ /[TtWw]/) print "extern void " $1 "(void);"; else print "extern char " $1 "[];" }' \
        "$work/plugin$n.exports"
      echo 'static const struct nxm_dl_sym syms[] = {'
      awk '{ print "  { \"" $1 "\", (void *)" $1 " }," }' "$work/plugin$n.exports"
      echo '  { 0, 0 } };'
      echo 'static int state;'
      echo "const struct nxm_dl_lib nxm_dl_lib_$n = { \"$plugin\", syms, sizeof(syms) / sizeof(syms[0]) - 1,"
      echo "  nxm_dl_ctors_$n, nxm_dl_dtors_$n, &nxm_dl_ctors_${n}_count, &nxm_dl_dtors_${n}_count, &state };"
    } > "$work/plugin$n-desc.c"
    clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -fno-builtin -w -nostdlibinc -isystem "$MUSL_INCLUDE" -c "$work/plugin$n-desc.c" -o "$work/plugin$n-desc.bc"
    llvm-as "$work/plugin$n.ll" -o "$work/plugin$n.named.bc"
    llvm-link "$work/plugin$n.named.bc" "$work/plugin$n-desc.bc" -o "$work/plugin$n.linked.bc"
    keep_plugin=nxm_dl_lib_$n
    cp "$work/plugin$n.linked.bc" "$work/plugin$n.private.bc"
    if llvm-objcopy --dump-section ".nxm_native=$work/plugin$n-native.o" "$plugin" /dev/null 2> /dev/null \
      && [ -s "$work/plugin$n-native.o" ]; then
      # The names its machine code and its module share are theirs alone
      # (another object in the program can hold a copy of the same
      # assembly), so on both sides they get a prefix of this object's.
      # The module's side of them is all that stays visible.
      llvm-nm --defined-only --extern-only "$work/plugin$n.linked.bc" | awk '{ print $NF }' | sort -u > "$work/plugin$n.module-defines"
      llvm-nm --undefined-only "$work/plugin$n-native.o" | awk '{ print $NF }' | sort -u \
        | comm -12 - "$work/plugin$n.module-defines" > "$work/plugin$n.native-wants"
      { llvm-nm --defined-only --extern-only "$work/plugin$n-native.o" | awk '{ print $NF }'; cat "$work/plugin$n.native-wants"; } \
        | sort -u > "$work/plugin$n.shared"
      awk -v n="$n" '{ print $1, "nxm_dl" n "_" $1 }' "$work/plugin$n.shared" > "$work/plugin$n.redefine"
      llvm-objcopy --redefine-syms="$work/plugin$n.redefine" "$work/plugin$n-native.o" "$work/plugin$n-native.private.o"
      llvm-dis "$work/plugin$n.linked.bc" -o - | nixamura ir-rename "nxm_dl${n}_" "$work/plugin$n.shared" \
        | llvm-as -o "$work/plugin$n.private.bc"
      wants=$(awk -v n="$n" '{ print "nxm_dl" n "_" $1 }' "$work/plugin$n.native-wants" | paste -sd,)
      [ -z "$wants" ] || keep_plugin=$keep_plugin,$wants
      plugin_inputs+=("$work/plugin$n-native.private.o")
    fi
    opt -passes=internalize -internalize-public-api-list="$keep_plugin" "$work/plugin$n.private.bc" -o "$work/plugin$n.final.bc"
    plugin_inputs+=("$work/plugin$n.final.bc")
    n=$((n + 1))
  done
  echo "project: $exe: ${#plugins[@]} shared objects built in for dlopen" >&2
fi

clang --target="$TARGET" -O2 -emit-llvm -fno-stack-protector -DNXM_ENTRY="$entry" \
  -c "$START" -o "$work/start.bc"
# One link puts them together, with the rules of a static link: the
# program first, then its libraries in the order the loader would search
# them, then the allocator, each as the module its own link left; then the
# C library and compiler-rt's helper routines as archives, of which only the
# members something needs are taken. That matters beyond size. The C
# library is written for it: a program that never cancels a thread gets no
# cancellation points, one that never starts a thread gets no locking. A
# name defined twice is the first one found, as for the loader.
#
# The link stops at the merged module (--lto-emit-llvm), unoptimized. What
# it keeps visible is the entry point and what machine-code objects in the
# link refer to. Names nothing defines are let through here and judged at
# the end, when the ones this script supplies itself are in.
inputs=("$work/start.bc" "$work/exe.bc" "${natives[@]}")
natives=()
n=0
while [ "$n" -lt "${#loaded[@]}" ]; do
  library=${loaded[$n]}
  if llvm-objcopy --dump-section ".nxm_bitcode=$work/lib$n.bc" "$library" /dev/null 2> /dev/null \
    && [ -s "$work/lib$n.bc" ]; then
    inputs+=("$work/lib$n.bc")
    if llvm-objcopy --dump-section ".nxm_native=$work/lib$n-native.o" "$library" /dev/null 2> /dev/null \
      && [ -s "$work/lib$n-native.o" ]; then
      inputs+=("$work/lib$n-native.o")
      own_names "$library" "$work/lib$n.bc" "$work/lib$n-native.o" "nxm_l${n}_"
    else
      own_names "$library" "$work/lib$n.bc" '' "nxm_l${n}_"
    fi
  else
    # No bitcode: it can only be left out, which is right exactly when
    # nothing is missing in the end.
    unused+=("$library")
  fi
  n=$((n + 1))
done
# The two archives go in as their members, each still taken only when
# needed (--start-lib): an archive may hold two members of one name (the C
# library has clone.lo twice, one C and one assembly), and the link's trace
# has to say which one it took. Unpacked once for all programs when
# LIBC_CACHE is set.
cache=${LIBC_CACHE:-$work/cache}
if [ ! -e "$cache/done" ]; then
  for archive in "$MUSL/lib/libc.a" "$BUILTINS"; do
    dir=$cache/$(basename "$archive" .a)
    mkdir -p "$dir" "$cache/tmp"
    llvm-ar t "$archive" | awk '{ seen[$0]++; print seen[$0], $0 }' | while read -r nth member; do
      (cd "$cache/tmp" && llvm-ar xN "$nth" "$archive" "$member")
      mv "$cache/tmp/$member" "$dir/$nth-$member"
    done
  done
  : > "$cache/done"
fi
ld.lld -static -z muldefs --unresolved-symbols=ignore-all -e "$entry" \
  --fat-lto-objects --no-dependent-libraries --lto-emit-llvm --lto-O0 --trace \
  "${inputs[@]}" "${plugin_inputs[@]}" --start-lib "$cache"/libc/* "$cache/$(basename "$BUILTINS" .a)"/* --end-lib \
  -o "$work/merged.bc" > "$work/trace" \
  || die "its modules do not link"

# Native code: every object in that link that had no bitcode.
while IFS= read -r input; do
  object=$input
  [ "$(od -An -tu2 -j16 -N2 "$object" 2> /dev/null | tr -d ' ')" = 1 ] || continue
  sections=$(llvm-readelf -S "$object")
  case "$sections" in *' .llvm.lto '*) ;; *) natives+=("$object") ;; esac
done < "$work/trace"
if [ "${#natives[@]}" -gt 0 ]; then
  ld.lld -r -d -o "$work/native.o" "${natives[@]}"
else
  echo | clang --target="$TARGET" -x c -c - -o "$work/native.o"
fi

# One visible symbol; what the native object calls back stays reachable.
# Then what the program cannot reach goes.
llvm-nm --undefined-only "$work/native.o" | awk '{ print $NF }' | sort -u > "$work/native.wants"
keep=$( (echo "$entry"; cat "$work/native.wants") | paste -sd, )
# C++ cleanup code ends in `resume`, which becomes a call of the unwinder
# only later (nixamura ir-program), so nothing refers to it by name yet.
# A library with symbol versions (libxcrypt) says which of its functions is
# the default for a name in a line of assembly, which the loader would act
# on. Callers are pointed at that function here, while it is still there.
if llvm-dis -o - "$work/merged.bc" | grep -c '^module asm "\(\\09\|[[:space:]]\)*\.symver ' > /dev/null; then
  llvm-dis -o - "$work/merged.bc" | nixamura ir-versions | llvm-as -o "$work/merged.versions.bc"
  mv "$work/merged.versions.bc" "$work/merged.bc"
fi
resumes=$(llvm-dis -o - "$work/merged.bc" | grep -c '^  resume ' || true)
[ "$resumes" -eq 0 ] || keep=$keep,_Unwind_Resume
opt -passes='internalize,globaldce' -internalize-public-api-list="$keep" "$work/merged.bc" -o "$work/internal.bc"

llvm-nm --defined-only "$work/internal.bc" | awk '{ print $NF }' > "$work/defined.module"
llvm-nm --defined-only "$work/native.o" | awk '$2 != "t" && $2 != "d" && $2 != "r" && $2 != "b" { print $NF }' > "$work/defined.native"
cat "$work/defined.module" "$work/defined.native" | grep -vx "$entry" | sort -u > "$work/own"

# ir-program marks the C library's functions that pass a system call number
# through to be inlined; once they are, each call into the kernel shows its
# number and constant arguments, and those that have any get an entry of
# their own (ir-sites).
llvm-dis -o - "$work/internal.bc" \
  | nixamura ir-program "$prefix" "$work/own" "$work/asm-defined" \
  | opt -passes=always-inline -S \
  | nixamura ir-sites --table "$SYSCALLS" --list "$work/sites" > "$work/module.ll"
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
    # Thread-local sections keep their names: the kernel's linker script
    # gathers them into the image's thread-local segment.
    PROGBITS:*T* | NOBITS:*T*) ;;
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
  cat "$work/sites"
  # Labels in the module's inline assembly, which no symbol table shows.
  cat "$work/asm-defined"
} | sort -u > "$work/provided"
missing=$(comm -23 "$work/undefined" "$work/provided" | tr '\n' ' ')
[ -z "$missing" ] || die "nothing defines: $missing(shared libraries without bitcode: ${unused[*]:-none})"
# Apart from the entry point, a visible name is one the native object calls,
# and carries the program's prefix. Any other would be shared by accident
# with the kernel and with every other program.
visible=$(llvm-nm --defined-only --extern-only "$work/module.bc" | awk '{ print $NF }' \
  | grep -vx "$entry" | grep -v "^$prefix" | tr '\n' ' ' || true)
[ -z "$visible" ] || die "its module defines names it shares with the rest of the image (file-level assembly?): $visible"

mkdir -p "$out"
# Which system calls it can make: read off the module's calls into the
# kernel and off the native object's syscall instructions.
{
  nixamura source-syscalls ir < "$work/module.ll"
  llvm-objdump -D --no-show-raw-insn -j .nxm_ntext "$work/native.renamed.o" | nixamura source-syscalls native
} | sort -u > "$out/syscalls"
printf '%s\n' "$entry" > "$out/entry"
cp "$work/sites" "$out/sites"
cp "$work/module.bc" "$out/module.bc"
cp "$work/native.renamed.o" "$out/native.o"
[ "${#unused[@]}" -eq 0 ] || echo "project: $exe: left out, unused and without bitcode: ${unused[*]}" >&2
