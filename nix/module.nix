# NixOS options that mark a configuration as a nixamura appliance.
{ lib, ... }:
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

    platform = lib.mkOption {
      type = lib.types.enum [ "qemu-x86_64" ];
      default = "qemu-x86_64";
      description = ''
        The machine the image runs on. It fixes the device set: for
        qemu-x86_64, one virtio-net PCI device and a 16550 serial console.
      '';
    };
  };
}
