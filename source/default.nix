# The source-form package set: nixpkgs, built from source by clang against
# musl (a configuration nixpkgs itself defines), with one change. Every
# object also carries its LLVM bitcode, and every executable and shared
# library carries the bitcode of its whole link (see ld.sh). Packages are
# otherwise compiled, linked and installed exactly as nixpkgs says.
#
# Nothing here is per package. The two set-wide decisions:
#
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
  replaceCrossStdenv =
    { buildPackages, baseStdenv }:
    let
      inherit (buildPackages) lib;
      # Native tools, whatever they target: the ones in the binary cache.
      native = buildPackages.buildPackages;
      stock = baseStdenv.cc.bintools.bintools;
      ld = native.writeTextFile {
        name = "nixamura-source-ld";
        executable = true;
        text = ''
          #!${native.runtimeShell}
          PATH=${
            lib.makeBinPath [
              native.llvmPackages.llvm
              native.coreutils
              native.gnugrep
            ]
          }
          lld=${stock}/bin/${baseStdenv.cc.targetPrefix}ld.lld
        ''
        + builtins.readFile ./ld.sh;
      };
      # Under the stock name and attributes: packages decide things by them
      # (the version of lld, whether the tools are LLVM's).
      unwrapped = native.runCommand stock.name { passthru = stock.passthru or { }; } ''
        mkdir -p $out/bin
        for tool in ${stock}/bin/*; do
          ln -s "$tool" $out/bin/
        done
        for name in ld ld.lld; do
          rm -f $out/bin/${baseStdenv.cc.targetPrefix}$name
          ln -s ${ld} $out/bin/${baseStdenv.cc.targetPrefix}$name
        done
      '';
      bintools = baseStdenv.cc.bintools.override { bintools = unwrapped; };
      cc = baseStdenv.cc.override (old: {
        inherit bintools;
        nixSupport = (old.nixSupport or { }) // {
          cc-cflags = (old.nixSupport.cc-cflags or [ ]) ++ [
            "-flto"
            "-ffat-lto-objects"
            # After the package's own flags, so it wins over a -Werror
            # there. This set is nixpkgs' musl-and-clang cross set, where
            # warnings fire that the package was never built to be free of
            # (nginx: a sign comparison in musl's CMSG_NXTHDR); whether they
            # stop a build is not this set's question.
            "-Wno-error"
          ];
        };
      });
    in
    buildPackages.stdenvAdapters.addAttrsToDerivation {
      doCheck = false;
      doInstallCheck = false;
    } (baseStdenv.override { inherit cc; });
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
  overlays = [ ];
  config = config // {
    inherit replaceCrossStdenv;
  };
  inherit crossOverlays;
}
