# The appliance with nginx as a program in source form: nginx and the
# libraries it links (zlib, PCRE2, OpenSSL, libxml2, libxslt, musl) are
# compiled to one bitcode module and linked into the kernel image. Python
# stays an ordinary ELF program.
{ config, ... }:
{
  imports = [ ../appliance/configuration.nix ];
  nixamura.ring0 = true;
  nixamura.assume = [ "ring0" ];
  services.nginx.package = config.system.build.nixamura.bitcode.packages.nginx;
}
