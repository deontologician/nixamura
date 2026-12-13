# A linked-in program that forks and exits, under Restart=always: each
# process must have its own copy of the program's data.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-procs-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -o $out/bin/procs ${./procs.c}
  '';
in
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.services = lib.mkForce [ "procs" ];
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];
  systemd.services.procs = {
    description = "Fork and exit, again and again";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${program}/bin/procs";
      Restart = "always";
      RestartSec = "500ms";
    };
  };
}
