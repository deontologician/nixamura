# The benchmark built by the source-form package set (../source): compiled
# and linked the way nixpkgs compiles anything, against stock musl, and
# projected onto the kernel link afterwards.
{
  imports = [ ./bench.nix ];
  nixamura.sourceForm = true;
  nixamura.ring0 = true;
  nixamura.assume = [
    "ring0"
    "build-platform-paths"
    "dlopen-order"
  ];
}
