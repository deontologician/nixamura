# A complete configuration to start from: the stock lighttpd module serving
# one page on port 80.
#
#   nix-build build.nix --arg configuration ./examples/lighttpd.nix -A image
#   $(nix-build build.nix --arg configuration ./examples/lighttpd.nix -A run)/bin/nixamura-run
#   curl http://127.0.0.1:8080/
{ pkgs, ... }:
{
  services.lighttpd = {
    enable = true;
    document-root = pkgs.writeTextDir "index.html" "hello from one file\n";
  };
  networking.firewall.allowedTCPPorts = [ 80 ];

  # The services the appliance is. Everything else in the image follows
  # from them.
  nixamura.services = [ "lighttpd" ];

  # Where this image departs from stock NixOS. Leave the list empty and the
  # build stops with these ids and what each one means; you add the ones
  # you accept.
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
    "service/lighttpd/reload"
  ];

  # The address is a fact of the image. This one is what QEMU's user-mode
  # network hands out.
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
