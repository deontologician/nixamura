# Evaluation only: does the extractor accept a stock module as it is?
# Nothing is built or booted.
#
#   nix-instantiate --eval --strict --json tests/accept/accept.nix --argstr name squid
#
# The services named are the units the module adds that some unit or
# target wants.
# With `libc = "gnu"` the configuration asks for the glibc set, and
# `projected` is the derivation whose build compiles every package of the
# closure there and projects it (no kernel is linked):
#
#   nix-build $(nix-instantiate --eval --read-write-mode --raw tests/accept/accept.nix \
#     --argstr name squid --argstr libc gnu -A projected) --no-out-link
{ name, form ? "source", libc ? "musl", native ? false, fixes ? false }:
let
  repo = ../..;
  lock = (builtins.fromJSON (builtins.readFile (repo + "/flake.lock"))).nodes.nixpkgs.locked;
  nixpkgs = builtins.fetchTarball { inherit (lock) url; sha256 = lock.narHash; };
  evalNixos = modules: import "${nixpkgs}/nixos/lib/eval-config.nix" {
    system = "x86_64-linux";
    modules = [ (repo + "/nix/module.nix") ] ++ modules;
  };
  base = {
    networking.useDHCP = false;
    networking.usePredictableInterfaceNames = false;
    networking.interfaces.eth0.ipv4.addresses = [ { address = "10.0.2.15"; prefixLength = 24; } ];
    networking.defaultGateway = "10.0.2.2";
    networking.firewall.enable = false;
    boot.loader.grub.enable = false;
    fileSystems."/".device = "none";
    system.stateVersion = "25.11";
  };
  candidates = import ./candidates.nix;
  module = candidates.${name};
  lib = (evalNixos [ base ]).pkgs.lib;
  before = (evalNixos [ base ]).config.systemd.services;
  after = (evalNixos [ base module ]).config.systemd.services;
  roots = builtins.filter (
    n: !(before ? ${n}) && (after.${n}.wantedBy or [ ]) != [ ] && !(lib.hasSuffix "@" n)
  ) (builtins.attrNames after);
  extra = lib.optional (form == "source") {
    nixamura.sourceForm = true;
    nixamura.separatePlugins = true;
    nixamura.machineCodePrograms = true;
    nixamura.ring0 = true;
    nixamura.level = 0;
    nixamura.sourceLibc = libc;
    nixamura.sourceNative = native;
    # The opt-in corrections to nixpkgs (nix/nixpkgs-fixes.nix).
    nixpkgs.overlays = lib.optional fixes (import ../../nix/nixpkgs-fixes.nix);
  };
  modules = [ base module { nixamura.services = roots; } ] ++ extra;
  needed = (evalNixos modules).config.system.build.nixamura.assumptionIds;
  built = (evalNixos (modules ++ [ { nixamura.assume = needed; } ])).config.system.build.nixamura;
in
{
  inherit roots needed;
  facts = built.facts.drvPath;
  projected = built.projected.drvPath;
  image = built.image.drvPath;
}
