# The linker of the source-form toolchain (nix/bitcode.nix puts a shebang,
# PATH and the @...@ paths in front of this).
#
# It links twice. The first link is the ordinary one: a static executable
# that runs, so that a package's build can run what it builds. The second
# makes the same program as one LLVM bitcode module against the C library
# whose system calls are calls into the kernel, and stores it in the
# executable:
#
#   .nxm_entry    the module's one visible symbol
#   .nxm_bitcode  the module
#   .nxm_native   the C library routines that stay assembly
#   .nxm_error    why the module cannot be linked into an image, if so
#
# The second link never fails the build: configure scripts link things that
# were never meant to end up in an image. An executable that reaches a
# closure with .nxm_error fails the image build instead (nixamura programs).
set -u

"$lld" "$@" || exit $?

out=a.out
executable=1
previous=
for arg in "$@"; do
  case "$previous" in -o) out=$arg ;; esac
  case "$arg" in
    -r | --relocatable | -shared | --shared | -pie | --pie) executable=0 ;;
  esac
  previous=$arg
done
[ "$executable" = 1 ] && [ -f "$out" ] && [ ! -L "$out" ] || exit 0
# ET_EXEC only.
[ "$(od -An -tu2 -j16 -N2 "$out" | tr -d ' ')" = 2 ] || exit 0

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
refuse() { printf '%s\n' "$*" >> "$work/error"; }

hash=$(sha256sum < "$out" | cut -c1-32)
base=$(basename "$out" | tr -c 'A-Za-z0-9_\n' '_' | cut -c1-40)
entry=nxm_prog_${hash}_${base}
printf '%s\n' "$entry" > "$work/entry"

module() {
  clang $cflags -DNXM_ENTRY="$entry" -c "$direct/nixamura/start.c" -o "$work/start.o" || return 1
  local args=() skip=
  for arg in "$@"; do
    if [ -n "$skip" ]; then skip=; continue; fi
    case "$arg" in
      -o | -e | --entry) skip=1 ;;
      */crt1.o | */crti.o | */crtn.o | */clang_rt.crtbegin*.o | */clang_rt.crtend*.o) ;;
      *) args+=("$arg") ;;
    esac
  done
  "$lld" --lto-emit-llvm -e "$entry" --unresolved-symbols=ignore-all \
    -L"$direct/lib" "$work/start.o" "${args[@]}" -o "$work/merged.bc" || return 1
  opt -passes=internalize -internalize-public-api-list="$entry" "$work/merged.bc" -o "$work/internal.bc" || return 1
  llvm-nm --defined-only "$work/internal.bc" | awk '{ print $NF }' | grep -vx "$entry" | sort -u > "$work/own"
  llvm-dis -o - "$work/internal.bc" \
    | nixamura ir-program "nxmp_$(printf %s "$hash" | cut -c1-12)_" "$work/own" > "$work/module.ll" || return 1
  llvm-as "$work/module.ll" -o "$work/module.bc" || return 1
}

if module "$@" 2> "$work/log"; then
  # What the module needs from outside: the kernel's nxm_sys() and the
  # routines of the native object. Anything else would be an undefined
  # symbol in the kernel's link.
  llvm-nm --defined-only --extern-only "$direct/nixamura/native.o" | awk '{ print $3 }' > "$work/provided"
  echo nxm_sys >> "$work/provided"
  llvm-nm --undefined-only "$work/module.bc" | awk '$1 == "U" { print $2 }' | sort -u > "$work/wanted"
  missing=$(grep -vxFf "$work/provided" "$work/wanted" | tr '\n' ' ')
  [ -z "$missing" ] || refuse "it needs symbols that neither it nor the kernel provides: $missing"
  visible=$(llvm-nm --defined-only --extern-only "$work/module.bc" | awk '{ print $3 }' | grep -vx "$entry" | tr '\n' ' ')
  [ -z "$visible" ] || refuse "its module leaves more than the entry point visible: $visible"
  if grep -qE '^@[^ ]+ = .*\bthread_local\b' "$work/module.ll"; then
    refuse "it has thread-local variables, which a program linked into the image cannot have yet: $(grep -E '^@[^ ]+ = .*\bthread_local\b' "$work/module.ll" | sed 's/ = .*//' | head -5 | tr '\n' ' ')"
  fi
  # Writable data must be in the sections that are copied per address
  # space (userland/pdata.h); clang records them as attributes.
  shared=$(awk '
    /^attributes #[0-9]+ = / {
      if ($0 ~ /"bss-section"="\.nxm_pbss"/ && $0 ~ /"data-section"="\.nxm_pdata"/)
        placed[$2] = 1
      next
    }
    # Only the words before the type say whether it is writable; "global"
    # also turns up inside string constants.
    /^@[^ ]+ = ([a-z_()0-9]+ )*global / && $0 !~ /^@[^ ]+ = (external|extern_weak) / && $0 !~ /^@llvm\./ {
      if (match($0, / #[0-9]+(,|$)/)) {
        group = substr($0, RSTART + 1, RLENGTH - 1); sub(/,$/, "", group)
        wants[NR] = group
      } else {
        wants[NR] = "none"
      }
      name[NR] = $1
    }
    END { for (n in wants) if (!(wants[n] in placed)) printf "%s ", name[n] }' "$work/module.ll")
  [ -z "$shared" ] || refuse "it has writable data outside the per-process sections (built without the toolchain's flags?): $(printf %s "$shared" | cut -c1-400)"
else
  refuse "its bitcode module could not be linked: $(tail -c 2000 "$work/log")"
fi

sections=(--add-section ".nxm_entry=$work/entry")
if [ -f "$work/module.bc" ]; then
  sections+=(--add-section ".nxm_bitcode=$work/module.bc" --add-section ".nxm_native=$direct/nixamura/native.o")
fi
if [ -f "$work/error" ]; then
  sections+=(--add-section ".nxm_error=$work/error")
fi
llvm-objcopy "${sections[@]}" "$out" || true
exit 0
