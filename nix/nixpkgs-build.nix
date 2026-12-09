# Builds this checkout with nixpkgs' own recipe for `versatiles`, in the Nix
# build sandbox, to find out before a release whether nixpkgs can package it.
#
# nixpkgs-update tries every new release about ten days after it appears, and a
# failure there only shows in its logs
# (https://nixpkgs-update-logs.nix-community.org/versatiles/): nixpkgs stayed at
# 5.7.0 for months that way. The sandbox differs from CI in ways that matter,
# such as having no network and no CA certificates.
#
# The recipe is taken from nixpkgs rather than copied, so its test flags and
# skips stay current. Replaced are what has to come from this checkout (the
# source, the version, and the Cargo dependencies, read from Cargo.lock instead
# of a hash that would change with every dependency update) and which packages
# are built.
#
#   nix-build nix/nixpkgs-build.nix -I nixpkgs=channel:nixpkgs-unstable

{
  pkgs ? import <nixpkgs> { },
}:

let
  inherit (pkgs) lib;
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
in
pkgs.versatiles.overrideAttrs (_: {
  version = cargoToml.workspace.package.version;

  # Build outputs and dependencies of a local checkout would otherwise be
  # copied into the store, several GB of them.
  src = lib.cleanSourceWith {
    src = lib.cleanSource root;
    filter =
      path: _type:
      !builtins.elem (baseNameOf path) [
        "target"
        "node_modules"
      ];
  };

  cargoDeps = pkgs.rustPlatform.importCargoLock {
    lockFile = root + "/Cargo.lock";
    # For the dependency on a gdal commit, which would otherwise need its hash
    # written here.
    allowBuiltinFetchGit = true;
  };

  # Only the CLI, which is all the package installs. The recipe builds the
  # whole workspace, so it also links the Node bindings with full LTO, at the
  # same time as the CLI; together they need more memory than a container with
  # 8 GB has, and they double the build time without testing anything more.
  cargoBuildFlags = [
    "-p"
    "versatiles"
  ];
})
