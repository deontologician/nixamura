# The specializer (../mix), as a package. It links against the LLVM the
# kernel and the source-form package set are built with.
{ pkgs }:
let
  inherit (pkgs) lib;
  llvm = pkgs.llvmPackages_21.llvm;
in
pkgs.rustPlatform.buildRustPackage {
  pname = "nixamura-mix";
  version = "0.1.0";
  # mix-units reads the facts with the generator's own code.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../mix/Cargo.toml
      ../mix/Cargo.lock
      ../mix/src
      ../tools/src/gen/json.rs
      ../tools/src/gen/py.rs
      ../tools/src/gen/unit.rs
    ];
  };
  sourceRoot = "source/mix";
  cargoLock.lockFile = ../mix/Cargo.lock;
  LLVM_SYS_211_PREFIX = llvm.dev;
  buildInputs = [
    llvm
    pkgs.libxml2
    pkgs.zlib
    pkgs.libffi
    pkgs.ncurses
  ];
  doCheck = false;
}
