# sshd started for each connection (services.openssh.startWhenNeeded): the
# socket unit has Accept=true and the unit named is the template sshd@.
{ ... }:
{
  networking.hostName = "socket-accept-test";
  services.openssh.enable = true;
  services.openssh.startWhenNeeded = true;
  nixamura.services = [ "sshd@" ];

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
