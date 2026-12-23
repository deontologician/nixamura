# tests/socket.nix with its service in source form: CPython linked into
# the kernel, in ring 0, taking the listening socket PID 1 opened.
{ lib, pkgs, ... }:
{
  imports = [ ./socket.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];
  systemd.services.once.serviceConfig.ExecStart =
    lib.mkForce "${pkgs.python3}/bin/python3 -u ${./once-socket.py}";
}
