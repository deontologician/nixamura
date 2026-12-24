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
# With COMMANDS_DIR set (and LINK_CC), each program a compiled script
# starts is specialized to the arguments and environment it is started
# with, and put in that directory: see commands() below. With
# CALL_COMMANDS=1 as well (and EXEC_CALL_C, the file exec-call.c), the
# specialized programs are also made parts of the compiled script, which
# enters them in its own process where it would have started the file.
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

# The members of the C library's archive that are assembly alone (they
# have no bitcode, so no specialized module holds them), as an archive.
assembly() {
  local dir=$work/assembly member n sections
  if [ ! -e "$dir/assembly.a" ]; then
    mkdir -p "$dir/members"
    declare -A count=()
    while IFS= read -r member; do
      n=$((${count[$member]:-0} + 1))
      count[$member]=$n
      (cd "$dir/members" && llvm-ar xN "$n" "$MUSL/lib/libc.a" "$member" && mv "$member" "$n.$member")
      sections=$(llvm-readelf -S "$dir/members/$n.$member")
      case "$sections" in *' .llvm.lto '*) mv "$dir/members/$n.$member" "$dir/members/$n.$member.bitcode" ;; esac
    done < <(llvm-ar t "$MUSL/lib/libc.a")
    llvm-ar rcs "$dir/assembly.a" "$dir"/members/*.lo
  fi
  echo "$dir/assembly.a"
}

# linked_program <module> <out> <file listing native objects>: a program
# like any other of the package set, linked by the set's own compiler
# driver, which leaves its bitcode in it, so that the projection links it
# into the kernel with the rest. The specialized module brings its own
# copy of the C library, already started as far as the build could know;
# all of it is made private, and the one name left is a main() that hands
# the specialized start the stack the kernel made (argc sits just below
# argv[0]). The routines the C library has only as assembly come from
# its archive as they are.
linked_program() {
  local module=$1 out=$2 natives=$3 execs=${4:-} w
  w=$(mktemp -d -p "$work")
  llvm-dis "$module" -o - | grep -v '^module asm' > "$w/program.ll"
  {
    grep -m1 '^target datalayout' "$w/program.ll"
    grep -m1 '^target triple' "$w/program.ll"
    echo 'declare void @_start_c(ptr)'
    echo 'define i32 @main(i32 %argc, ptr %argv, ptr %envp) {'
    echo '  %sp = getelementptr i64, ptr %argv, i64 -1'
    echo '  call void @_start_c(ptr %sp)'
    echo '  unreachable'
    echo '}'
  } > "$w/main.ll"
  local objects=() object parts=()
  mapfile -t objects < "$natives"
  if [ -n "$execs" ]; then
    # CALL_COMMANDS: the specialized programs this one starts become
    # parts of it. mix.exec.<name>, which the module calls before it
    # starts the file of that name, enters the part (exec-call.c) or,
    # where the program was not specialized, returns.
    local h shared k again
    {
      grep -m1 '^target datalayout' "$w/program.ll"
      grep -m1 '^target triple' "$w/program.ll"
      echo 'declare void @mix_exec_enter(ptr, ptr, ptr)'
      echo 'declare void @mix.v.commit(ptr)'
    } > "$w/thunks.ll"
    while IFS= read -r h; do
      if [ -e "$work/calls/$h.bc" ]; then
        # Names the part shares with its objects without bitcode get a
        # prefix on both sides: two parts may hold the same library.
        : > "$w/$h.shared"
        k=0
        while IFS= read -r object; do
          [ -n "$object" ] || continue
          {
            llvm-nm --defined-only --extern-only "$object" | awk '{ print $NF }'
            llvm-nm --undefined-only "$object" | awk '{ print $NF }' | sort -u \
              | comm -12 - <(llvm-nm --defined-only "$work/calls/$h.bc" | awk '{ print $NF }' | sort -u)
          } >> "$w/$h.shared"
        done < "$work/calls/$h.natives"
        sort -u -o "$w/$h.shared" "$w/$h.shared"
        awk -v p="c${h}_" '{ print $1 " " p $1 }' "$w/$h.shared" > "$w/$h.redefine"
        while IFS= read -r object; do
          [ -n "$object" ] || continue
          k=$((k + 1))
          llvm-objcopy --redefine-syms="$w/$h.redefine" "$object" "$w/$h.$k.o" || return 1
          objects+=("$w/$h.$k.o")
        done < "$work/calls/$h.natives"
        # A child that shares its parent's memory (mix --vfork) may enter
        # the part where the parent can put back all it changes: its
        # variables (mix-part --share makes the function that does, and
        # leaves it out where the part asks for what cannot be put back)
        # and what it maps. Objects without bitcode are outside that:
        # they may have no variables (tables that are only relocated are none),
        # and may make no system call that
        # holds for a whole address space or whose number cannot be read.
        mix-part "$work/calls/$h.bc" -o "$w/$h.part.bc" --entry "mix.cmd.$h" --prefix "c${h}_" --names "$w/$h.shared" \
          --share "mix.reset.$h" 2> "$w/$h.share" || { cat "$w/$h.share" >&2; return 1; }
        cat "$w/$h.share" >&2
        parts+=("$w/$h.part.bc")
        again=null
        if grep -q 'put back by' "$w/$h.share" && natives_share "$work/calls/$h.natives"; then
          again="@\"mix.reset.$h\""
          echo "declare void @\"mix.reset.$h\"()" >> "$w/thunks.ll"
        fi
        echo "scripts: command $h in shared memory: $([ "$again" = null ] && echo no || echo yes)" >&2
        {
          echo "declare void @\"mix.cmd.$h\"(ptr)"
          echo "define void @\"mix.exec.$h\"(i64 %argv, i64 %envp) {"
          echo "  call void @mix.v.commit(ptr $again)"
          echo '  %a = inttoptr i64 %argv to ptr'
          echo '  %e = inttoptr i64 %envp to ptr'
          echo "  call void @mix_exec_enter(ptr @\"mix.cmd.$h\", ptr %a, ptr %e)"
          echo '  ret void'
          echo '}'
        } >> "$w/thunks.ll"
      else
        echo "define void @\"mix.exec.$h\"(i64 %argv, i64 %envp) { ret void }" >> "$w/thunks.ll"
      fi
    done < <(jq -r 'select(.as != null) | .as | split("/") | last' "$execs" | sort -u)
    # (The set's compiler also puts a copy of the module into it, for
    # the object file it expects to write; the function alone is taken.)
    NIX_HARDENING_ENABLE= "$LINK_CC" -x c -O2 -ffreestanding -fno-stack-protector -emit-llvm -c "$EXEC_CALL_C" -o "$w/enter.whole.bc" || return 1
    llvm-extract --func=mix_exec_enter "$w/enter.whole.bc" -o "$w/enter.bc" || return 1
    parts+=("$w/thunks.ll" "$w/enter.bc")
  fi
  llvm-link "$w/program.ll" "$w/main.ll" "${parts[@]}" -o "$w/both.bc" || return 1
  # main stays a name, and so does what the objects without bitcode
  # refer to.
  echo main > "$w/names"
  for object in "${objects[@]}" "$(assembly)"; do
    llvm-nm --undefined-only "$object" 2> /dev/null | awk 'NF >= 2 { print $NF }' >> "$w/names"
  done
  opt -passes='internalize,globaldce' -internalize-public-api-file="$w/names" "$w/both.bc" -o "$w/linked.bc" || return 1
  "$LINK_CC" -c -x ir "$w/linked.bc" -O1 -o "$w/linked.o" || return 1
  "$LINK_CC" "$w/linked.o" "${objects[@]}" "$(assembly)" -o "$out" || return 1
  local sections
  sections=$(llvm-readelf -S "$out")
  case "$sections" in *nxm_bitcode*) return 0 ;; *) return 1 ;; esac
}

# natives_share <file listing objects without bitcode>: whether a part
# that links them may be entered in shared memory.
natives_share() {
  local object number
  while IFS= read -r object; do
    [ -n "$object" ] || continue
    if llvm-readelf -S --wide "$object" | sed 's/^ *\[ *[0-9]*\]//' \
        | awk '($2 == "PROGBITS" || $2 == "NOBITS") && $1 !~ /^\.data\.rel\.ro/ { if ($7 ~ /W/ && $7 ~ /A/ && $5 !~ /^0+$/) bad = 1 } END { exit !bad }'; then
      echo "scripts: $object has variables of its own" >&2
      return 1
    fi
    while IFS= read -r number; do
      case "$number" in
        open*) echo "scripts: $object: $number" >&2; return 1 ;;
        30 | 151 | 152 | 154 | 206 | 323 | 324) echo "scripts: $object makes system call $number" >&2; return 1 ;;
      esac
    done < <(llvm-objdump -d --no-show-raw-insn "$object" | nixamura source-syscalls native)
  done < "$1"
  return 0
}

# command_module <program>: the whole program a command is, for the
# specializer: its own module, those of the shared libraries it names
# (each with all but what it exports made private, as it is when loaded),
# and the C library's members they use. Prints the module's file; beside
# it "natives" lists the objects of those files that have no bitcode,
# which are linked to the result as they are. Fails, with the reason on
# standard error, where a file carries no bitcode.
command_module() {
  local prog=$1 dir
  dir=$work/command/$(printf '%s' "$prog" | sha256sum | cut -c1-16)
  if [ ! -e "$dir/tried" ]; then
    mkdir -p "$dir"
    : > "$dir/tried"
    : > "$dir/natives"
    (
      set -e
      llvm-objcopy --dump-section ".nxm_bitcode=$dir/own.bc" "$prog" /dev/null 2> /dev/null && [ -s "$dir/own.bc" ] \
        || { echo "$prog carries no bitcode" >&2; exit 1; }
      if llvm-objcopy --dump-section ".nxm_native=$dir/own.o" "$prog" /dev/null 2> /dev/null && [ -s "$dir/own.o" ]; then
        echo "$dir/own.o" >> "$dir/natives"
      fi
      # The libraries it names, and those they name.
      echo "$prog" > "$dir/queue"
      : > "$dir/seen"
      modules=()
      wanted=()
      k=0
      while IFS= read -r file; do
        runpath=$(llvm-readelf -d "$file" | sed -n 's/.*(RUNPATH).*\[\(.*\)\]/\1/p' | tr ':' ' ')
        while IFS= read -r needed; do
          case "$needed" in "" | libc.so | libc.musl-*.so.1 | ld-musl-*.so.1) continue ;; esac
          found=
          for lib in $runpath; do
            if [ -f "$lib/$needed" ]; then found=$(readlink -f "$lib/$needed"); break; fi
          done
          [ -n "$found" ] || { echo "$file names $needed, which is not on its RUNPATH" >&2; exit 1; }
          grep -q -x -F "$found" "$dir/seen" && continue
          echo "$found" >> "$dir/seen"
          echo "$found" >> "$dir/queue"
          k=$((k + 1))
          have=
          : > "$dir/lib$k.wanted"
          if llvm-objcopy --dump-section ".nxm_native=$dir/lib$k.o" "$found" /dev/null 2> /dev/null && [ -s "$dir/lib$k.o" ]; then
            echo "$dir/lib$k.o" >> "$dir/natives"
            # What its machine code refers to stays a name.
            llvm-nm --undefined-only "$dir/lib$k.o" | awk '{ print $NF }' > "$dir/lib$k.wanted"
            while IFS= read -r name; do wanted+=(-u "$name"); done < "$dir/lib$k.wanted"
            have=1
          fi
          if llvm-objcopy --dump-section ".nxm_bitcode=$dir/lib$k.raw.bc" "$found" /dev/null 2> /dev/null && [ -s "$dir/lib$k.raw.bc" ]; then
            llvm-nm -D --defined-only "$found" | awk '{ print $NF }' | sed 's/@.*//' | sort -u - "$dir/lib$k.wanted" > "$dir/lib$k.exports"
            opt -passes=internalize -internalize-public-api-file="$dir/lib$k.exports" "$dir/lib$k.raw.bc" -o "$dir/lib$k.bc"
            modules+=("$dir/lib$k.bc")
            have=1
          fi
          [ -n "$have" ] || { echo "$found carries no bitcode" >&2; exit 1; }
        done < <(llvm-readelf -d "$file" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')
      done < "$dir/queue"
      # (-L: a module can name a library of the C library's for the
      # linker to add, such as pthread.)
      ld.lld -static --fat-lto-objects --lto-emit-llvm --lto-O0 --unresolved-symbols=ignore-all -L "$MUSL/lib" -o "$dir/linking.bc" \
        "${wanted[@]}" "$MUSL/lib/crt1.o" "$MUSL/lib/crti.o" "$dir/own.bc" "${modules[@]}" "$MUSL/lib/libc.a" "$BUILTINS" "$MUSL/lib/crtn.o"
      mv "$dir/linking.bc" "$dir/whole.bc"
    ) || return 1
  fi
  [ -s "$dir/whole.bc" ] || return 1
  echo "$dir/whole.bc"
}

# commands <execs> <uid> <gid>: for each program a compiled script starts
# with a known file, arguments and environment, the program specialized to
# them, at the name the script starts it under (mix --exec-dir). The
# specialized program checks at its start that it was given those, and is
# the program as written where it was not. A program that cannot be
# specialized (a script, a file without bitcode, one the specializer does
# not get through in COMMAND_TIMEOUT seconds) is at that name as a link to
# itself; commands.tsv says which and why.
commands() {
  local execs=$1 uid=$2 gid=$3 rec as path real module reason log
  mkdir -p "$COMMANDS_DIR"
  while IFS= read -r rec; do
    as=$(jq -r .as <<< "$rec")
    [ ! -e "$as" ] && [ ! -L "$as" ] || continue
    path=$(jq -r .path <<< "$rec")
    real=$(readlink -f "$path")
    local argv=() env=() cargs=()
    mapfile -d '' -t argv < <(jq -j '.argv[] | ., "\u0000"' <<< "$rec")
    mapfile -d '' -t env < <(jq -j '.env[] | ., "\u0000"' <<< "$rec")
    cargs=(--sys "102=$uid" --sys "107=$uid" --sys "104=$gid" --sys "108=$gid" --stats)
    if [ "${#env[@]}" -eq 0 ]; then cargs+=(--no-env); fi
    for e in "${env[@]}"; do cargs+=(--env "$e"); done
    log=$work/command.log
    reason=
    if [ "$(head -c 4 "$real" | tr -d '\0')" != $'\177ELF' ]; then
      reason="not a program"
    elif ! module=$(command_module "$real" 2> "$log"); then
      reason=$(tail -n 1 "$log")
    elif ! MIX_WORTH=600 MIX_PROGRESS=0 timeout "${COMMAND_TIMEOUT:-900}" mix "$module" -o "$work/command.bc" "${cargs[@]}" -- "${argv[@]}" > "$log" 2>&1; then
      reason="not specialized: $(tail -n 1 "$log")"
    elif ! { opt -O2 "$work/command.bc" -o "$work/command.opt.bc" && mix-slots "$work/command.opt.bc" -o "$work/command.static.bc" \
        && linked_program "$work/command.static.bc" "$as" "$(dirname "$module")/natives"; } > "$log" 2>&1; then
      reason="not built: $(tail -n 1 "$log")"
    fi
    if [ -n "$reason" ]; then
      [ ! -e "$as" ] || mv "$as" "$work/failed.$RANDOM"
      ln -s "$path" "$as"
    elif [ -n "${CALL_COMMANDS:-}" ]; then
      mkdir -p "$work/calls"
      cp "$work/command.static.bc" "$work/calls/$(basename "$as").bc"
      cp "$(dirname "$module")/natives" "$work/calls/$(basename "$as").natives"
    fi
    printf '%s\t%s\t%s\t%s\n' "$(basename "$as")" "${reason:-specialized}" "$path" "${argv[*]}" >> "$COMMANDS_DIR/commands.tsv"
    echo "scripts: command ${argv[*]}: ${reason:-specialized}" >&2
  done < <(jq -c 'select(.as != null)' "$execs")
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
  # The programs it starts are started in their specialized form.
  if [ -n "${COMMANDS_DIR:-}" ]; then args+=(--exec-dir "$COMMANDS_DIR"); fi
  if [ -n "${CALL_COMMANDS:-}" ]; then args+=(--exec-call); fi
  # A fork whose child only starts a program, and whose parent only
  # waits for it, is made with vfork (../mix/src/hold.c).
  if [ -z "${COPY_FORKS:-}" ]; then args+=(--vfork); fi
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

  # From a fork to the wait for that child, SIGCHLD is held: the
  # interpreter then finds the child at the wait, as the specializer took
  # it to, and not already collected by its handler (after $(...), where
  # it reads the child's output first). A CHLD trap runs no earlier than
  # the next wait for it.
  args+=(--hold-sigchld)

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

  if [ -n "${COMMANDS_DIR:-}" ]; then
    commands "$dir/execs" "$uid" "$gid"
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
    linked_program "$work/static.bc" "$dir/program" /dev/null "${CALL_COMMANDS:+$dir/execs}" || die "$name: the linked program carries no bitcode"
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
