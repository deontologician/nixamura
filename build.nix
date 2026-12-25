# Your own configuration, without writing any Nix around it:
#
#   nix-build build.nix --arg configuration ./my-appliance.nix -A image
#   $(nix-build build.nix --arg configuration ./my-appliance.nix -A run)/bin/nixamura-run
#
# `configuration` is a NixOS module (a file or a value) that sets
# nixamura.services. The result is what the module puts at
# config.system.build.nixamura: image, run, facts, residual and the rest.
# nixpkgs defaults to the revision pinned in flake.lock.
{
  configuration,
  nixpkgs ?
    let
      lock = (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.nixpkgs.locked;
    in
    builtins.fetchTarball {
      inherit (lock) url;
      sha256 = lock.narHash;
    },
  system ? "x86_64-linux",
}:
(import "${nixpkgs}/nixos/lib/eval-config.nix" {
  inherit system;
  modules = [
    ./nix/module.nix
    configuration
  ];
}).config.system.build.nixamura
