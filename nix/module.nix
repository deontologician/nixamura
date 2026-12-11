# The nixamura NixOS module. This is the project's interface: import it into
# any NixOS configuration, name the appliance's services, and build
# config.system.build.nixamura.image.
{
  config,
  lib,
  pkgs,
  ...
}:
{
  options.nixamura = {
    services = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      example = [
        "hello"
        "nginx"
      ];
      description = ''
        The systemd services that make up the appliance. These are "the
        program". Every other unit in the NixOS system is treated as part of
        the init system being specialized away, and is listed in the image
        manifest as not carried.
      '';
    };

    assume = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "services"
        "service/nginx/sandboxing"
      ];
      description = ''
        Assumptions the author vouches for. The image may rely on a fact only
        if it is derived from the configuration, protected by a guard, or
        listed here by id. The build fails and prints every unacknowledged
        assumption, and also fails for ids that no longer apply.
      '';
    };

    etc = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "ssl/certs/ca-certificates.crt"
        "services"
      ];
      description = ''
        Names under `environment.etc` to carry into the image, as the symlinks
        NixOS would create. Everything else under /etc is not carried, which
        is what the `system-options` assumption states.
      '';
    };

    level = lib.mkOption {
      type = lib.types.enum [
        0
        1
      ];
      default = 1;
      description = ''
        How far the kernel is specialized to the closure's programs.

        0: system calls the programs cannot make are removed, with the kernel
        code only they reached.

        1: also, every kind of call the programs make with constant arguments
        gets its own kernel entry with the constants folded in, and the
        programs' call sites are rewritten to use it. Each entry checks its
        constants and falls back to the ordinary handler.
      '';
    };

    platform = lib.mkOption {
      type = lib.types.enum [ "qemu-x86_64" ];
      default = "qemu-x86_64";
      description = ''
        The machine the image runs on. It fixes the device set: for
        qemu-x86_64, one virtio-net PCI device and a 16550 serial console.
      '';
    };
  };

  # Source only. Nothing in the image may be a prebuilt binary, so the package
  # set refuses packages that are not built from source. The exception is
  # compilers that bootstrap themselves from an earlier binary of their own:
  # those are build tools, and the generator refuses to put one in an image.
  config.nixpkgs.config = {
    allowNonSource = false;
    allowNonSourcePredicate =
      pkg:
      lib.hasSuffix "-bootstrap" (pkg.name or "")
      || builtins.elem (lib.getName pkg) [
        "cargo-bootstrap"
        "rustc-bootstrap"
        "rustc-bootstrap-wrapper"
        "ghc-binary"
      ];
  };

  # Like system.build.vm or system.build.toplevel: another way to realise
  # this configuration. Attributes: facts, residual, image, run.
  config.system.build.nixamura = import ./default.nix { inherit pkgs lib config; };
}
