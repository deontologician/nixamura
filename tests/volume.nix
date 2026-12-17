# State that outlives the image: a service that counts boots in a file on a
# disk, declared the way NixOS declares any disk. The disk is formatted by
# whoever runs the image (root owns its top directory); the service is not
# root, and the directory the disk covers is its own.
{ pkgs, lib, ... }:
{
  imports = [ ./restart.nix ];
  networking.hostName = lib.mkForce "volume-test";
  nixamura.services = lib.mkForce [ "boots" ];
  systemd.services.once.enable = false;

  fileSystems."/data" = {
    device = "/dev/vda";
    fsType = "ext4";
    options = [ "noatime" ];
  };
  users.users.boots = {
    isSystemUser = true;
    group = "boots";
    uid = 990;
  };
  users.groups.boots.gid = 990;
  systemd.tmpfiles.rules = [ "d /data 0750 boots boots -" ];

  systemd.services.boots = {
    description = "Count boots on a disk";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.python3Minimal}/bin/python3 ${./volume.py}";
      User = "boots";
      AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
    };
  };
}
