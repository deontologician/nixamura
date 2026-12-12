# Programs in source form.
#
# A program built here is one LLVM bitcode module holding the program and
# its C library, with a single entry point left visible. The file that
# would have been its executable is that module. The image build links it
# into the kernel (`nixamura programs`, kernel/nixamura/builtin.c) and the
# program makes system calls as function calls (kernel/nixamura/direct.c).
#
# The C library is musl, built the same way: to bitcode, with the kernel's
# code model, and with its system-call primitive turned into a call to
# nxm_sys(). Its few routines that only exist as assembly are assembled
# once into a native object that every program shares.
{
  pkgs,
  lib,
  llvm,
  tools,
}:
let
  clang = llvm.clang-unwrapped;
  resourceDir = "${lib.getLib clang}/lib/clang/${lib.versions.major llvm.release_version}";
  toolPath = lib.makeBinPath [
    clang
    llvm.lld
    llvm.llvm
    tools
  ];
  # The kernel's code model, so that one link can hold both; no red zone,
  # because kernel code runs between a program's frames and an interrupt's.
  #
  # pdata.h sends writable data to sections of its own; see the file.
  cflags = "-resource-dir ${resourceDir} -flto -O2 -mcmodel=kernel -fno-pic -fno-pie -mno-red-zone -fno-stack-protector -include ${../userland/pdata.h}";
in
rec {
  musl = pkgs.stdenvNoCC.mkDerivation {
    pname = "nixamura-musl-bitcode";
    inherit (pkgs.musl) version src;
    dontFixup = true;
    postPatch = ''
      cp ${../userland/syscall_arch.h} arch/x86_64/syscall_arch.h
      # A crash must not be `hlt`: in ring 0 that only waits for an interrupt.
      sed -i 's/"hlt"/"ud2"/' arch/x86_64/atomic_arch.h
      grep -q '"ud2"' arch/x86_64/atomic_arch.h
      # Assembly versions of what C can do, or of what must go through
      # nxm_sys(); the generic C sources take their place.
      rm src/string/x86_64/*.s src/math/x86_64/*.s src/process/x86_64/vfork.s
      rm src/thread/x86_64/__set_thread_area.s
      cp ${../userland/set_thread_area.c} src/thread/x86_64/__set_thread_area.c
      # No stack protector: its two symbols would be shared by every program.
      rm src/env/__stack_chk_fail.c
      # Called from sigsetjmp.s, so it has to be in the native object.
      rm src/signal/sigsetjmp_tail.c
      cp ${../userland/sigsetjmp_tail.s} src/signal/x86_64/sigsetjmp_tail.s
    '';
    configurePhase = ''
      export PATH=${toolPath}:$PATH
      ./configure --disable-shared --prefix=$out \
        CC="clang" AR=llvm-ar RANLIB=llvm-ranlib CFLAGS="${cflags}"
    '';
    buildPhase = ''
      make -j$NIX_BUILD_CORES
    '';
    installPhase = ''
      make install
      # What stays assembly: stateless routines with no call back into C.
      mkdir -p $out/nixamura
      for s in src/fenv/x86_64/fenv.s src/setjmp/x86_64/setjmp.s src/setjmp/x86_64/longjmp.s \
               src/signal/x86_64/sigsetjmp.s src/signal/x86_64/sigsetjmp_tail.s \
               src/signal/x86_64/restore.s \
               src/thread/x86_64/clone.s src/thread/x86_64/__unmapself.s; do
        clang -c "$s" -o "native-$(basename "$s" .s).o"
      done
      ld.lld -r -o $out/nixamura/native.o native-*.o
      cp ${../userland/start.c} $out/nixamura/start.c
    '';
  };

  # Build one C source file into a program in bitcode form at
  # $out/bin/<name>. Fails if the module needs anything but nxm_sys() and
  # the shared native object.
  mkProgram =
    {
      name,
      src,
      extraCflags ? "",
    }:
    assert builtins.match "[A-Za-z0-9_]+" name != null;
    pkgs.runCommand "nixamura-program-${name}" { } ''
      export PATH=${toolPath}:$PATH
      cf="${cflags} -nostdinc -isystem ${musl}/include -isystem ${resourceDir}/include"
      entry=nxm_prog_$(basename $out | cut -c1-32)_${name}
      mkdir -p $out/bin $out/nixamura
      clang $cf -DNXM_ENTRY=$entry -c ${musl}/nixamura/start.c -o start.o
      clang $cf ${extraCflags} -c ${src} -o program.o
      ld.lld --lto-emit-llvm -static -e $entry --unresolved-symbols=ignore-all \
        -o merged.bc start.o program.o ${musl}/lib/libc.a
      opt -passes=internalize -internalize-public-api-list=$entry merged.bc -o internal.bc
      # The kernel is built with a two-byte wchar_t and the linker refuses to
      # merge modules that disagree. The flag only labels the module: the
      # code keeps musl's four-byte wchar_t, and no wide string crosses into
      # the kernel.
      #
      # Internal linkage does not keep the module's names apart from the
      # kernel's: the link produces one object, and inside it a call to
      # `memset` binds to a local `memset` if there is one. Every name the
      # module defines gets a prefix of its own (`nixamura ir-prefix`).
      llvm-nm --defined-only internal.bc | awk '{ print $NF }' | grep -vx "$entry" | sort -u > own
      llvm-dis -o - internal.bc \
        | sed 's/!"wchar_size", i32 4}/!"wchar_size", i32 2}/' \
        | nixamura ir-prefix "nxmp_$(basename $out | cut -c1-12)_" own \
        | llvm-as -o $out/bin/${name}
      chmod +x $out/bin/${name}
      cp ${musl}/nixamura/native.o $out/nixamura/native.o
      llvm-nm --defined-only --extern-only $out/nixamura/native.o | awk '{ print $3 }' | sort > provided
      echo nxm_sys >> provided
      # Weak references (the C library's start-up looks for constructor
      # tables and a dynamic section this way) may stay unresolved.
      llvm-nm --undefined-only $out/bin/${name} | awk '$1 == "U" { print $2 }' | sort -u > wanted
      # Nothing would run a constructor.
      # Writable data outside the per-address-space range would be shared
      # by every process of the program.
      # clang records the pragma of pdata.h as attributes on each variable.
      llvm-dis -o module.ll $out/bin/${name}
      if ! awk '
          /^attributes #[0-9]+ = / {
            if ($0 ~ /"bss-section"="\.nxm_pbss"/ && $0 ~ /"data-section"="\.nxm_pdata"/)
              placed[$2] = 1
            next
          }
          /^@[^ ]+ = / && / global / && $0 !~ /^@[^ ]+ = (external|extern_weak) / && $0 !~ /^@llvm\./ {
            if (match($0, / #[0-9]+(,|$)/)) {
              group = substr($0, RSTART + 1, RLENGTH - 1); sub(/,$/, "", group)
              wants[NR] = group
            } else {
              wants[NR] = "none"
            }
            line[NR] = $0
          }
          END {
            for (n in wants)
              if (!(wants[n] in placed)) { print line[n]; bad = 1 }
            exit bad
          }' module.ll > shared; then
        echo "nixamura: ${name} has writable data outside its own sections:" >&2
        head -20 shared >&2
        exit 1
      fi
      if llvm-dis -o - $out/bin/${name} | grep -q '@llvm.global_ctors'; then
        echo "program ${name} has constructors, which a linked-in program does not run yet" >&2
        exit 1
      fi
      missing=$(grep -vxFf provided wanted || true)
      if [ -n "$missing" ]; then
        echo "program ${name} needs symbols nothing in the image provides:" $missing >&2
        exit 1
      fi
      [ "$(llvm-nm --defined-only --extern-only $out/bin/${name} | awk '{ print $3 }')" = "$entry" ] \
        || { echo "program ${name}: more than its entry point is visible" >&2; exit 1; }
    '';
}
