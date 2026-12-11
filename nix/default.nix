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
  residual =
    pkgs.runCommand "nixamura-residual"
      {
        nativeBuildInputs = [ pkgs.python3Minimal ];
      }
      ''
        python3 ${../gen/nixamura_gen.py} \
          --facts ${facts} \
          --store-paths ${closure}/store-paths \
          --out $out
      '';

  # One link-time-optimized kernel image holding the residual init and the
  # closure's files.
  image = llvm.stdenv.mkDerivation {
    pname = "nixamura-image";
    inherit (kernel) version src;

    patches = [ ../kernel/patches/0001-init-hand-PID-1-to-closure-generated-init.patch ];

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
    hardeningDisable = [ "all" ];
    enableParallelBuilding = true;
    dontStrip = true;
    dontFixup = true;

    postPatch = ''
      patchShebangs scripts
      cp -r ${../kernel/nixamura} kernel/nixamura
      chmod -R u+w kernel/nixamura
      cp ${residual}/closure.c kernel/nixamura/closure.c
      python3 ${../gen/mkcpio.py} ${residual}/initramfs.list nixamura.cpio
    '';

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

    configurePhase = ''
      runHook preConfigure
      make $makeFlags KCONFIG_ALLCONFIG=${residual}/kernel.config allnoconfig
      # Every option the generator asked for must have survived Kconfig's
      # dependency resolution; a silently dropped option is a build error.
      grep '^CONFIG_' ${residual}/kernel.config | while read -r want; do
        grep -qxF -- "$want" .config || { echo "kernel config lost: $want" >&2; exit 1; }
      done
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
      cp arch/x86/boot/bzImage $out/bzImage
      cp vmlinux System.map $out/
      cp .config $out/kernel.config
      cp ${residual}/manifest.json $out/manifest.json
      cp ${residual}/closure.c $out/closure.c
      runHook postInstall
    '';

    passthru = { inherit residual kernel; };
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
