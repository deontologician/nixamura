# Baseline: the appliance as stock NixOS (generic kernel, systemd) in a QEMU
# guest. This is the unspecialized system every measurement is compared to.
{ modulesPath, pkgs, ... }:
{
  imports = [ "${modulesPath}/virtualisation/qemu-vm.nix" ];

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
}
