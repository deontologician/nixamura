# The same program built by the source-form package set, linked into the
# kernel image and run in ring 0 on four CPUs.
{ ... }:
{
  imports = [ ./stress.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];
}
