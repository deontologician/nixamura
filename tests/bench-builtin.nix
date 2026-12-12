# The benchmark as a program in source form: built to bitcode with its C
# library, linked into the kernel image, making system calls as function
# calls.
{ config, lib, ... }:
let
  program = config.system.build.nixamura.bitcode.mkProgram {
    name = "bench";
    src = ./bench.c;
  };
in
{
  imports = [ ./bench.nix ];
  nixamura.ring0 = true;
  nixamura.assume = [ "ring0" ];
  systemd.services.bench.serviceConfig.ExecStart = lib.mkForce "${program}/bin/bench";
}
