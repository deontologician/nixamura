# The source-form package set: nixpkgs, built from source by clang, with one
# change. Every object also carries its LLVM bitcode, and every executable
# and shared library carries the bitcode of its whole link (see ld.sh).
# Packages are otherwise compiled, linked and installed exactly as nixpkgs
# says.
#
# There are two, by C library:
#
#   musl   nixpkgs' musl-and-clang cross set. The C library is compiled to
#          bitcode like everything else.
#   gnu    nixpkgs' ordinary package set with its compiler and linker
#          replaced by this one's. Compilers have their plain names (`cc`,
#          `ar`), build and host platform are the same, and package
#          definitions take the paths nixpkgs itself builds and tests; the
#          price is that the tools packages are built with (perl, cmake,
#          python) are built by this set's compiler too. glibc is built by
#          GCC, as nixpkgs builds it, and carries no bitcode.
#
# Nothing here is per package. The set-wide decisions:
#
#   - A package's list of what its output may refer to also admits the
#     compiler's runtime libraries.
#   - Check phases are off. They test files that are not what ends up in an
#     image (the projection links everything again), and in this
#     configuration several fail for reasons that have nothing to do with it.
#   - The C library is compiled with the same extra flags, since it is built
#     before the standard environment that adds them exists.
{
  nixpkgs,
  system ? "x86_64-linux",
  config ? { },
  libc ? "musl",
}:
assert libc == "musl" || libc == "gnu";
let
  nativeSet = libc == "gnu";
  # The linker every link of the set goes through (ld.sh): `lld` with the
  # bitcode of the link kept beside its result.
  sourceLd =
    native: lld:
    native.writeTextFile {
      name = "nixamura-source-ld";
      executable = true;
      text = ''
        #!${native.runtimeShell}
        PATH=${
          native.lib.makeBinPath [
            native.llvmPackages.llvm
            native.coreutils
            native.gnugrep
          ]
        }
        lld=${lld}
      ''
      # Not in the musl set only so that the set is not rebuilt for it:
      # there, the one package met that needs it (redis) has the
      # directory from nix/nixpkgs-fixes.nix.
      + native.lib.optionalString nativeSet (builtins.readFile ./ld-libcxx-rpath.sh)
      + builtins.readFile ./ld.sh;
    };
  # The compiler every compile of the set goes through (cc.sh): clang, with
  # debug information kept out of the bitcode an object carries.
  sourceCc =
    native: arch: cc: libcInclude:
    native.runCommand "nixamura-source-cc" { } (
      ''
        mkdir -p $out/bin
      ''
      + native.lib.concatMapStrings (name: ''
        cat > $out/bin/${name} <<'NXM_EOF'
        #!${native.runtimeShell}
        real=${cc}/bin/${name}
        arch=${arch}
        llvm=${native.llvmPackages.llvm}/bin
        coreutils=${native.coreutils}/bin
        NXM_EOF
      ''
      # (Only in the glibc set, and so only its compiler's text changes.)
      + native.lib.optionalString (libcInclude != null) ''
        cat >> $out/bin/${name} <<'NXM_EOF'
        libc_include=${libcInclude}
        NXM_EOF
        cat ${./cc-libc-first.sh} ${./cc-werror.sh} >> $out/bin/${name}
      ''
      + ''
        cat ${./cc.sh} >> $out/bin/${name}
        chmod +x $out/bin/${name}
      '') [ "clang" "clang++" ]
    );
  replaceCrossStdenv =
    {
      buildPackages,
      baseStdenv,
      # The compiler to wrap, where it is not the one found below.
      givenCc ? null,
      # And the linker's wrapper, where it is not that compiler's.
      givenBintools ? null,
    }:
    let
      inherit (buildPackages) lib;
      # Native tools, whatever they target: the ones in the binary cache.
      native = buildPackages.buildPackages;
      # nixpkgs' own compiler for this platform. Not `baseStdenv.cc`: that
      # is `buildPackages.llvmPackages.clang`, which the overlay at the end
      # of this file points at this set's compiler.
      # (Where that overlay does not apply, a variant of the set such as
      # the static one, `baseStdenv.cc` is the stock compiler.)
      stockCc =
        if givenCc != null then givenCc else buildPackages.llvmPackages.nixamuraStockClang or baseStdenv.cc;
      stockBintools = if givenBintools != null then givenBintools else stockCc.bintools;
      stock = stockBintools.bintools;
      realLld = "${stock}/bin/${stockCc.targetPrefix}ld.lld";
      # Natively, ld.lld with the check GNU ld makes of a shared
      # library's undefined names (lld-shlib-undefined.sh says why).
      ld = sourceLd native (
        if nativeSet then
          native.writeTextFile {
            name = "nixamura-lld-shlib-undefined";
            executable = true;
            text = ''
              #!${native.runtimeShell}
              PATH=${
                native.lib.makeBinPath [
                  native.llvmPackages.llvm
                  native.coreutils
                  native.gnugrep
                  native.gnused
                ]
              }
              lld=${realLld}
            ''
            + builtins.readFile ./lld-shlib-undefined.sh;
          }
        else
          realLld
      );
      # Under the stock name and attributes: packages decide things by them
      # (the version of lld, whether the tools are LLVM's).
      unwrapped = native.runCommand stock.name { passthru = stock.passthru or { }; } (''
        mkdir -p $out/bin
        for tool in ${stock}/bin/*; do
          ln -s "$tool" $out/bin/
        done
        for name in ld ld.lld; do
          rm -f $out/bin/${stockCc.targetPrefix}$name
          ln -s ${ld} $out/bin/${stockCc.targetPrefix}$name
        done
      ''
      # LLVM's tools include a Windows resource compiler. In a cross set
      # it has the platform's prefix and nothing finds it; natively it is
      # `windres`, and a build that takes that name to mean it is building
      # for Windows (boost's b2) then fails. GNU binutils for Linux has no
      # such tool.
      + lib.optionalString nativeSet ''
        rm -f $out/bin/windres $out/bin/llvm-windres $out/bin/rc $out/bin/llvm-rc
        # And an assembler, which LLVM has only inside clang: the stock
        # GNU one, as a native set has. (What it assembles was written as
        # assembly and has no bitcode whoever assembles it.) kexec-tools'
        # configure script stops without `as`.
        ln -s ${native.binutils-unwrapped}/bin/as $out/bin/as
        # A plain `strip` takes out everything the loader does not read,
        # the bitcode with it: mariadb's install strips its client
        # programs that way, and they were then machine code only. (The
        # standard environment's own strip step takes debug information
        # alone.) Every strip of this set keeps the two sections.
        for name in strip llvm-strip; do
          real=$(readlink -f $out/bin/$name)
          rm $out/bin/$name
          printf '%s\n' '#!${native.runtimeShell}' \
            "exec -a $name $real --keep-section=.nxm_bitcode --keep-section=.nxm_native \"\$@\"" > $out/bin/$name
          chmod +x $out/bin/$name
        done
        # And nm takes a format's first letter, as GNU's does
        # (vectorscan's build runs `nm -f p`).
        for name in nm llvm-nm; do
          [ -e $out/bin/$name ] || continue
          real=$(readlink -f $out/bin/$name)
          rm $out/bin/$name
          {
            printf '%s\n' '#!${native.runtimeShell}'
            cat ${./nm-gnu-format.sh}
            printf '%s\n' "exec -a $name $real \"\''${args[@]}\""
          } > $out/bin/$name
          chmod +x $out/bin/$name
        done
      '');
      bintools = stockBintools.override { bintools = unwrapped; };
      # A compiler wrapper with this set's linker and bitcode in every object.
      withBitcode =
        extraFlags: wrapper: more:
        wrapper.override (
          old:
          {
            inherit bintools;
            # The wrapper scripts call cc.sh where they called clang.
            extraBuildCommands = (old.extraBuildCommands or "") + ''
              for w in $out/bin/*; do
                if [ -f "$w" ] && [ ! -L "$w" ]; then
                  sed -i 's|${old.cc}/bin/clang|${
                    sourceCc native baseStdenv.hostPlatform.parsed.cpu.name old.cc (
                      if nativeSet && (old.libc or null) != null then "${lib.getDev old.libc}/include" else null
                    )
                  }/bin/clang|g' "$w"
                fi
              done
            ''
            # A native compiler has GCC's names too, as it has on any
            # system where clang is the C compiler: systemd's build runs
            # `gcc -print-multiarch`, the kernel's tools compile their
            # helpers with `gcc`. (Not in a cross set, where the plain name
            # would be taken for the build machine's compiler.) A build
            # that brings a GCC of its own gets that one: glibc's locale
            # tools are built by GCC and ask for it by this name.
            #
            # Under the name it also says what GCC says on -v: where the
            # linker will look, as a LIBRARY_PATH= line. Qt 5's qmake
            # reads its default library paths off that line when the
            # compiler is called g++, and stops where there is none.
            + lib.optionalString nativeSet ''
              for pair in gcc:cc g++:c++; do
                name=''${pair%%:*}
                [ -e $out/bin/$name ] && continue
                real=$out/bin/''${pair##*:}
                {
                  echo "#!${native.runtimeShell}"
                  echo "IFS=: read -ra dirs <<< \"\$PATH\""
                  echo "for d in \"\''${dirs[@]}\"; do"
                  echo "  [ \"\$d\" = $out/bin ] && continue"
                  echo "  [ -x \"\$d/$name\" ] && exec \"\$d/$name\" \"\$@\""
                  echo "done"
                  echo "for a in \"\$@\"; do [ \"\$a\" = -v ] || continue"
                  echo "  $real \"\$@\"; code=\$?"
                  echo "  while IFS= read -r line; do"
                  echo "    case \$line in \"libraries: =\"*) echo \"LIBRARY_PATH=\''${line#libraries: =}\" >&2 ;; esac"
                  echo "  done < <($real -print-search-dirs)"
                  echo "  exit \$code"
                  echo "done"
                  echo "exec $real \"\$@\""
                } > $out/bin/$name
                chmod +x $out/bin/$name
              done
            '';
            nixSupport = (old.nixSupport or { }) // {
              cc-cflags = (old.nixSupport.cc-cflags or [ ]) ++ [
                "-flto"
                "-ffat-lto-objects"
              ] ++ extraFlags;
            };
          }
          // more old
        );
      # The C++ runtime (libc++, libunwind) is built by the compiler's own
      # bootstrap, before this standard environment. Their definitions are
      # used unchanged, with the compiler they were given wrapped the same
      # way, so that they carry bitcode like everything else.
      again =
        pkg: args:
        pkg.override (
          {
            stdenv = asLLVM (
              buildPackages.overrideCC pkg.stdenv (
                withBitcode [ ] pkg.stdenv.cc (
                  # (Natively without GCC's libraries, as below: libc++
                  # links libatomic where it finds one.)
                  _: lib.optionalAttrs nativeSet { gccForLibs = null; }
                )
              )
            );
          }
          // args
        );
      # nixpkgs builds libc++ on LLVM's unwinder and compiler-rt where the
      # platform says useLLVM, and on GCC's runtime library otherwise. The
      # native set's platform does not say it, and its libc++ would bring
      # GCC's libraries (and a second unwinder) into every C++ program's
      # closure. Those two definitions are shown a platform that does.
      asLLVM =
        s:
        if nativeSet then
          s // { hostPlatform = s.hostPlatform // { useLLVM = true; }; }
        else
          s;
      isUnwind = p: (p.pname or "") == "libunwind";
      cc = withBitcode
        [
          # This set is nixpkgs' musl-and-clang cross set, where a warning
          # fires that packages were never built to be free of: a sign
          # comparison in musl's CMSG_NXTHDR, which stops nginx's -Werror
          # build. Only that warning is kept from being an error. A
          # blanket -Wno-error here would also undo the -Werror that
          # configure scripts probe the compiler with (cryptsetup then
          # believes clang has the symver attribute).
          "-Wno-error=sign-compare"
        ]
        stockCc
        (
          old:
          let
            stockUnwind = lib.findFirst isUnwind null (old.extraPackages or [ ]);
            libunwind = again stockUnwind { };
            libcxx = again old.libcxx { inherit libunwind; };
          in
          lib.optionalAttrs (stockUnwind != null && (old.libcxx or null) != null) {
            inherit libcxx;
            # compiler-rt is among these for its headers (sanitizer/*.h),
            # and a build that records the compiler's include path (perl's
            # Config) then names its dev output, which leads to the
            # sanitizer runtimes: shared libraries without bitcode in
            # every closure with perl in it. Natively the headers are
            # given alone.
            #
            # Natively the unwinder is among them as its library alone.
            # With its headers, LLVM's libunwind.h is in front of every
            # build: one that nixpkgs gives the other libunwind (samba,
            # frr) then compiles against LLVM's header and links against
            # the other library, which has none of the header's names. A
            # GCC set has no libunwind.h but that package's.
            extraPackages = map (
              p:
              if isUnwind p then
                (if nativeSet then libunwind.out else libunwind)
              else if nativeSet && lib.hasPrefix "compiler-rt" (lib.getName p) then
                buildPackages.runCommand "compiler-rt-headers-${lib.getVersion p}" { } ''
                  mkdir -p $out
                  cp -rL ${lib.getDev p}/include $out/include
                ''
              else
                p
            ) old.extraPackages;
            nixSupport = (old.nixSupport or { }) // {
              cc-cflags = (old.nixSupport.cc-cflags or [ ]) ++ [
                "-flto"
                "-ffat-lto-objects"
                "-Wno-error=sign-compare"
              ]
              # nixpkgs builds this set's packages as it builds them for
              # GCC and libstdc++, which still has the parts of the C++
              # library that C++17 removed (clucene's
              # std::binary_function). libc++ keeps them when asked.
              #
              # Not relaxed here: a call of an undeclared function, an
              # error for clang, which nixpkgs makes a warning for GCC in
              # the packages that need it (cyrus-sasl). Set-wide it turns
              # every configure test for a function's declaration into a
              # yes: unbound then called pthread_set_name_np, which glibc
              # does not have.
              ++ lib.optionals nativeSet [
                # libc++ refuses a program's own specialization of a
                # standard trait, which libstdc++ lets pass in silence
                # (fmt 9's tests specialize std::is_floating_point).
                "-Wno-error=invalid-specialization"
                # Not std::unexpected(), the function: C++23 has a class
                # template of that name and libstdc++ drops the function
                # there, where libc++ would keep both (ngtcp2's examples
                # then do not compile).
                "-D_LIBCPP_ENABLE_CXX17_REMOVED_AUTO_PTR"
                "-D_LIBCPP_ENABLE_CXX17_REMOVED_BINDERS"
                "-D_LIBCPP_ENABLE_CXX17_REMOVED_RANDOM_SHUFFLE"
                "-D_LIBCPP_ENABLE_CXX17_REMOVED_UNARY_BINARY_FUNCTION"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_BINDER_TYPEDEFS"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_NEGATORS"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_RAW_STORAGE_ITERATOR"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_SHARED_PTR_UNIQUE"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_TEMPORARY_BUFFER"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_TYPE_TRAITS"
                "-D_LIBCPP_ENABLE_CXX20_REMOVED_UNCAUGHT_EXCEPTION"
              ];
              cc-ldflags =
                map (builtins.replaceStrings [ "${stockUnwind}" ] [ "${libunwind}" ]) (
                  old.nixSupport.cc-ldflags or [ ]
                )
                # In the cross sets every program is linked against the
                # unwinder. Natively the compiler asks for it only "as
                # needed", and a C program needs none, while the C library
                # that is linked into the image with it does (thread
                # cancellation, backtrace), where glibc as a shared library
                # would load GCC's at run time.
                ++ lib.optionals nativeSet [
                  "-lunwind"
                  # No debug information in what is linked. It names the
                  # compiler's and the C library's header directories, and
                  # a file that the standard environment's strip step does
                  # not reach (openntpd's programs, mariadb's PAM plugins
                  # under share/) then keeps the whole toolchain in its
                  # closure, none of which has bitcode.
                  "--strip-debug"
                  # GCC's names for what compiler-rt and the unwinder
                  # provide, for a build that names -lgcc or -lgcc_s itself
                  # (graphite2). nixpkgs patches such a package where the
                  # platform says useLLVM; this one does not say it.
                  "-L${
                    buildPackages.runCommand "gcc-names-for-llvm-runtime" { } ''
                      mkdir -p $out
                      ln -s ${buildPackages.llvmPackages.compiler-rt}/lib/linux/libclang_rt.builtins-x86_64.a $out/libgcc.a
                      ln -s ${libunwind}/lib/libunwind.so $out/libgcc_s.so
                      if [ -e ${libunwind}/lib/libunwind.a ]; then
                        ln -s ${libunwind}/lib/libunwind.a $out/libgcc_eh.a
                      fi
                    ''
                  }"
                ];
            };
          }
        );
      unchecked = buildPackages.stdenvAdapters.addAttrsToDerivation {
        doCheck = false;
        doInstallCheck = false;
      } (
        baseStdenv.override (
          { inherit cc; }
          # The native standard environment lists what it may refer to,
          # and that list names the stock compiler.
          // lib.optionalAttrs nativeSet {
            allowedRequisites = null;
            # nixpkgs' final standard environment gives the package set
            # the tools it was itself made from (its coreutils is the
            # set's coreutils), so that they are not built twice. Here
            # they have to be built again, by this compiler: an image has
            # bash and coreutils in it. The C library, GCC and the GNU
            # binutils stay the stock ones.
            overrides =
              self: super:
              removeAttrs (baseStdenv.overrides self super) [
                "gzip"
                "bzip2"
                "xz"
                "bashNonInteractive"
                "coreutils"
                "diffutils"
                "findutils"
                "gawk"
                "gnused"
                "gnutar"
                "gnugrep"
                "gnupatch"
                "attr"
                "acl"
                "zlib"
                "libunistring"
                "libidn2"
                "pcre2"
              ];
          }
        )
      );
      # The libraries the compiler links into everything it builds (libc++,
      # compiler-rt, libunwind). A package that lists what its output may
      # refer to (python3Minimal does) lists the C library and GCC's runtime
      # and not these, which stops it in nixpkgs' own LLVM cross set too.
      # (Every output of each: the wrapper names their development outputs,
      # a program refers to the libraries.)
      runtime = lib.concatMap (p: map (output: p.${output}) (p.outputs or [ "out" ])) (
        cc.depsTargetTargetPropagated or [ ]
      );
    in
    unchecked.override (old: {
      mkDerivationFromStdenv =
        self: args:
        (old.mkDerivationFromStdenv self args).overrideAttrs (
          attrs:
          lib.optionalAttrs ((attrs.allowedReferences or null) != null) {
            allowedReferences = attrs.allowedReferences ++ runtime;
          }
          // lib.optionalAttrs ((attrs.allowedRequisites or null) != null) {
            allowedRequisites = attrs.allowedRequisites ++ runtime;
          }
        );
    });
  crossOverlays = [
    # nixpkgs applies a cross set's overlays a second time when more are
    # appended to it (`appendOverlays`, which is how NixOS adds
    # `nixpkgs.overlays`), so this one does nothing where it has been.
    (final: prev: if prev ? nixamuraSourceForm then { } else {
      # How nix/default.nix knows that a closure is to be projected.
      nixamuraSourceForm = true;
      musl = prev.musl.overrideAttrs (old: {
        # Bitcode in every object; the library itself still linked from
        # machine code, as upstream builds it.
        preConfigure = (old.preConfigure or "") + ''
          export CFLAGS="-flto -ffat-lto-objects"
          export LDFLAGS="-fno-lto -fno-fat-lto-objects"
        '';
        # The one program the C library's package installs (iconv) is linked
        # before the standard environment with this set's linker exists, so
        # it is pointed at that linker here.
        postInstall =
          let
            cc = prev.musl.stdenv.cc;
            ld = sourceLd final.pkgsBuildBuild "${cc.bintools.bintools}/bin/${cc.targetPrefix}ld.lld";
            from = "-o $bin/bin/iconv";
            post = old.postInstall or "";
          in
          assert final.lib.hasInfix from post;
          builtins.replaceStrings [ from ] [ "-flto -ffat-lto-objects --ld-path=${ld} ${from}" ] post;
      });
    })
  ];
  # The native set. `pkgs` is nixpkgs' own package set, from the binary
  # cache: the compiler and linker wrapped here are its LLVM ones, in the
  # arrangement nixpkgs calls useLLVM (libc++, compiler-rt, libunwind,
  # lld), which is what the cross sets have.
  replaceStdenv =
    { pkgs }:
    (replaceCrossStdenv {
      buildPackages = pkgs;
      baseStdenv = pkgs.stdenv;
      # Without GCC's library directories: with them a link that names
      # libatomic or libstdc++ finds GCC's, which carry no bitcode, where
      # ld.sh would have given it LLVM's.
      givenCc = pkgs.llvmPackages.clangUseLLVM.override { gccForLibs = null; };
      # (Natively that compiler comes with GNU ld.)
      givenBintools = pkgs.llvmPackages.bintools;
    })
    // {
      nixamuraStock = pkgs;
    };
  nativeOverlay =
    final: prev:
    let
      stock = prev.stdenv.nixamuraStock or null;
    in
    if stock == null then
      { }
    else
      {
        nixamuraSourceForm = true;
        # nixpkgs' own set, for what builds an image and is not in it.
        nixamuraStock = stock;
        # Compilers are not built again by this set: they are the stock
        # ones, and no program of an image is made of them.
        inherit (stock) go rustc cargo gcc;
        # (All of Rust: a package built with rustPlatform would otherwise
        # have this set compile a Rust compiler first, from a bootstrap
        # binary that does not run against this set's libraries.)
        inherit (stock) rust rust_1_91 rustPackages rustPackages_1_91 rustPlatform rustc-unwrapped makeRustPlatform;
        # And Haskell: a package whose manual is made with pandoc
        # (pgbouncer) would have this set build GHC.
        inherit (stock) haskell haskellPackages ghc pandoc;
        # What fetches sources is stock too. A source is the same file
        # whoever fetches it, and the set's own curl could not be built
        # before the sources of what it is made of were fetched.
        inherit (stock)
          fetchurl
          fetchzip
          fetchgit
          fetchpatch
          fetchpatch2
          fetchsvn
          fetchhg
          fetchFromGitHub
          fetchFromGitLab
          fetchFromGitea
          fetchFromSourcehut
          fetchFromBitbucket
          fetchFromSavannah
          fetchFromRepoOrCz
          fetchFromGitiles
          fetchPypi
          fetchCrate
          ;
        # Two tools that run while other packages are built and leave
        # nothing of themselves in what is built: the BPF skeleton
        # generator (systemd) and the probe-header generator (glib). Both
        # are written for GCC alone (one calls `gcc` by name, the other
        # is -Werror on warnings only clang gives), in nixpkgs' own clang
        # package set as much as in this one. In a cross set they come
        # from the stock set as every build tool does; here they are
        # named.
        inherit (stock) bpftools systemtap-sdt;
        # LLVM itself is the stock one, and here it is its tools and no
        # more. As nixpkgs packages it, it hands whoever takes it its own
        # zlib, and in a native build a tool's libraries are on the link
        # line: systemd, which takes llvm-strip for its BPF programs, was
        # linked against the stock zlib in place of this set's. (A program
        # that links LLVM as a library is outside the set either way: that
        # library has no bitcode.)
        llvmPackages =
          let
            toolsOnly =
              p:
              let
                tools =
                  stock.runCommand "${p.name}-tools" { passthru = { inherit (p) version; }; } ''
                    mkdir -p $out
                    ln -s ${stock.lib.getBin p}/bin $out/bin
                  ''
                  # (The Rust compiler's definition asks this attribute for
                  # a variant of LLVM, and gets the stock one's. A package
                  # that names LLVM's library or headers outright, as
                  # PostgreSQL does to keep them out of what it installs,
                  # gets this same directory of tools: the stock `dev`
                  # here would be what a build takes its inputs from, and
                  # bring the stock zlib back.)
                  // {
                    inherit (p) override overrideAttrs;
                    lib = tools;
                    dev = tools;
                  };
              in
              tools;
          in
          stock.llvmPackages
          // {
            clang = final.stdenv.cc;
            llvm = toolsOnly stock.llvmPackages.llvm;
            libllvm = toolsOnly stock.llvmPackages.libllvm;
          };
      };
  # The native set is made in steps, as nixpkgs makes its own. The
  # standard environment above still runs builds with the stock shell and
  # tools, and a script a package installs gets its `#!` line from them
  # (jemalloc's jemalloc.sh), which would bring the stock bash, without
  # bitcode, into a closure. So the first step builds the shell and the
  # basic tools with the stock ones; the second builds them again with the
  # first's, so that their own scripts (pcre2-config, zgrep) name a shell
  # with bitcode too; and the set proper runs every build with the
  # second's and has them as its own packages.
  step =
    stdenvFor:
    import nixpkgs {
      localSystem = system;
      overlays = [ nativeOverlay ];
      config = config // {
        replaceStdenv = stdenvFor;
      };
    };
  firstStep = step replaceStdenv;
  toolsOf = set: (import "${nixpkgs}/lib").genAttrs [
    "bash"
    "bashNonInteractive"
    "coreutils"
    "findutils"
    "diffutils"
    "gnused"
    "gnugrep"
    "gawk"
    "gnutar"
    "gzip"
    "bzip2"
    "gnumake"
    "gnupatch"
    "xz"
    "file"
    "attr"
    "acl"
    "zlib"
    "libunistring"
    "libidn2"
    "pcre2"
  ] (name: set.${name});
  # A standard environment that runs builds with `ownTools`; with `own`,
  # they are also the set's packages of those names.
  stdenvWith =
    ownTools: own:
    { pkgs }:
    (firstStep.stdenv.override (old: {
      shell = "${ownTools.bashNonInteractive}/bin/bash";
      # The compiler wrapper puts the coreutils it was made with on every
      # build's PATH, ahead of the tools above, and a build that records
      # where it found `pwd` or `ln` (perl's does, in Cwd.pm and its
      # Config) then names the stock coreutils, which has no bitcode.
      cc = old.cc.override {
        inherit (ownTools) coreutils gnugrep;
      };
      initialPath = with ownTools; [
        coreutils
        findutils
        diffutils
        gnused
        gnugrep
        gawk
        gnutar
        gzip
        bzip2
        gnumake
        bashNonInteractive
        gnupatch
        xz
        file
      ];
      overrides = self: super: (old.overrides self super) // (if own then ownTools else { });
    }))
    // {
      nixamuraStock = pkgs;
    };
  secondStep = step (stdenvWith (toolsOf firstStep) false);
in
if nativeSet then
  step (stdenvWith (toolsOf secondStep) true)
else
import nixpkgs {
  localSystem = system;
  crossSystem = {
    config = "x86_64-unknown-linux-musl";
    useLLVM = true;
    linker = "lld";
  };
  overlays = [
    # In the package set that builds for the musl one, `llvmPackages.clang`
    # is the compiler for it: nixpkgs' cross standard environment takes its
    # compiler from there, and so does a package that wants "clang for the
    # host" by name (systemd, for its BPF programs, puts it on PATH, where
    # it has the same name as the standard environment's compiler and comes
    # first). It has to be this set's compiler, or such a package is
    # compiled without bitcode and linked by the stock linker.
    (
      final: prev:
      if
        prev.stdenv.targetPlatform != prev.stdenv.hostPlatform
        && (prev.stdenv.targetPlatform.useLLVM or false)
      then
        {
          llvmPackages = prev.llvmPackages // {
            nixamuraStockClang = prev.llvmPackages.clang;
            clang = final.targetPackages.stdenv.cc;
          };
        }
      else
        { }
    )
  ];
  config = config // {
    inherit replaceCrossStdenv;
  };
  inherit crossOverlays;
}
