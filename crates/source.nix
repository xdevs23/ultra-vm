{ lib }:
crates:
let
  crateFiles =
    crate:
    let
      dir = ./. + "/${crate}";
    in
    lib.fileset.unions [
      (dir + "/Cargo.toml")
      (lib.fileset.maybeMissing (dir + "/Cargo.lock"))
      (dir + "/src")
      (lib.fileset.maybeMissing (dir + "/tests"))
    ];
in
lib.fileset.toSource {
  root = ./.;
  fileset = lib.fileset.unions (map crateFiles crates);
}
