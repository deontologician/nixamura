# Baseline: the appliance as stock NixOS (generic kernel, systemd) in a QEMU
# guest. This is the unspecialized system every measurement is compared to.
{
  lib,
  modulesPath,
  pkgs,
  ...
}:
{
  imports = [ "${modulesPath}/virtualisation/qemu-vm.nix" ];

  # The appliance's configuration names its services for nixamura
  # (module.nix). Stock NixOS has no such option; what is set there is
  # ignored here.
  options.nixamura = lib.mkOption {
    type = lib.types.attrsOf lib.types.anything;
    default = { };
  };

  config = {
    # Same kernel release as the specialized image (see nix/default.nix), so
    # comparisons are between a generic and a specialized build of one kernel.
    boot.kernelPackages = pkgs.linuxPackages_6_18;
    virtualisation = {
      graphics = false;
      memorySize = 1024;
      cores = 1;
      forwardPorts = [
        {
          from = "host";
          host.port = 8080;
          guest.port = 80;
        }
      ];
    };
  };
}
