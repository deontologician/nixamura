# The linker proper of the native glibc set (source/default.nix puts a
# shebang, PATH and `lld=` in front of this): ld.lld, and then one check
# that GNU ld makes and ld.lld mostly does not.
#
# A shared library may need a name that the program linked against it is
# to define (libfl's main calls the program's yylex). GNU ld refuses to
# link a program that leaves such a name undefined. ld.lld refuses only if
# every library that library itself needs was also named in the link,
# which is rarely so. A configure script that asks "is yywrap in -lfl?" by
# linking a test program is then told yes where nixpkgs' own build is told
# no, the package links the library, and the program made does not start:
# its loader looks the name up at once and finds nothing (at's atd).
#
# So after a link of an executable, the libraries its libraries need are
# found as the loader would find them, and the link is done once more with
# those named too (as needed, so that they change nothing), into a file
# that is thrown away. Only ld.lld's own complaint about a name a shared
# library needs fails the link.
"$lld" "$@" || exit $?

nxm_out=a.out
nxm_previous=
nxm_dirs=()
for nxm_arg in "$@"; do
  case "$nxm_previous" in
    -o) nxm_out=$nxm_arg ;;
    -L | --library-path) nxm_dirs+=("$nxm_arg") ;;
  esac
  case "$nxm_arg" in
    -shared | --shared | -r | --relocatable | -Bshareable | --version | -v | --help) exit 0 ;;
    --output=*) nxm_out=${nxm_arg#--output=} ;;
    -L?*) nxm_dirs+=("${nxm_arg#-L}") ;;
    --library-path=*) nxm_dirs+=("${nxm_arg#--library-path=}") ;;
  esac
  nxm_previous=$nxm_arg
done
[ -f "$nxm_out" ] || exit 0

# Every shared library the result would load, by the run paths and then
# the directories of the link.
nxm_queue=("$nxm_out")
nxm_libs=()
nxm_seen=" "
while [ ${#nxm_queue[@]} -gt 0 ]; do
  nxm_file=${nxm_queue[0]}
  nxm_queue=("${nxm_queue[@]:1}")
  nxm_dynamic=$(llvm-readelf -d "$nxm_file" 2> /dev/null) || continue
  nxm_paths=$(printf '%s\n' "$nxm_dynamic" | sed -n 's/.*(RUNPATH).*\[\(.*\)\]/\1/p; s/.*(RPATH).*\[\(.*\)\]/\1/p' | tr ':' '\n')
  for nxm_name in $(printf '%s\n' "$nxm_dynamic" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'); do
    case "$nxm_seen" in *" $nxm_name "*) continue ;; esac
    nxm_seen="$nxm_seen$nxm_name "
    nxm_found=
    while IFS= read -r nxm_dir; do
      [ -n "$nxm_dir" ] && [ -f "$nxm_dir/$nxm_name" ] || continue
      nxm_found=$nxm_dir/$nxm_name
      break
    done < <(printf '%s\n' "$nxm_paths" "${nxm_dirs[@]}")
    # One that is not found leaves the check as ld.lld had it.
    [ -n "$nxm_found" ] || exit 0
    nxm_libs+=("$nxm_found")
    nxm_queue+=("$nxm_found")
  done
done
[ ${#nxm_libs[@]} -gt 0 ] || exit 0

nxm_tmp=$(mktemp -d) || exit 0
if ! "$lld" "$@" --as-needed "${nxm_libs[@]}" --no-as-needed -o "$nxm_tmp/out" 2> "$nxm_tmp/err" \
  && grep -q 'disallowed by --no-allow-shlib-undefined' "$nxm_tmp/err"; then
  grep -B1 'disallowed by --no-allow-shlib-undefined' "$nxm_tmp/err" >&2
  rm -rf "$nxm_tmp" "$nxm_out"
  exit 1
fi
rm -rf "$nxm_tmp"
exit 0
