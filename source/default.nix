# The source-form package set: nixpkgs, built from source by clang against
# musl (a configuration nixpkgs itself defines), with one change. Every
# object also carries its LLVM bitcode, and every executable and shared
# library carries the bitcode of its whole link (see ld.sh). Packages are
# otherwise compiled, linked and installed exactly as nixpkgs says.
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
}:
let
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
      + builtins.readFile ./ld.sh;
    };
  # The compiler every compile of the set goes through (cc.sh): clang, with
  # debug information kept out of the bitcode an object carries.
  sourceCc =
    native: arch: cc:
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
        cat ${./cc.sh} >> $out/bin/${name}
        chmod +x $out/bin/${name}
      '') [ "clang" "clang++" ]
    );
  replaceCrossStdenv =
    { buildPackages, baseStdenv }:
    let
      inherit (buildPackages) lib;
      # Native tools, whatever they target: the ones in the binary cache.
      native = buildPackages.buildPackages;
      # nixpkgs' own compiler for this platform. Not `baseStdenv.cc`: that
      # is `buildPackages.llvmPackages.clang`, which the overlay at the end
      # of this file points at this set's compiler.
      # (Where that overlay does not apply, a variant of the set such as
      # the static one, `baseStdenv.cc` is the stock compiler.)
      stockCc = buildPackages.llvmPackages.nixamuraStockClang or baseStdenv.cc;
      stock = stockCc.bintools.bintools;
      ld = sourceLd native "${stock}/bin/${stockCc.targetPrefix}ld.lld";
      # Under the stock name and attributes: packages decide things by them
      # (the version of lld, whether the tools are LLVM's).
      unwrapped = native.runCommand stock.name { passthru = stock.passthru or { }; } ''
        mkdir -p $out/bin
        for tool in ${stock}/bin/*; do
          ln -s "$tool" $out/bin/
        done
        for name in ld ld.lld; do
          rm -f $out/bin/${stockCc.targetPrefix}$name
          ln -s ${ld} $out/bin/${stockCc.targetPrefix}$name
        done
      '';
      bintools = stockCc.bintools.override { bintools = unwrapped; };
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
                  sed -i 's|${old.cc}/bin/clang|${sourceCc native baseStdenv.hostPlatform.parsed.cpu.name old.cc}/bin/clang|g' "$w"
                fi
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
            stdenv = buildPackages.overrideCC pkg.stdenv (withBitcode [ ] pkg.stdenv.cc (_: { }));
          }
          // args
        );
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
            extraPackages = map (p: if isUnwind p then libunwind else p) old.extraPackages;
            nixSupport = (old.nixSupport or { }) // {
              cc-cflags = (old.nixSupport.cc-cflags or [ ]) ++ [
                "-flto"
                "-ffat-lto-objects"
                "-Wno-error=sign-compare"
              ];
              cc-ldflags = map (builtins.replaceStrings [ "${stockUnwind}" ] [ "${libunwind}" ]) (
                old.nixSupport.cc-ldflags or [ ]
              );
            };
          }
        );
      # `gcc` and `g++` as names for this set's compiler. A package's own
      # build files sometimes call the compiler by those names (redis, for
      # its test modules), which exist in nixpkgs' default set and not in
      # an LLVM one. The same kind of rule as `-lstdc++` in ld.sh. They are
      # the last of the build inputs, so a package that brings a compiler
      # for the build machine under those names still gets that one. The
      # compiler is found on PATH under its own name: the standard
      # environment that builds the compiler's runtime libraries has these
      # names too, and a different compiler.
      gccNames = native.runCommand "gcc-names" { } ''
        mkdir -p $out/bin
        printf '#!${native.runtimeShell}\nexec ${baseStdenv.hostPlatform.config}-cc "$@"\n' > $out/bin/gcc
        printf '#!${native.runtimeShell}\nexec ${baseStdenv.hostPlatform.config}-c++ "$@"\n' > $out/bin/g++
        chmod +x $out/bin/gcc $out/bin/g++
      '';
      unchecked =
        buildPackages.stdenvAdapters.addAttrsToDerivation
          {
            doCheck = false;
            doInstallCheck = false;
          }
          (
            baseStdenv.override (old: {
              inherit cc;
              extraNativeBuildInputs = (old.extraNativeBuildInputs or [ ]) ++ [ gccNames ];
            })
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
          lib.optionalAttrs (attrs ? allowedReferences) {
            allowedReferences = attrs.allowedReferences ++ runtime;
          }
          // lib.optionalAttrs (attrs ? allowedRequisites) {
            allowedRequisites = attrs.allowedRequisites ++ runtime;
          }
        );
    });
  crossOverlays = [
    (final: prev: {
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
in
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
        && prev.stdenv.targetPlatform.isMusl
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
