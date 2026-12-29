# A second, deliberately different closure: one root service that exits after
# every request. It checks that the generated supervisor honours
# Restart=always and RestartSec=, and that the pipeline is not shaped around
# the nginx appliance.
{ pkgs, ... }:
{
  networking.hostName = "restart-test";
  nixamura.services = [ "once" ];

  # What this image takes on trust; see the manifest for each statement.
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

  systemd.services.once = {
    description = "Answer one request, then exit";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.python3Minimal}/bin/python3 ${./once.py}";
      Restart = "always";
      RestartSec = "500ms";
    };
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
  # Keep the supervisor's restart messages on the console for the test.
  boot.consoleLogLevel = 7;

  # Not booted as a full NixOS system; these only satisfy module assertions.
  boot.loader.grub.enable = false;
  fileSystems."/".device = "none";
  system.stateVersion = "25.11";
}
