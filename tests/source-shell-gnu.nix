# tests/source-shell.nix in the source-form set on glibc: the same script,
# bash and coreutils, as nixpkgs' glibc-and-clang set builds them, linked
# into the kernel image with glibc as machine code.
{
  imports = [ ./source-shell.nix ];
  nixamura.sourceLibc = "gnu";
}
