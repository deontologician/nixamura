# In front of ld.sh in the glibc set (source/default.nix).
#
# A link that names libstdc++ where there is none is given libc++ by ld.sh.
# nixpkgs' linker wrapper, which runs before this script, puts the
# directory of each shared library a link names on the run path of the
# result; it looked for libstdc++, found nothing, and added nothing. So
# the result runs only where something else names that directory, and a
# configure script that compiles a test program with -lstdc++ and runs it
# (jemalloc's does, to learn the size of a pointer) reads the failure to
# start as its answer. Here the directory is added where the name is
# changed.
libcxx_rpath=()
libcxx_previous=
for libcxx_arg in "$@"; do
  libcxx_dir=
  case "$libcxx_previous" in -L | --library-path) libcxx_dir=$libcxx_arg ;; esac
  case "$libcxx_arg" in -L?*) libcxx_dir=${libcxx_arg#-L} ;; --library-path=*) libcxx_dir=${libcxx_arg#--library-path=} ;; esac
  libcxx_previous=$libcxx_arg
  [ -n "$libcxx_dir" ] || continue
  if [ -e "$libcxx_dir/libstdc++.so" ] || [ -e "$libcxx_dir/libstdc++.a" ]; then libcxx_rpath=(); break; fi
  if [ ${#libcxx_rpath[@]} -eq 0 ] && [ -e "$libcxx_dir/libc++.so" ]; then libcxx_rpath=(-rpath "$libcxx_dir"); fi
done
if [ ${#libcxx_rpath[@]} -ne 0 ]; then
  for libcxx_arg in "$@"; do
    if [ "$libcxx_arg" = -lstdc++ ]; then set -- "$@" "${libcxx_rpath[@]}"; break; fi
  done
fi
unset libcxx_rpath libcxx_previous libcxx_arg libcxx_dir

