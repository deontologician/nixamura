# The allocator benchmark as the one service, built by the source-form
# package set. With the default configuration its malloc is mimalloc's;
# default.nix also builds it with the C library's, to compare.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-alloc-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -o $out/bin/alloc ${./alloc.c}
  '';
in
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  networking.hostName = lib.mkForce "alloc";
  nixamura.services = lib.mkForce [ "alloc" ];
  systemd.services.alloc = {
    description = "Time the allocator";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${program}/bin/alloc";
  };
}
