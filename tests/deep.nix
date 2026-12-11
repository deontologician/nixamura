# A closure with a C++ program whose system call arguments are fixed several
# calls above the call. It checks that the copies made of the functions in
# between behave as the originals do, exceptions included, and that the
# calls arrive at kernel entries specialized for those arguments.
{ pkgs, ... }:
let
  program = pkgs.runCommandCC "nixamura-deep-program" { } ''
    mkdir -p $out/bin
    $CXX -O2 -Wall -Werror -o $out/bin/deep ${./deep.cc}
  '';
in
{
  networking.hostName = "deep-test";
  nixamura.services = [ "deep" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
  ];

  systemd.services.deep = {
    description = "Write with arguments fixed several calls up";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${program}/bin/deep";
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
  boot.kernelParams = [ "nixamura.report=5"
    "nixamura.report_used=1" ];

  boot.loader.grub.enable = false;
  fileSystems."/".device = "none";
  system.stateVersion = "25.11";
}
