# A program with C++ exceptions, built by the
# source-form package set and linked into the kernel image.
{ lib, pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-cxx-program" { } ''
    mkdir -p $out/bin
    $CXX -O2 -Wall -Werror -o $out/bin/cxx ${./cxx.cc}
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

  networking.hostName = lib.mkForce "cxx";
  nixamura.services = lib.mkForce [ "cxx" ];
  systemd.services.cxx = {
    description = "C++ exceptions in a linked-in program";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    serviceConfig.ExecStart = "${program}/bin/cxx";
  };
}
