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
  # Configuration extractor output. Its string context is the closure: every
  # store path the appliance needs is a reference of this file.
  facts = pkgs.writeText "nixamura-facts.json" (builtins.toJSON factsAttrs);

  closure = pkgs.closureInfo { rootPaths = [ facts ]; };

  # The residual source: everything about the image that depends on the
  # closure, generated once at build time.
  residual = generate "nixamura-residual" facts "${closure}/store-paths";

  generate =
    name: factsFile: storePaths:
    pkgs.runCommand name { nativeBuildInputs = [ pkgs.python3Minimal ]; } ''
      python3 ${../gen/nixamura_gen.py} \
        --facts ${factsFile} \
        --store-paths ${storePaths} \
        --out $out
    '';

  nativeBuildInputs = [
    pkgs.bc
    pkgs.bison
    pkgs.flex
    pkgs.perl
    pkgs.python3Minimal
    pkgs.elfutils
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
  ];

  # Put a closure's residual source into a kernel tree and configure it.
  # Every option the generator asked for must survive Kconfig's dependency
  # resolution; a silently dropped option is a build error.
  enterClosure = from: ''
    cp ${from}/closure.c kernel/nixamura/closure.c
    python3 ${../gen/mkcpio.py} ${from}/initramfs.list nixamura.cpio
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
        grep -rlF --include='.*.cmd' "include/config/$option)" . | while read -r cmd; do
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

    patches = [ ../kernel/patches/0001-init-hand-PID-1-to-closure-generated-init.patch ];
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
        )) (pkgs.writeText "no-store-paths" "")
      )}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      make $makeFlags -j$NIX_BUILD_CORES bzImage
      runHook postBuild
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      pwd > $out/build-dir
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
      ${enterClosure residual}
      runHook postConfigure
    '';

    buildPhase = ''
      runHook preBuild
      make $makeFlags -j$NIX_BUILD_CORES bzImage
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
      runHook postInstall
    '';

    passthru = { inherit residual kernel kernelTree; };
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
