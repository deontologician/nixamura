# A service behind a socket unit: PID 1 opens the socket and the service's
# main process gets it as descriptor 3. The service answers one request and
# exits, so three answers from three processes on one port also show that
# the socket outlives the process.
{ pkgs, ... }:
{
  networking.hostName = "socket-test";
  nixamura.services = [ "once" ];

  # What this image takes on trust; see the manifest for each statement.
  nixamura.assume = [
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
    "service/once/socket"
  ];

  systemd.sockets.once = {
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "80" ];
  };
  systemd.services.once = {
    description = "Answer one request on the socket passed in, then exit";
    serviceConfig = {
      ExecStart = "${pkgs.python3Minimal}/bin/python3 ${./once-socket.py}";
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
