# A program that writes its own memory and then tries to write the
# kernel's, linked into the image with store checks compiled in.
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
  nixamura.enforce = [ "stores" ];
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  networking.hostName = lib.mkForce "enforce";
  nixamura.services = lib.mkForce [ "enforce" ];
  systemd.services.enforce = {
    description = "Writes to kernel memory from a linked-in program are stopped";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${program}/bin/enforce";
  };
}
