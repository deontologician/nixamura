# The appliance: an nginx reverse proxy in front of a Python hello-world
# process. This is ordinary NixOS configuration; the services know nothing
# about specialization. nginx, CPython and their libraries are built by the
# stock package definitions and linked into the kernel image.
{ pkgs, ... }:
{
  networking.hostName = "nixamura";

  # These two services are the appliance; see nix/module.nix.
  nixamura.services = [
    "hello"
    "nginx"
  ];

  # What this image takes on trust; see the manifest for each statement.
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
    "services"
    "system-options"
    "name-service"
    "locale-and-time-zone"
    "logging"
    "firewall-extras"
    "service/nginx/sandboxing"
    "service/nginx/reload"
    "service/nginx/start-limit"
    "service/nginx/runtime-directory"
  ];

  systemd.services.hello = {
    description = "Python hello world";
    wantedBy = [ "multi-user.target" ];
    after = [ "network.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.python3Minimal}/bin/python3 ${./hello.py}";
      User = "hello";
      Group = "hello";
      Restart = "always";
    };
  };
  users.users.hello = {
    isSystemUser = true;
    group = "hello";
    uid = 990;
  };
  users.groups.hello.gid = 990;

  services.nginx = {
    enable = true;
    virtualHosts.default = {
      default = true;
      locations."/".proxyPass = "http://127.0.0.1:8000";
    };
  };
  systemd.services.nginx.after = [ "hello.service" ];
  networking.firewall.allowedTCPPorts = [ 80 ];

  # The world is closed: addresses are static facts, not DHCP leases.
  # 10.0.2.15/24 via 10.0.2.2 is what QEMU's user-mode network hands out.
  networking.useDHCP = false;
  networking.usePredictableInterfaceNames = false;
  networking.interfaces.eth0.ipv4.addresses = [
    {
      address = "10.0.2.15";
      prefixLength = 24;
    }
  ];
  networking.defaultGateway = "10.0.2.2";

  system.stateVersion = "25.11";
}
