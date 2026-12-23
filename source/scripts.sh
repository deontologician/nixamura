# Specialize each interpreter a service command starts to the script it is
# given (../mix): what is left is the script compiled, with every program
# it runs, and the arguments and environment it runs it with, worked out.
#
#   scripts.sh <commands.json> <store paths> <etc directory> <out directory>
#
# commands.json is mix-units' list of the commands the image's init runs.
# A command is taken when its file starts with "#!" and the interpreter
# named there is a program of the source-form set (it carries the bitcode
# of its link) that needs no shared library but the C library. Any other
# script fails the build: there is no partial result.
#
# Environment: MUSL (the C library with bitcode in its archive), BUILTINS
# (compiler-rt's helpers), TARGET, and SERIAL_CONSOLE=1 where the image's
# console is a serial line. On PATH: the LLVM tools, ld.lld, mix, jq.
#
# For each command taken, <out>/<service>.<label>/ holds:
#   execs     one JSON object for each program the script starts
#   module.bc the interpreter specialized to the script
#   program   that module as a static executable
#   log       what mix said
# and <out>/scripts.json lists them.
set -euo pipefail
export LC_ALL=C
die() { echo "scripts: $*" >&2; exit 1; }

commands=$1 store_paths=$2 etc=$3 out=$4
work=$(mktemp -d)
mkdir -p "$out" "$work/interp"

# Every path of the image's store, and what the init provides beside it.
# (a directory's name ends in a slash)
while IFS= read -r sp; do find "$sp" -type d -printf '%p/\n' -o -print; done < "$store_paths" > "$work/files"
printf '%s\n' / /nix/ /nix/store/ /dev/null /etc/ /etc/passwd /etc/group >> "$work/files"

# The whole program an interpreter is: its own module and the C library's
# members it uses, as one module.
whole() {
  local interp=$1 dir
  dir=$work/interp/$(printf '%s' "$interp" | sha256sum | cut -c1-16)
  if [ ! -e "$dir/whole.bc" ]; then
    mkdir -p "$dir"
    llvm-objcopy --dump-section ".nxm_bitcode=$dir/own.bc" "$interp" /dev/null 2> /dev/null && [ -s "$dir/own.bc" ] \
      || die "$interp carries no bitcode"
    if llvm-objcopy --dump-section ".nxm_native=$dir/native" "$interp" /dev/null 2> /dev/null && [ -s "$dir/native" ]; then
      die "$interp has machine code without bitcode, which is not specialized yet"
    fi
    ld.lld -static --fat-lto-objects --lto-emit-llvm --lto-O0 --unresolved-symbols=ignore-all -o "$dir/whole.bc" \
      "$MUSL/lib/crt1.o" "$MUSL/lib/crti.o" "$dir/own.bc" "$MUSL/lib/libc.a" "$BUILTINS" "$MUSL/lib/crtn.o" \
      || die "$interp and the C library do not link into one module"
    # A shared library it names is no obstacle while nothing of the
    # program is bound to it (the toolchain names its unwinder for every
    # program). One it uses would have to be part of the module.
    # (_init and _fini are the start files', and every shared library has
    # its own.)
    llvm-nm --undefined-only "$dir/whole.bc" | awk '{ print $NF }' | grep -v -x -e _init -e _fini | sort -u > "$dir/undefined"
    local needed runpath lib found
    runpath=$(llvm-readelf -d "$interp" | sed -n 's/.*(RUNPATH).*\[\(.*\)\]/\1/p' | tr ':' ' ')
    while IFS= read -r needed; do
      case "$needed" in "" | libc.so | libc.musl-*.so.1 | ld-musl-*.so.1) continue ;; esac
      found=
      for lib in $runpath; do
        if [ -f "$lib/$needed" ]; then found=$lib/$needed; break; fi
      done
      [ -n "$found" ] || die "$interp names $needed, which is not on its RUNPATH"
      if llvm-nm -D --defined-only "$found" | awk '{ print $NF }' | sed 's/@.*//' | sort -u | comm -12 - "$dir/undefined" | grep -q .; then
        die "$interp uses $needed, and only the C library is linked in yet"
      fi
    done < <(llvm-readelf -d "$interp" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')
  fi
  echo "$dir/whole.bc"
}

rlimit_number() {
  case "$1" in
    CPU) echo 0 ;; FSIZE) echo 1 ;; DATA) echo 2 ;; STACK) echo 3 ;; CORE) echo 4 ;; RSS) echo 5 ;; NPROC) echo 6 ;;
    NOFILE) echo 7 ;; MEMLOCK) echo 8 ;; AS) echo 9 ;; LOCKS) echo 10 ;; SIGPENDING) echo 11 ;; MSGQUEUE) echo 12 ;;
    NICE) echo 13 ;; RTPRIO) echo 14 ;; RTTIME) echo 15 ;; *) die "resource limit $1 is not known" ;;
  esac
}

echo '[' > "$work/list"
first=1
n=$(jq length "$commands")
for ((i = 0; i < n; i++)); do
  cmd() { jq -r ".[$i] | $1" "$commands"; }
  file=$(cmd .file)
  [ -f "$file" ] || continue
  [ "$(head -c 2 "$file" | tr -d '\0')" = '#!' ] || continue
  read -r interp arg rest < <(head -n 1 "$file" | cut -c3-) || true
  [ -z "${rest:-}" ] || die "$file: more than one argument on its first line"
  name=$(cmd .service).$(cmd .label)
  dir=$out/$name
  mkdir -p "$dir"
  module=$(whole "$interp")

  # --run-commands: this runs in a build sandbox, so a command inside
  # $(...) can be run to learn what the script will read from it.
  args=(--run-commands --files "$work/files" --sealed-file "$file" --sealed-file "/etc/passwd=$etc/passwd" --execs "$dir/execs" --stats)
  mapfile -t env < <(cmd '.env[]')
  if [ "${#env[@]}" -eq 0 ]; then args+=(--no-env); fi
  for e in "${env[@]}"; do args+=(--env "$e"); done
  cwd=$(cmd '.cwd // "/"')
  uid=$(cmd .uid) gid=$(cmd .gid)
  # Who it runs as; its standard input is /dev/null, which is no terminal
  # and no socket; it has no controlling terminal; signals are as a new
  # program finds them.
  args+=(--cwd "$cwd" --sys "102=$uid" --sys "107=$uid" --sys "104=$gid" --sys "108=$gid"
    --sys 16:0=-25 --sys 52:0=-88 --path-result /dev/tty=-6 --signals-default)
  # Its output and errors go to the console. On a serial line nobody has
  # set a window size: asking for one succeeds and gives zeros.
  if [ -n "${SERIAL_CONSOLE:-}" ]; then
    args+=(--sys-out 16:1:21523=0:0000000000000000 --sys-out 16:2:21523=0:0000000000000000)
  fi
  nofile=
  while IFS=$'\t' read -r res soft hard; do
    [ -n "$res" ] || continue
    [ "$soft" = infinity ] && soft=inf
    [ "$hard" = infinity ] && hard=inf
    args+=(--rlimit "$(rlimit_number "$res")=$soft:$hard")
    [ "$res" = NOFILE ] && nofile=1
  done < <(cmd '.rlimits[] | @tsv')
  # The kernel's own limit on open files, where the unit sets none.
  [ -n "$nofile" ] || args+=(--rlimit 7=1024:4096)

  argv=("$interp")
  [ -z "${arg:-}" ] || argv+=("$arg")
  argv+=("$file")
  mapfile -t more < <(cmd '.argv[1:][]')
  argv+=("${more[@]}")

  echo "scripts: $name: $interp on $file" >&2
  # --complete: evaluation has to reach the interpreter's own end, with
  # nothing that could start a program left as the interpreter wrote it.
  MIX_PROGRESS=0 mix "$module" -o "$dir/module.bc" --complete "${args[@]}" -- "${argv[@]}" > "$dir/log" 2>&1 \
    || { grep '^mix: incomplete: ' "$dir/log" >&2 || tail -n 20 "$dir/log" >&2; die "$name: $file could not be specialized"; }
  [ -e "$dir/execs" ] || : > "$dir/execs"
  if jq -e 'select(.argv == null or .exists != true)' "$dir/execs" > /dev/null; then
    jq -c 'select(.argv == null or .exists != true) | {path, exists, argv}' "$dir/execs" >&2
    die "$name: $file starts a program that is not there, or with arguments that are not known when the image is built"
  fi

  opt -O2 "$dir/module.bc" -o "$work/opt.bc"
  # What is left of the entry function's stack slots goes to static
  # storage: a long script leaves more of them than a stack holds.
  mix-slots "$work/opt.bc" -o "$work/static.bc"
  if [ -z "${LINK_CC:-}" ]; then
    # A statically linked program of its own, which the image carries as
    # machine code.
    llc -O2 -filetype=obj -relocation-model=static "$work/static.bc" -o "$work/program.o"
    ld.lld -static --unresolved-symbols=ignore-all -o "$dir/program" "$MUSL/lib/crti.o" "$work/program.o" "$MUSL/lib/libc.a" "$BUILTINS" "$MUSL/lib/crtn.o"
  else
    # A program like any other of the package set: linked by the set's own
    # compiler driver, which leaves its bitcode in it, so that the
    # projection links it into the kernel with the rest. The specialized
    # module brings its own copy of the C library, already started as far
    # as the build could know; all of it is made private, and the one
    # name left is a main() that hands the specialized start the stack
    # the kernel made (argc sits just below argv[0]). The few routines the
    # C library has only as assembly come from its archive as they are.
    llvm-dis "$work/static.bc" -o - | grep -v '^module asm' > "$work/program.ll"
    {
      grep -m1 '^target datalayout' "$work/program.ll"
      grep -m1 '^target triple' "$work/program.ll"
      echo 'declare void @_start_c(ptr)'
      echo 'define i32 @main(i32 %argc, ptr %argv, ptr %envp) {'
      echo '  %sp = getelementptr i64, ptr %argv, i64 -1'
      echo '  call void @_start_c(ptr %sp)'
      echo '  unreachable'
      echo '}'
    } > "$work/main.ll"
    llvm-link "$work/program.ll" "$work/main.ll" -o "$work/both.bc"
    opt -passes='internalize,globaldce' -internalize-public-api-list=main "$work/both.bc" -o "$work/linked.bc"
    "$LINK_CC" -c -x ir "$work/linked.bc" -O1 -o "$work/linked.o"
    mkdir -p "$work/asm"
    # The second clone.lo of the archive is the assembly one.
    (cd "$work/asm" && llvm-ar x "$MUSL/lib/libc.a" restore.lo __set_thread_area.lo && llvm-ar xN 2 "$MUSL/lib/libc.a" clone.lo)
    "$LINK_CC" "$work/linked.o" "$work/asm/clone.lo" "$work/asm/restore.lo" "$work/asm/__set_thread_area.lo" -o "$dir/program"
    sections=$(llvm-readelf -S "$dir/program")
    case "$sections" in *nxm_bitcode*) ;; *) die "$name: the linked program carries no bitcode" ;; esac
  fi

  [ -n "$first" ] || echo ',' >> "$work/list"
  first=
  jq -c -s --arg name "$name" --arg file "$file" --arg interp "$interp" \
    --arg argument "${arg:-}" \
    '{name: $name, script: $file, interpreter: $interp, argument: (if $argument == "" then null else $argument end), runs: map({path, argv})}' \
    "$dir/execs" >> "$work/list"
done
echo ']' >> "$work/list"
jq . "$work/list" > "$out/scripts.json"
