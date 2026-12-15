# A program that uses its own memory and code and then tries to write,
# read and call the kernel's, linked into the image with every check
# compiled in.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-enforce-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -pthread -o $out/bin/enforce ${./enforce.c}
  '';
in
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.enforce = [
    "stores"
    "loads"
    "calls"
  ];
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  networking.hostName = lib.mkForce "enforce";
  nixamura.services = lib.mkForce [ "enforce" ];
  systemd.services.enforce = {
    description = "Writes, reads and calls from a linked-in program that reach the kernel are stopped";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${program}/bin/enforce";
  };
}
