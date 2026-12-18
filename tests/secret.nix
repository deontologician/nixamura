# Values known only at start: a directory on the host becomes a small
# read-only disk (what a Kubernetes Secret mount would be), declared in the
# configuration like any other disk. The service is not root and answers
# with what it read there.
{ pkgs, lib, ... }:
{
  imports = [ ./restart.nix ];
  networking.hostName = lib.mkForce "secret-test";
  nixamura.platform = "firecracker-x86_64";
  nixamura.services = lib.mkForce [ "reader" ];
  systemd.services.once.enable = false;

  fileSystems."/secrets" = {
    device = "/dev/vda";
    fsType = "ext4";
    options = [ "ro" "nodev" "nosuid" "noexec" ];
  };
  systemd.tmpfiles.rules = [ "d /secrets 0755 root root -" ];
  users.users.reader = {
    isSystemUser = true;
    group = "reader";
    uid = 991;
  };
  users.groups.reader.gid = 991;

  systemd.services.reader = {
    description = "Answer with a value given at start";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.python3Minimal}/bin/python3 ${./secret.py}";
      User = "reader";
      AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
    };
  };
}
