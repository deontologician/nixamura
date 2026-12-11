# A stock NixOS module, used as shipped: services.redis. Nothing here names a
# systemd setting; the unit is whatever nixpkgs defines. It exercises
# Type=notify readiness, a privileged ExecStartPre, resource limits, and a
# user whose uid NixOS would only assign at activation time.
{ ... }:
{
  networking.hostName = "redis-test";
  nixamura.services = [ "redis" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
    "service/redis/sandboxing"
  ];

  services.redis.servers."" = {
    enable = true;
    bind = null;
    settings.protected-mode = "no";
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

  # Not booted as a full NixOS system; these only satisfy module assertions.
  boot.loader.grub.enable = false;
  fileSystems."/".device = "none";
  system.stateVersion = "25.11";
}
