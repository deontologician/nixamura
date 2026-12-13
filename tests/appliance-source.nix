# The example appliance, unchanged, with every program of its closure in
# source form: nginx, CPython and their libraries are built by the stock
# package definitions and linked into the kernel image.
{ lib, ... }:
{
  imports = [ ../appliance/configuration.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  # Levels 1 and 2 rewrite machine code, of which this image has none.
  nixamura.level = lib.mkForce 0;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];
}
