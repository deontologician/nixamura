# Packages that do not build in nixpkgs' own musl-and-clang cross set, which
# is the set source form builds, each with the change that lets it build.
#
# None of this is part of the compiler. It is an overlay a configuration may
# add (`nixpkgs.overlays = [ (import .../nix/nixpkgs-fixes.nix) ]`), of
# corrections to nixpkgs, kept in one place so that each can go upstream and
# be deleted here. Outside that set every package is left as it is.
final: prev:
let
  inherit (final) lib;
  here = final.stdenv.hostPlatform.isMusl && (final.stdenv.hostPlatform.useLLVM or false);
  only = name: fixed: if here then fixed else prev.${name};
  gnuSource =
    (final.nixamuraSourceForm or false) && final.stdenv.cc.isClang && final.stdenv.hostPlatform.isGnu;
  llvmInSet = final."llvmPackages_${lib.versions.major final.llvmPackages.release_version}".libllvm.overrideAttrs (_: {
    doCheck = false;
  });
  addCflags =
    extra: p:
    p.overrideAttrs (o: {
      env = (o.env or { }) // {
        NIX_CFLAGS_COMPILE = toString (o.env.NIX_CFLAGS_COMPILE or "") + " " + extra;
      };
    });
in
{
  # Calls time() and clock() without their headers. nixpkgs makes that a
  # warning again where the compiler is GCC and not where it is clang, so
  # this is for the source-form sets on glibc, where it fails. (Not done
  # for a whole set: there it also answers yes to every configure test
  # for a declaration.)
  cyrus_sasl =
    if (final.nixamuraSourceForm or false) && final.stdenv.cc.isClang && final.stdenv.hostPlatform.isGnu then
      addCflags "-Wno-error=implicit-function-declaration" prev.cyrus_sasl
    else
      prev.cyrus_sasl;

  # boost::is_signed and is_unsigned ask an enumeration by casting -1 to
  # it in a constant expression. Where -1 is outside the enumeration's
  # range that is undefined, and clang 16 and later refuse it with no flag
  # to turn the error off; GCC lets it pass. lexical_cast asks it of any
  # enumeration it is given (kea's lease types). The patch asks the
  # enumeration's underlying type. For every source-form set: the
  # compiler is clang in all of them.
  boost =
    if (final.nixamuraSourceForm or false) && final.stdenv.cc.isClang then
      prev.boost.overrideAttrs (o: {
        patches = (o.patches or [ ]) ++ [ ./boost-enum-signedness.patch ];
      })
    else
      prev.boost;

  # vectorscan is built for several processors at once: each object is
  # compiled once per processor and its symbols renamed by objcopy, which
  # renames nothing in the bitcode beside the machine code, so the
  # library's bitcode does not link and it is left without any. Built for
  # one processor it is an ordinary library. The baseline is taken (no
  # AVX2, no AVX-512): an image for a known machine could ask for more.
  vectorscan =
    if (final.nixamuraSourceForm or false) && final.stdenv.cc.isClang then
      prev.vectorscan.overrideAttrs (o: {
        cmakeFlags = o.cmakeFlags ++ [
          "-DFAT_RUNTIME=OFF"
          "-DBUILD_AVX2=OFF"
          "-DBUILD_AVX512=OFF"
          "-DBUILD_AVX512VBMI=OFF"
        ];
      })
    else
      prev.vectorscan;

  # rspamd carries fmt 11.0.0, whose compile-time check of a format string
  # subtracts pointers into two evaluations of one string literal. clang
  # refuses that in a constant expression; fmt 11.0.1 and later do not
  # do it. rspamd's build has no switch for a system fmt, and uses the
  # library as headers only, so nixpkgs' fmt 11 takes the headers' place.
  rspamd =
    if (final.nixamuraSourceForm or false) && final.stdenv.cc.isClang then
      prev.rspamd.overrideAttrs (o: {
        postPatch = (o.postPatch or "") + ''
          rm -r contrib/fmt/include
          ln -s ${final.fmt_11.dev}/include contrib/fmt/include
        '';
      })
    else
      prev.rspamd;

  # The Makefile adds a directory of stand-in headers with -idirafter. The
  # compiler wrapper names the C library's headers the same way and later,
  # so the empty stand-ins for sys/sendfile.h and sys/prctl.h were found
  # first.
  # musl has updwtmpx (which does nothing) and no WTMPX_FILE to pass it.
  vsftpd = only "vsftpd" (addCflags ''-DWTMPX_FILE="/dev/null/wtmpx"'' (
    prev.vsftpd.overrideAttrs (o: {
      postPatch = (o.postPatch or "") + ''
        substituteInPlace Makefile --replace-fail "-idirafter dummyinc" ""
      '';
    })
  ));

  # The test modules are compiled and linked by a hard-coded `gcc`, and the
  # link names libstdc++, which this set's linker takes as libc++ without
  # its directory reaching the run path.
  redis = only "redis" (prev.redis.overrideAttrs (o: {
    nativeBuildInputs = o.nativeBuildInputs ++ [
      (final.buildPackages.runCommand "compiler-names" { } ''
        mkdir -p $out/bin
        ln -s ${final.stdenv.cc}/bin/${final.stdenv.cc.targetPrefix}cc $out/bin/gcc
        ln -s ${final.stdenv.cc}/bin/${final.stdenv.cc.targetPrefix}c++ $out/bin/g++
      '')
    ];
    env = (o.env or { }) // {
      NIX_LDFLAGS = toString (o.env.NIX_LDFLAGS or "") + " -rpath ${final.stdenv.cc.libcxx}/lib";
    };
  }));

  # wsrep-lib uses ssize_t without including the header that declares it;
  # libstdc++'s headers happen to bring it in, libc++'s do not.
  #
  # Its install step strips every program but the server of everything
  # that is not loaded at run time, the bitcode this set keeps in each file
  # included; the standard environment's own strip step, which keeps it,
  # runs afterwards as for any package.
  mariadb = only "mariadb" (
    (addCflags "-include sys/types.h" prev.mariadb).overrideAttrs (o: {
      cmakeFlags = o.cmakeFlags ++ [ "-DWITH_STRIPPED_CLIENT=OFF" ];
    })
  );

  # PL/Perl needs a shared libperl, which nixpkgs does not build for a
  # compiler with a target prefix; the JIT's bitcode is compiled by a
  # compiler that cannot find the C library's headers in a cross build.
  # Both are left out.
  #
  # nixpkgs keeps the outputs from referring to each other by letting the
  # linker drop the unused code that names their paths. In this set a file
  # also carries the bitcode of its whole link, which still names them, so
  # those names are taken out the way nixpkgs already does for one program.
}
# The NixOS module takes the package of one major version by name
# (postgresql_17), so each is corrected, not only `postgresql`.
// prev.lib.genAttrs
  (builtins.filter (name: prev ? ${name}) (
    [ "postgresql" ] ++ map (v: "postgresql_${toString v}") (prev.lib.range 13 19)
  ))
  (
    name:
    if gnuSource then
      # With its JIT (services.postgresql.enableJIT) the server loads
      # LLVM as a library. The glibc set takes LLVM from the stock set,
      # as tools; here the server is given LLVM's library compiled in the
      # set, so that it carries bitcode like any other. (Without LLVM's
      # own tests: some three hours of compiling as it is.) The outputs'
      # names are taken out of the files as for the musl set below.
      prev.${name}.override {
        llvmPackages = final.llvmPackages // { llvm = llvmInSet; libllvm = llvmInSet; };
        stdenv = final.stdenv.override (old: {
          mkDerivationFromStdenv =
            self: args:
            (old.mkDerivationFromStdenv self args).overrideAttrs (o: {
              postFixup = (o.postFixup or "") + ''
                find "$out/bin" "$out/lib" "$lib" -type f \
                  -exec remove-references-to -t "$dev" -t "$doc" -t "$man" {} +
                find "$lib" -type f -exec remove-references-to -t "$out" {} +
              '';
            });
        });
      }
    else
    only name (
      #
      # The server has to export its names for the extensions it loads.
      # Its configure script cannot find the flag for that in a cross
      # build, and nixpkgs passes it only where the build machine cannot
      # run what it builds, which is not the case here.
      #
      # (All through the standard environment the package is given, not
      # overrideAttrs: the NixOS module builds the package again from its
      # arguments, which keeps the one and drops the other.)
      prev.${name}.override {
        # PL/Perl is linked against libperl as a shared library. nixpkgs
        # asks perl for one only where the compiler has no target prefix,
        # so this set's perl comes without; the server gets one with.
        perl = final.perl.overrideAttrs (o: {
          configureFlags = o.configureFlags ++ [ "-Duseshrplib" ];
        });
        # The package as the NixOS module takes it (enableJIT is off by
        # default): without this the set would first build LLVM for the
        # variant with JIT, which the module then does not use.
        jitSupport = false;
        stdenv = final.stdenv.override (old: {
          mkDerivationFromStdenv =
            self: args:
            (old.mkDerivationFromStdenv self args).overrideAttrs (o: {
              configureFlags = o.configureFlags ++ [ "LDFLAGS_EX_BE=-Wl,--export-dynamic" ];
              postFixup = (o.postFixup or "") + ''
                find "$out/bin" "$out/lib" "$lib" -type f \
                  -exec remove-references-to -t "$dev" -t "$doc" -t "$man" {} +
                find "$lib" -type f -exec remove-references-to -t "$out" {} +
              '';
            });
        });
      }
    )
  )
