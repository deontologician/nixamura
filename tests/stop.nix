# Stopping: the host asks the machine to stop the way Firecracker does, with
# Ctrl-Alt-Del on the keyboard controller. The service gets its stop signal,
# writes a file without syncing it, and exits; the image has to get that
# file onto the disk and leave the disk cleanly unmounted.
{ pkgs, lib, ... }:
{
  imports = [ ./volume.nix ];
  networking.hostName = lib.mkOverride 40 "stop-test";
  nixamura.platform = "firecracker-x86_64";
  systemd.services.boots.serviceConfig = {
    ExecStart = lib.mkForce "${pkgs.python3Minimal}/bin/python3 ${./stop.py}";
    KillSignal = "SIGINT";
    TimeoutStopSec = "20s";
  };
}
