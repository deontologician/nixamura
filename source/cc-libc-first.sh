# Put in front of source/cc.sh in the glibc set's compiler: the C library's
# headers are searched before any directory a package names with
# -idirafter.
#
# GCC, which packages are written against, has the C library's include
# directory built in as a system directory, ahead of every -idirafter.
# nixpkgs' clang wrapper names it with -idirafter itself, after the
# package's own flags. A package that keeps stand-in headers for systems
# without the real ones and adds them with -idirafter (vsftpd's dummyinc
# has an empty sys/prctl.h) then gets its stand-ins on a system that has
# the real ones.
# (nixpkgs' wrapper adds its own after this script has run; a directory
# named twice is searched where it is named first.)
if [ $# -eq 1 ] && [ "${1:0:1}" = "@" ] && [ -f "${1:1}" ]; then
  # The wrapper's response file (one argument a line), which is how it
  # passes everything where the compiler takes one: a copy with the two
  # arguments first.
  libc_first=$("$coreutils/mktemp" "${TMPDIR:-/tmp}/cc-libc-first.XXXXXX")
  trap '"$coreutils/rm" -f "$libc_first"' EXIT
  { echo -idirafter; echo "$libc_include"; "$coreutils/cat" "${1:1}"; } > "$libc_first"
  set -- "@$libc_first"
elif [ $# -ge 1 ]; then
  set -- -idirafter "$libc_include" "$@"
fi
