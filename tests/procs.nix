# A linked-in program that forks and exits, under Restart=always: each
# process must have its own copy of the program's data.
{ config, lib, ... }:
let
  program = config.system.build.nixamura.bitcode.mkProgram {
    name = "procs";
    src = ./procs.c;
  };
in
{
  imports = [ ./bench.nix ];
  nixamura.ring0 = true;
  nixamura.services = lib.mkForce [ "procs" ];
  nixamura.assume = [ "ring0" ];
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
