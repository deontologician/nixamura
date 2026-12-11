# The pipeline: evaluated NixOS configuration -> facts -> residual source ->
# image. Called by nix/module.nix, which exposes the result as
# config.system.build.nixamura.
{
  pkgs,
  lib,
  config,
}:
let
  factsAttrs = import ./facts.nix {
    inherit lib config pkgs;
  };

  # The long-term kernel release the project is pinned to.
  kernel = pkgs.linux_6_18;
  llvm = pkgs.llvmPackages;
in
rec {
  # The ids this configuration would have to list in nixamura.assume.
  assumptionIds = import ./facts.nix {
    inherit lib config pkgs;
    idsOnly = true;
  };

  # Configuration extractor output. Its string context is the closure: every
  # store path the appliance needs is a reference of this file.
  facts = pkgs.writeText "nixamura-facts.json" (builtins.toJSON factsAttrs);

  closure = pkgs.closureInfo { rootPaths = [ facts ]; };

  # The residual source: everything about the image that depends on the
  # closure, generated once at build time.
  residual = generate "nixamura-residual" facts "${closure}/store-paths" syscalls special;

  # The build-time tools: generator, call-site analysis, ELF rewriting, cpio
  # packing. One Rust program; its unit tests run as part of its build.
  tools = pkgs.rustPlatform.buildRustPackage {
    pname = "nixamura-tools";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../tools;
      fileset = lib.fileset.unions [
        ../tools/Cargo.toml
        ../tools/Cargo.lock
        ../tools/src
      ];
    };
    cargoLock.lockFile = ../tools/Cargo.lock;
  };

  generate =
    name: factsFile: storePaths: syscallsFile: specialDir:
    pkgs.runCommand name { nativeBuildInputs = [ tools ]; } ''
      nixamura gen \
        --facts ${factsFile} \
        --store-paths ${storePaths} \
        ${lib.optionalString (syscallsFile != null) "--syscalls ${syscallsFile}"} \
        ${lib.optionalString (specialDir != null) "--special ${specialDir}/special.json"} \
        --out $out
    '';

  # Which system calls the closure's programs can make, with the arguments
  # that are constant at each call site.
  syscalls = pkgs.runCommand "nixamura-syscalls.json" { nativeBuildInputs = [ tools ]; } ''
    nixamura analyze \
      --syscalls ${kernelTree}/syscalls.tsv \
      --facts ${facts} \
      --store-paths ${closure}/store-paths \
      --jobs "$NIX_BUILD_CORES" \
      --out $out
  '';

  # Level 1: a kernel entry for every kind of call the closure makes with
  # constant arguments, and copies of the closure's programs whose call
  # sites use those entries.
  special =
    if config.nixamura.level < 1 then
      null
    else
      pkgs.runCommand "nixamura-special" { nativeBuildInputs = [ tools ]; } ''
        nixamura specialize --syscalls ${syscalls} --table ${kernelTree}/syscalls.tsv --out $out
      '';

  nativeBuildInputs = [
    pkgs.bc
    pkgs.bison
    pkgs.flex
    pkgs.perl
    pkgs.python3Minimal
    pkgs.elfutils
    tools
    pkgs.zstd
    llvm.lld
    llvm.llvm
  ];

  # Target code is compiled by the unwrapped clang: the kernel is
  # freestanding and must not see the wrapper's libc flags. Host tools
  # (objtool, kconfig) use the wrapped compiler.
  makeFlags = [
    "LLVM=1"
    "ARCH=x86_64"
    "CC=${llvm.clang-unwrapped}/bin/clang"
    "KBUILD_BUILD_TIMESTAMP=1970-01-01"
    "KBUILD_BUILD_USER=nixamura"
    "KBUILD_BUILD_HOST=nixamura"
    # No modules, so nothing is exported: an export would keep its symbol
    # alive through the internalizing link.
    "KCFLAGS=-D__DISABLE_EXPORTS"
  ];

  # Build the image. The LTO link keeps only what the assembly objects and
  # the linker script refer to (`nixamura lto-keep`). A name reached only from
  # inline assembly shows up as an undefined symbol; it is added and the link
  # repeated, so the link succeeding is the proof that nothing needed was
  # dropped.
  buildImage = ''
    cat ${../kernel/lto-keep.txt} > .nixamura-seed
    [ -e .nixamura-keep ] || cat .nixamura-seed > .nixamura-keep
    make $makeFlags -j$NIX_BUILD_CORES nixamura_objects
    nixamura lto-keep llvm-nm .nixamura-seed > .nixamura-keep
    linked=
    for round in 1 2 3 4 5 6; do
      if make $makeFlags -j$NIX_BUILD_CORES bzImage 2> "$TMPDIR/link.err"; then
        linked=1
        break
      fi
      grep -oE 'undefined (hidden |protected )?symbol: [^ ]+' "$TMPDIR/link.err" \
        | sed 's/.*: //' | sort -u > "$TMPDIR/more"
      if [ ! -s "$TMPDIR/more" ]; then
        cat "$TMPDIR/link.err" >&2
        exit 1
      fi
      echo "link round $round: keeping $(tr '\n' ' ' < "$TMPDIR/more")"
      cat "$TMPDIR/more" >> .nixamura-seed
      nixamura lto-keep llvm-nm .nixamura-seed > .nixamura-keep
    done
    [ -n "$linked" ] || { echo "the LTO link did not converge" >&2; exit 1; }
    grep -v 'section mismatch' "$TMPDIR/link.err" >&2 || true
  '';

  # Put a closure's residual source into a kernel tree and configure it.
  # Every option the generator asked for must survive Kconfig's dependency
  # resolution; a silently dropped option is a build error.
  enterClosure = from: specialFrom: ''
    cp ${from}/closure.c kernel/nixamura/closure.c
    # The system call table for this closure: calls its programs cannot make
    # point at the trap in kernel/nixamura/strict.c.
    tbl=arch/x86/entry/syscalls/syscall_64.tbl
    [ -e $tbl.orig ] || cp -p $tbl $tbl.orig
    rm -f $tbl.new && cp $tbl.orig $tbl.new
    nixamura syscall-table --prune ${from}/syscalls.keep $tbl.new
    cmp -s $tbl.new $tbl || cp $tbl.new $tbl
    nixamura mkcpio ${from}/initramfs.list nixamura.cpio ${
      lib.optionalString (specialFrom != null) "${specialFrom}/replace.tsv"
    }
    ${lib.optionalString (specialFrom != null) "cp ${specialFrom}/special.c kernel/nixamura/special.c"}
    make $makeFlags KCONFIG_ALLCONFIG=${from}/kernel.config allnoconfig
    grep '^CONFIG_' ${from}/kernel.config | while read -r want; do
      grep -qxF -- "$want" .config || { echo "kernel config lost: $want" >&2; exit 1; }
    done
    # Kconfig marks an option as changed by touching include/config/<OPTION>,
    # and here it touches all of them. Undo that, and instead remove exactly
    # the objects whose recorded dependencies name an option whose value
    # differs from the tree this started from.
    if [ -e include/config/auto.conf ]; then
      sort include/config/auto.conf > "$TMPDIR/auto.before"
      make $makeFlags syncconfig
      sort include/config/auto.conf > "$TMPDIR/auto.after"
      comm -3 "$TMPDIR/auto.before" "$TMPDIR/auto.after" \
        | sed -n 's/^\t*CONFIG_\([A-Za-z0-9_]*\)=.*/\1/p' | sort -u > "$TMPDIR/changed"
      echo "options that differ from the shared kernel tree: $(tr '\n' ' ' < "$TMPDIR/changed")"
      find include/config -type f ! -name 'auto.conf*' -exec touch -d @1 {} +
      while read -r option; do
        { grep -rlF --include='.*.cmd' "include/config/$option)" . || true; } | while read -r cmd; do
          object="$(dirname "$cmd")/$(basename "$cmd" .cmd | cut -c2-)"
          echo "  stale: $object (reads CONFIG_$option)"
          rm -f "$object"
        done
      done < "$TMPDIR/changed"
    fi
  '';

  # The part of the build that does not depend on the closure: the kernel,
  # compiled once for a platform with an empty closure in place. The whole
  # build tree is kept, so a real closure only recompiles what its own
  # configuration touches and redoes the LTO link.
  kernelTree = llvm.stdenv.mkDerivation {
    pname = "nixamura-kernel-tree";
    inherit (kernel) version src;
    inherit nativeBuildInputs makeFlags;

    patches = [
      ../kernel/patches/0001-init-hand-PID-1-to-closure-generated-init.patch
      ../kernel/patches/0002-lto-drop-what-the-closure-does-not-reach.patch
      ../kernel/patches/0003-x86-entry-dispatch-call-site-specialized-system-calls.patch
    ];
    hardeningDisable = [ "all" ];
    enableParallelBuilding = true;
    dontStrip = true;
    dontFixup = true;

    postPatch = ''
      patchShebangs scripts
      cp -r ${../kernel/nixamura} kernel/nixamura
      chmod -R u+w kernel/nixamura
    '';

    configurePhase = ''
      runHook preConfigure
      ${enterClosure (
        generate "nixamura-residual-empty" (pkgs.writeText "nixamura-facts-empty.json" (
          builtins.toJSON {
            schema = "nixamura.closure/v2";
            inherit (factsAttrs) platform;
            hostName = "nixamura";
            kernelParams = [ ];
            network = factsAttrs.network // {
              interface = {
                name = "eth0";
                address = "0.0.0.0";
                prefixLength = 0;
              };
              defaultGateway = "0.0.0.0";
            };
            services = [ ];
            assumptions = [ ];
          }
        )) (pkgs.writeText "no-store-paths" "") null null
      ) null}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      ${buildImage}
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      pwd > $out/build-dir
      nixamura syscall-table . > $out/syscalls.tsv
      cp -a . $out/tree
      runHook postInstall
    '';
  };

  # One link-time-optimized kernel image holding the residual init and the
  # closure's files.
  image = llvm.stdenv.mkDerivation {
    pname = "nixamura-image";
    inherit (kernel) version;
    inherit nativeBuildInputs makeFlags;

    hardeningDisable = [ "all" ];
    enableParallelBuilding = true;
    dontStrip = true;
    dontFixup = true;
    dontPatch = true;

    # Back at the path the tree was built in, with its timestamps, so make
    # sees everything as up to date except what the closure changes.
    unpackPhase = ''
      runHook preUnpack
      dir=$(cat ${kernelTree}/build-dir)
      mkdir -p "$(dirname "$dir")"
      cp -a ${kernelTree}/tree "$dir"
      chmod -R u+w "$dir"
      cd "$dir"
      runHook postUnpack
    '';

    configurePhase = ''
      runHook preConfigure
      ${enterClosure residual special}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      ${buildImage}
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      # The link must contain this closure's configuration, not the shared
      # tree's: look for its command line in the image.
      cmdline=$(sed -n 's/^CONFIG_CMDLINE="\(.*\)"$/\1/p' ${residual}/kernel.config)
      grep -qaF -- "$cmdline" vmlinux || { echo "stale object: command line not in vmlinux" >&2; exit 1; }
      cp arch/x86/boot/bzImage $out/bzImage
      cp vmlinux System.map $out/
      cp .config $out/kernel.config
      cp ${residual}/manifest.json $out/manifest.json
      cp ${residual}/closure.c $out/closure.c
      cp ${syscalls} $out/syscalls.json
      ${lib.optionalString (special != null) "cp ${special}/special.json ${special}/special.c $out/"}
      # What specialization bought, for the report.
      {
        echo "system calls kept: $(grep -c . ${residual}/syscalls.keep) (the word all counts as 1 and means every call)"
        echo "kernel functions: $(llvm-nm vmlinux | grep -c ' [tT] ')"
        llvm-size vmlinux
      } > $out/size.txt
      cat $out/size.txt
      runHook postInstall
    '';

    passthru = { inherit residual kernel kernelTree syscalls special tools; };
  };

  # Boot the image in QEMU. The guest's port 80 is forwarded to
  # 127.0.0.1:$NIXAMURA_PORT (default 8080).
  run = pkgs.writeShellScriptBin "nixamura-run" ''
    exec ${pkgs.qemu_kvm}/bin/qemu-system-x86_64 \
      -machine pc,accel=kvm:tcg -cpu max -m ''${NIXAMURA_MEM:-1024} \
      -nodefaults -no-reboot -display none -serial stdio \
      -kernel ${image}/bzImage \
      -netdev user,id=n0,hostfwd=tcp:127.0.0.1:''${NIXAMURA_PORT:-8080}-:80 \
      -device virtio-net-pci,netdev=n0 \
      "$@"
  '';
}
