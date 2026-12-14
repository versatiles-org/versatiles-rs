# A CI check, not a package: don't install or ship what this builds. Its binary
# is built without optimisations, so it is much slower than a release. To
# install versatiles with Nix, use `pkgs.versatiles` from nixpkgs.
#
# Builds this checkout with nixpkgs' own recipe for `versatiles`, in the Nix
# build sandbox, to find out before a release whether nixpkgs can package it.
# The "Linux: Nix" job in .github/workflows/ci.yml runs it.
#
# nixpkgs-update tries every new release about ten days after it appears, and a
# failure there only shows in its logs
# (https://nixpkgs-update-logs.nix-community.org/versatiles/): nixpkgs stayed at
# 5.7.0 for months that way. The sandbox differs from CI in ways that matter,
# such as having no network and no CA certificates.
#
# The recipe is taken from nixpkgs rather than copied, so its test flags and
# skips stay current. Only what has to come from this checkout is replaced: the
# source, the version, and the Cargo dependencies, read from Cargo.lock instead
# of a hash that would change with every dependency update. One thing is added:
# the release profile's optimisations are switched off, see `env` below.
#
#   nix-build .github/nix/nixpkgs-check.nix -I nixpkgs=channel:nixpkgs-unstable

{
  pkgs ? import <nixpkgs> { },
}:

let
  inherit (pkgs) lib;
  root = ../..;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
in
pkgs.versatiles.overrideAttrs (old: {
  version = cargoToml.workspace.package.version;

  # nixpkgs builds and tests with `--profile release`, so the binary and its
  # test binary both go through a fat-LTO link on one core: 14.5 of the 24
  # minutes this took in CI. Of the 19 minutes left without LTO, 17 went into
  # compiling optimised code, and 3 seconds into running the tests. That made it
  # the slowest job on a release commit, with every release waiting for it.
  # Unoptimised, the build still finds what this check is for, such as failing
  # tests, no network or no CA certificates in the sandbox, and a wrong version.
  # It no longer shows an LTO link that runs out of time or memory on nixpkgs'
  # builders. The shipped release profile in Cargo.toml is unchanged.
  env = (old.env or { }) // {
    CARGO_PROFILE_RELEASE_LTO = "false";
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16";
    CARGO_PROFILE_RELEASE_OPT_LEVEL = "0";
  };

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
})
