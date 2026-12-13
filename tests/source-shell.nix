# A shell script as the one service, in the source-form package set: bash,
# coreutils and their libraries are the stock packages, every one of them
# linked into the kernel image, and the script makes them fork, exec and
# pipe into each other there.
{ lib, ... }:
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];

  networking.hostName = lib.mkForce "shell";
  nixamura.services = lib.mkForce [ "shell" ];
  systemd.services.shell = {
    description = "Run stock programs against each other";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    script = ''
      echo "shell: start"
      echo "shell: sum $(printf nixamura | sha256sum | cut -c1-16)"
      echo "shell: factor $(factor 1234567891011)"
      echo "shell: sorted $(printf '3\n1\n2\n' | sort | tr '\n' ' ')"
      echo "shell: arithmetic $((6 * 7)) $(expr 40 + 2)"
      echo "shell: done"
    '';
  };
}
