#!/usr/bin/env bash
# Run all Rust quality checks across the workspace.
#
# Steps (in order): rustfmt, the copy of the release profile in
# versatiles/Cargo.toml, a LICENSE in every published crate, cargo check
# (no-default-features, server, cli, server+cli, default, all-features), clippy
# with -D warnings (whole workspace, then each crate with each feature alone via
# cargo-hack), tests with all features, the reduction cases' drawn features
# against MapLibre, doc build with -D warnings and the gdal feature, and the
# cargo-deny dependency policy.
#
# These mirror what CI checks, with one gap: CI also runs the test suite under
# the default and gdal feature sets, while this runs it only under
# --all-features. A green run here is therefore strong but not conclusive.
#
# Note that several steps use --all-features, so a local GDAL installation is
# required (scripts/install-gdal.sh).

cd "$(dirname "$0")/.."
PROJECT_DIR=$(pwd)

set +e

echo "=========================================="
echo "Rust Checks"
echo "=========================================="

echo "cargo fmt-all"
cargo fmt-all

# versatiles/Cargo.toml copies the release profile for `cargo install` (#291).
echo "release profile copy"
result=$(python3 scripts/check-release-profile.py 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: release profile copy"
   exit 1
fi

# Every published crate carries the licence text (#292).
echo "crate licences"
result=$(./scripts/check-crate-licenses.sh 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: crate licences"
   exit 1
fi

echo "cargo check"
result=$(cargo check --color=always --workspace --no-default-features --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi
echo "cargo check - server"
result=$(cargo check --color=always --workspace --no-default-features --features server --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi
echo "cargo check - cli"
result=$(cargo check --color=always --workspace --no-default-features --features cli --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi
echo "cargo check - server, cli"
result=$(cargo check --color=always --workspace --no-default-features --features server,cli --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi
# The feature set released binaries are built with. Bracketed by the
# server,cli and all-features checks above and below, but not implied by
# either: `default` also pulls in sftp.
echo "cargo check - default features"
result=$(cargo check --color=always --workspace --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi
echo "cargo check - all features"
result=$(cargo check --color=always --workspace --all-features --all-targets 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo check"
   exit 1
fi

echo "cargo clippy"
cd $PROJECT_DIR
result=$(cargo clippy --color=always --workspace --all-features --all-targets -- -D warnings 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo clippy"
   exit 1
fi

# Each crate on its own, with no features and with each feature alone. The
# workspace builds above cannot produce these: cargo enables a feature on a
# crate when any member asks for it. Mirrors "Linux: Features (checks)" in CI.
#
# Skipped rather than failed when cargo-hack is missing, as cargo-deny is below.
if command -v cargo-hack >/dev/null 2>&1; then
   echo "cargo hack clippy --each-feature"
   result=$(cargo hack clippy --color=always --workspace --each-feature --exclude-features gdal,bindgen --all-targets -- -D warnings 2>&1)
   if [ $? -ne 0 ]; then
      echo -e "$result\nERROR DURING: cargo hack clippy"
      exit 1
   fi
else
   echo "cargo hack clippy (skipped: not installed — cargo install cargo-hack)"
fi

# echo "cargo test"
# cd $PROJECT_DIR
# result=$(cargo test --color=always 2>&1)
# if [ $? -ne 0 ]; then
#    echo -e "$result\nERROR DURING: cargo test"
#    exit 1
# fi

echo "cargo test all features"
cd $PROJECT_DIR
result=$(cargo test --color=always --workspace --all-features 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo test all features"
   exit 1
fi

# The tests above check the reduction against the `drawn` written into each
# case in versatiles_pipeline/tests/reduce_cases/; this checks those `drawn`
# against MapLibre's own style-spec package, so a hand-written expectation
# cannot be wrong unnoticed. It installs the package into target/ on its first
# run, which needs the network, as the npx prettier of check-markdown.sh does.
#
# Skipped rather than failed when Node.js is missing, as cargo-deny is below.
cd $PROJECT_DIR
if command -v node >/dev/null 2>&1; then
   echo "reduction cases against MapLibre"
   result=$(node scripts/check-reduce-cases.mjs 2>&1)
   if [ $? -ne 0 ]; then
      echo -e "$result\nERROR DURING: reduction cases against MapLibre"
      exit 1
   fi
else
   echo "reduction cases against MapLibre (skipped: Node.js not installed)"
fi

# Matches the CI docs job exactly, `--features gdal` included: a broken
# intra-doc link inside a gdal-gated item is invisible without it, and CI
# treats every rustdoc warning as an error.
#
# `--document-private-items` is what makes this check reach the whole codebase.
# Without it rustdoc resolves links only in *public* items, so a broken link in
# anything `pub(crate)`, `pub(super)` or private is never checked — which is
# most of the code. Turning it on found 24 broken links, one of which named a
# `VPLFieldMeta::accepts` that does not exist and never did.
#
# Note this only checks real intra-doc links, `[`Foo`]`. A bare backtick
# mention of a type that no longer exists is invisible to rustdoc, so linking
# is what buys the guarantee — see DOCSTYLE.md, "Link, do not paraphrase".
echo "cargo doc"
cd $PROJECT_DIR
result=$(RUSTDOCFLAGS="-D warnings" cargo doc --color=always --workspace --no-deps --document-private-items --features gdal,versatiles_container/test 2>&1)
if [ $? -ne 0 ]; then
   echo -e "$result\nERROR DURING: cargo doc"
   exit 1
fi

# Dependency policy: RustSec advisories, the licence allow-list, and the
# crates.io-only source rule. Mirrors the "Linux: Dependencies" CI job; the
# policy and its exceptions live in deny.toml.
#
# Skipped rather than failed when cargo-deny is missing: it is a separate
# binary rather than part of the toolchain, so a contributor without it should
# still get a usable check run. CI always has it.
cd $PROJECT_DIR
if command -v cargo-deny >/dev/null 2>&1; then
   echo "cargo deny"
   result=$(cargo deny check 2>&1)
   if [ $? -ne 0 ]; then
      echo -e "$result\nERROR DURING: cargo deny"
      exit 1
   fi
else
   echo "cargo deny (skipped: not installed — brew install cargo-deny)"
fi

echo "Rust checks passed!"
exit 0
