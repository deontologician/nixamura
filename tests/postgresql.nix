# The stock NixOS PostgreSQL module, used as shipped. Listing one service
# pulls in three units: postgresql.service (Type=notify), the target that
# wants it, and postgresql-setup.service, a oneshot that must wait for the
# server's readiness message before it creates the database below.
{ ... }:
{
  networking.hostName = "postgresql-test";
  nixamura.services = [ "postgresql" ];
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
    "service/postgresql/sandboxing"
    "service/postgresql/reload"
    "service/postgresql/stop"
    "service/postgresql/start-limit"
    "service/postgresql/runtime-directory"
  ];

  services.postgresql = {
    enable = true;
    enableTCPIP = true;
    ensureDatabases = [ "residual" ];
    # A procedural language the server loads as a plugin, libperl with it.
    extensions = ps: [ ps.plperl ];
    authentication = "host all all 10.0.2.2/32 trust";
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
