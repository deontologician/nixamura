# A closure with a program that opens a path fixed when it was compiled. It
# checks that such an open, and the reads that follow it, behave as they
# would on the ordinary path once the store is sealed and the open is
# answered from the build's resolution of the path.
{ pkgs, ... }:
let
  data = pkgs.runCommand "nixamura-fixed-data" { } ''
    mkdir $out
    printf 'listen = 80; greeting = hello from a fixed path' > $out/config.txt
  '';
  program = pkgs.runCommandCC "nixamura-fixed-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -DDATA_DIR='"${data}"' -o $out/bin/fixed ${./fixed.c}
  '';
in
{
  networking.hostName = "fixed-test";
  nixamura.services = [ "fixed" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
  ];

  systemd.services.fixed = {
    description = "Read a file whose path was fixed at compile time";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${program}/bin/fixed";
  };

  networking.useDHCP = false;
  networking.usePredictableInterfaceNames = false;
  networking.interfaces.eth0.ipv4.addresses = [
    {
      address = "10.0.2.15";
      prefixLength = 24;
    }
  ];
  networking.defaultGateway = "10.0.2.2";
  networking.firewall.enable = false;
  boot.consoleLogLevel = 7;
  boot.kernelParams = [ "nixamura.report=5" ];

  boot.loader.grub.enable = false;
  fileSystems."/".device = "none";
  system.stateVersion = "25.11";
}
