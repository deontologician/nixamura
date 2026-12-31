# Put in front of source/cc.sh in the glibc set's compiler: a plain -Werror
# does not make errors of this compiler's own warnings.
#
# Packages of the ordinary set are written and tested against GCC. One
# that compiles with -Werror has made GCC's warnings fatal, and has never
# seen this compiler's: libutp stops at -Wstrict-prototypes, doctest at
# -Wthread-safety-negative, zeroc-ice at
# -Wdeprecated-copy-with-user-provided-dtor, each in code GCC accepts in
# silence. -Wno-error after the package's flags takes the plain -Werror
# back and leaves every -Werror=<name> the package gave as it is.
#
# (With the rule libutp and zeroc-ice build, and transmission with them.
# rspamd and murmur then stop elsewhere, in code this compiler refuses
# whatever the flags.)
#
# What stays an error is what a build's probes use -Werror to ask: whether
# this compiler knows a flag, an option or an attribute at all.
# (Not -Wunused-command-line-argument: the set's compiler is given
# link-time arguments on every command, -rtlib and --unwindlib among
# them, and has that warning off for it. Naming it here turned it back
# on, and xz's "is -Werror usable" test, the set's first package, said
# no.)
werror_back=(
  -Wno-error
  -Werror=unknown-warning-option
  -Werror=ignored-optimization-argument
  -Werror=unknown-attributes
  -Werror=ignored-attributes
)
if [ $# -eq 1 ] && [ "${1:0:1}" = "@" ] && [ -f "${1:1}" ]; then
  # The wrapper's response file: one shell-quoted argument a line.
  werror=
  while IFS= read -r line; do
    case "$line" in -Werror | "'-Werror'" | '"-Werror"') werror=1 ;; esac
  done < "${1:1}"
  if [ -n "$werror" ]; then
    werror_file=$("$coreutils/mktemp" "${TMPDIR:-/tmp}/cc-werror.XXXXXX")
    trap '"$coreutils/rm" -f "$werror_file" ${libc_first:+"$libc_first"}' EXIT
    { "$coreutils/cat" "${1:1}"; printf '%s\n' "${werror_back[@]}"; } > "$werror_file"
    set -- "@$werror_file"
  fi
else
  for a in "$@"; do
    if [ "$a" = -Werror ]; then
      set -- "$@" "${werror_back[@]}"
      break
    fi
  done
fi
