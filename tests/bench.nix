# A closure whose one program times loops of cheap system calls, to measure
# what the boundary between a program and the kernel costs per call.
{ pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-bench-program" { } ''
    mkdir -p $out/bin
    $CC -O2 -Wall -Werror -o $out/bin/bench ${./bench.c}
  '';
in
{
  networking.hostName = "bench";
  nixamura.level = 0;
  nixamura.services = [ "bench" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
  ];

  systemd.services.bench = {
    description = "Time loops of cheap system calls";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${program}/bin/bench";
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
