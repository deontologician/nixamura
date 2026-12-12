# Programs in source form.
#
# `stdenv` here builds packages whose executables can be linked into the
# kernel image. Such an executable is an ordinary static program, so a
# package's build can run what it builds, and it carries the LLVM bitcode
# module of the whole program in a section of its own. The image build
# takes the module out and adds it to the kernel's LTO link (`nixamura
# programs`, kernel/nixamura/builtin.c), where the program makes system
# calls as function calls (kernel/nixamura/direct.c).
#
# The pieces:
#
#   musl          the C library, twice from one source. `run` is what the
#                 runnable executable is linked against. `direct` is
#                 bitcode with the system-call primitive turned into a call
#                 to nxm_sys(); the module is linked against that one. Its
#                 few routines that only exist as assembly are assembled
#                 once into a native object that every program shares.
#   ld            links both ways and embeds the module (userland/ld.sh).
#   cc, stdenv    clang with the flags every object of such a program
#                 needs, wrapped the nixpkgs way so that ordinary package
#                 expressions can be built with it.
{
  pkgs,
  lib,
  llvm,
  tools,
}:
let
  clang = llvm.clang-unwrapped;
  resourceDir = "${lib.getLib clang}/lib/clang/${lib.versions.major llvm.release_version}";
  # What every object needs. The kernel's code model, so that one link can
  # hold both; no red zone, because interrupts arrive on the program's
  # stack; bitcode, because the module is made of it; and pdata.h, which
  # sends writable data to sections of its own (see the file).
  codeFlags = "-flto -mcmodel=kernel -fno-pic -fno-pie -mno-red-zone -fno-stack-protector -include ${../userland/pdata.h}";
  muslWith =
    direct:
    pkgs.stdenvNoCC.mkDerivation {
      pname = "nixamura-musl-${if direct then "direct" else "run"}";
      inherit (pkgs.musl) version src;
      dontFixup = true;
      postPatch = lib.optionalString direct ''
        cp ${../userland/syscall_arch.h} arch/x86_64/syscall_arch.h
        # A crash must not be `hlt`: in ring 0 that only waits for an interrupt.
        sed -i 's/"hlt"/"ud2"/' arch/x86_64/atomic_arch.h
        grep -q '"ud2"' arch/x86_64/atomic_arch.h
        # Assembly versions of what C can do, or of what must go through
        # nxm_sys(); the generic C sources take their place.
        rm src/string/x86_64/*.s src/math/x86_64/*.s src/process/x86_64/vfork.s
        rm src/thread/x86_64/__set_thread_area.s src/ldso/x86_64/dlsym.s
        cp ${../userland/set_thread_area.c} src/thread/x86_64/__set_thread_area.c
        # No stack protector: its two symbols would be shared by every program.
        rm src/env/__stack_chk_fail.c
        # Called from sigsetjmp.s, so it has to be in the native object.
        rm src/signal/sigsetjmp_tail.c
        cp ${../userland/sigsetjmp_tail.s} src/signal/x86_64/sigsetjmp_tail.s
      '';
      configurePhase = ''
        export PATH=${
          lib.makeBinPath [
            clang
            llvm.lld
            llvm.llvm
          ]
        }:$PATH
        ./configure --disable-shared --prefix=$out \
          CC="clang" AR=llvm-ar RANLIB=llvm-ranlib \
          CFLAGS="-resource-dir ${resourceDir} -O2 ${
            if direct then codeFlags else lib.removePrefix "-flto " codeFlags
          }"
      '';
      buildPhase = ''
        make -j$NIX_BUILD_CORES
      '';
      installPhase = ''
        make install
        # Programs for Linux include its headers; nixpkgs' own musl carries
        # them the same way.
        cp -rn ${pkgs.linuxHeaders}/include/* $out/include/
      ''
      + lib.optionalString direct ''
        # What stays assembly: stateless routines with no call back into C.
        mkdir -p $out/nixamura
        for s in src/fenv/x86_64/fenv.s src/setjmp/x86_64/setjmp.s src/setjmp/x86_64/longjmp.s \
                 src/signal/x86_64/sigsetjmp.s src/signal/x86_64/sigsetjmp_tail.s \
                 src/signal/x86_64/restore.s \
                 src/thread/x86_64/clone.s src/thread/x86_64/__unmapself.s; do
          clang -c "$s" -o "native-$(basename "$s" .s).o"
        done
        ld.lld -r -o $out/nixamura/native.o native-*.o
        [ -z "$(llvm-nm --undefined-only $out/nixamura/native.o)" ]
        cp ${../userland/start.c} $out/nixamura/start.c
      '';
    };
in
rec {
  musl = {
    run = muslWith false;
    direct = muslWith true;
  };

  ld = pkgs.writeTextFile {
    name = "nixamura-ld";
    executable = true;
    text = ''
      #!${pkgs.runtimeShell}
      PATH=${
        lib.makeBinPath [
          clang
          llvm.llvm
          tools
          pkgs.coreutils
          pkgs.gnugrep
          pkgs.gnused
          pkgs.gawk
        ]
      }
      lld=${llvm.lld}/bin/ld.lld
      direct=${musl.direct}
      cflags="-resource-dir ${resourceDir} -O2 ${codeFlags} -nostdinc -isystem ${musl.direct}/include -isystem ${resourceDir}/include"
    ''
    + builtins.readFile ../userland/ld.sh;
  };

  # LLVM's binutils, with `ld` replaced.
  bintoolsUnwrapped = pkgs.runCommand "nixamura-bintools" { } ''
    mkdir -p $out/bin
    for tool in ${llvm.bintools-unwrapped}/bin/*; do
      ln -s "$tool" $out/bin/
    done
    rm -f $out/bin/ld $out/bin/ld.lld
    ln -s ${ld} $out/bin/ld
    ln -s ${ld} $out/bin/ld.lld
  '';

  bintools = pkgs.wrapBintoolsWith {
    bintools = bintoolsUnwrapped;
    libc = musl.run;
    # Everything is static; without this the wrapper names a loader that
    # does not exist and the result cannot be run.
    sharedLibraryLoader = null;
  };

  cc = pkgs.wrapCCWith {
    cc = clang;
    libc = musl.run;
    inherit bintools;
    extraPackages = [ llvm.compiler-rt ];
    extraBuildCommands = ''
      rsrc="$out/resource-root"
      mkdir "$rsrc"
      ln -s "${resourceDir}/include" "$rsrc"
      ln -s "${llvm.compiler-rt.out}/lib" "$rsrc/lib"
      ln -s "${llvm.compiler-rt.out}/share" "$rsrc/share"
      echo "-resource-dir=$rsrc ${codeFlags}" >> $out/nix-support/cc-cflags
      # Packages here are compiled by a compiler and against a C library
      # other than the ones their warning flags were tuned for.
      echo "-Wno-error" >> $out/nix-support/cc-cflags
      # For the link; the driver is told not to mind them when compiling.
      echo "-static -rtlib=compiler-rt -unwindlib=none -Wno-unused-command-line-argument" >> $out/nix-support/cc-cflags
    '';
  };

  # dontStrip: stripping is harmless to the embedded sections only as long
  # as the strip in use leaves unknown sections alone; not relied on.
  #
  # Libraries are built static only: nothing here is position independent,
  # and a shared library could not be part of a module anyway.
  stdenv = pkgs.makeStaticLibraries stdenvPlain;

  # The same without --enable-static --disable-shared, for packages whose
  # configure script is not autoconf's and rejects them (nginx).
  stdenvPlain = pkgs.addAttrsToDerivation { dontStrip = true; } (pkgs.overrideCC pkgs.stdenv cc);

  # One C source file as a program in source form at $out/bin/<name>.
  mkProgram =
    {
      name,
      src,
      extraCflags ? "",
    }:
    assert builtins.match "[A-Za-z0-9_]+" name != null;
    stdenv.mkDerivation {
      name = "nixamura-program-${name}";
      dontUnpack = true;
      buildPhase = ''
        $CC -O2 -Wall ${extraCflags} -o ${name} ${src}
      '';
      installPhase = ''
        install -D -m 755 ${name} $out/bin/${name}
      '';
    };

  # nixpkgs packages rebuilt in source form. Each override says what that
  # package needed: mostly its tests, which want what the toolchain lacks (a
  # C++ library, dlopen) or take very long to link through LTO.
  packages = rec {
    zlib-ng = (pkgs.zlib-ng.override {
      inherit stdenv;
      withZlibCompat = true;
    }).overrideAttrs (old: {
      # The tests use googletest, which is C++.
      cmakeFlags = old.cmakeFlags ++ [
        "-DZLIB_ENABLE_TESTS=OFF"
        "-DZLIBNG_ENABLE_TESTS=OFF"
        "-DWITH_GTEST=OFF"
      ];
      doCheck = false;
      # The `bin` output held only test programs.
      postFixup = (old.postFixup or "") + "\nmkdir -p $bin\n";
    });
    pcre2 = pkgs.pcre2.override { inherit stdenv; };
    openssl = (pkgs.openssl.override {
      inherit stdenv;
      static = true;
    }).overrideAttrs (old: {
      # no-asm: its assembly would bypass the module (and the data rules).
      configureFlags = old.configureFlags ++ [
        "no-asm"
        "no-tests"
      ];
      doCheck = false;
    });
    libxml2 = (pkgs.libxml2.override { inherit stdenv; }).overrideAttrs (old: {
      # Loadable modules need dlopen.
      configureFlags = (old.configureFlags or [ ]) ++ [ "--without-modules" ];
      doCheck = false;
    });
    libxslt = (pkgs.libxslt.override { inherit stdenv libxml2; }).overrideAttrs (_: {
      doCheck = false;
    });
    nginx = pkgs.nginx.override {
      stdenv = stdenvPlain;
      inherit
        zlib-ng
        pcre2
        openssl
        libxml2
        libxslt
        ;
      withPerl = false;
    };
  };
}
