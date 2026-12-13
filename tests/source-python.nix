# Stock CPython in the source-form package set, linked into the kernel
# image with its extension modules, running a script that imports them.
{ lib, pkgs, ... }:
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  networking.hostName = lib.mkForce "python";
  nixamura.services = lib.mkForce [ "python" ];
  systemd.services.python = {
    description = "Import C extension modules in a linked-in CPython";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -u ${./source-python.py}";
  };
}
