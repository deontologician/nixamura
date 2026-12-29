# A closure with a program that reads a store file, asks for one that is
# not there, and tries to change the store. It checks that the sealed store
# answers as an ordinary kernel's read-only store would.
{ pkgs, ... }:
let
  data = pkgs.runCommand "nixamura-sealed-data" { } ''
    mkdir $out
    printf 'listen = 80; greeting = hello from a fixed path' > $out/config.txt
  '';
  program = pkgs.runCommandCC "nixamura-sealed-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -DDATA_DIR='"${data}"' -o $out/bin/sealed ${./sealed.c}
  '';
in
{
  networking.hostName = "sealed-test";
  nixamura.services = [ "sealed" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  systemd.services.sealed = {
    description = "Read a store file and try to change the store";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${program}/bin/sealed";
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

  boot.loader.grub.enable = false;
  fileSystems."/".device = "none";
  system.stateVersion = "25.11";
}
