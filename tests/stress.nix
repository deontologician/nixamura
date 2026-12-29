# A program that races its own threads, forks and signals (tests/stress.c),
# on four CPUs. tests/source-stress.nix is the configuration that is built.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-stress-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -pthread -o $out/bin/stress ${./stress.c}
  '';
in
{
  imports = [ ./bench.nix ];
  nixamura.cpus = 4;

  networking.hostName = lib.mkForce "stress";
  nixamura.services = lib.mkForce [ "stress" ];
  systemd.services.stress = {
    description = "Threads, mappings, pipes, forks and signals racing on several CPUs";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${program}/bin/stress";
  };
}
