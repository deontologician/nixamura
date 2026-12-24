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
if [ $# -ge 1 ] && [ "${1:0:1}" != "@" ]; then
  nxm_first=() nxm_rest=()
  while [ $# -gt 0 ]; do
    if [ "$1" = -idirafter ] && [ "${2:-}" = "$libc_include" ]; then
      nxm_first=(-idirafter "$2")
      shift 2
      continue
    fi
    nxm_rest+=("$1")
    shift
  done
  set -- "${nxm_first[@]}" "${nxm_rest[@]}"
fi
