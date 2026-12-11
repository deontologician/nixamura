# The restart closure again, with its service started the traditional way:
# a launcher that forks twice and exits. No PIDFile, so the supervisor has
# to find the daemon among what the launcher left behind, notice when it
# exits, and start the launcher again.
{ pkgs, lib, ... }:
{
  imports = [ ./restart.nix ];
  networking.hostName = lib.mkForce "forking-test";
  systemd.services.once.serviceConfig = {
    Type = "forking";
    ExecStart = lib.mkForce "${pkgs.python3Minimal}/bin/python3 ${./daemonize.py} ${./once.py}";
  };
}
