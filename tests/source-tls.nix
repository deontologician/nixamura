# A program with thread-local variables and threads, built by the
# source-form package set and linked into the kernel image.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-tls-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -pthread -o $out/bin/tls ${./tls.c}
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

  networking.hostName = lib.mkForce "tls";
  nixamura.services = lib.mkForce [ "tls" ];
  systemd.services.tls = {
    description = "Thread-local variables in a linked-in program";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${program}/bin/tls";
  };
}
