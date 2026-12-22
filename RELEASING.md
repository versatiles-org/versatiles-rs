# Release Process

## Automated Release (Recommended)

### 1. Prepare

```bash
git checkout dev
git pull origin dev
./scripts/sync-version.sh  # Verify versions match
```

Releases are cut from `dev` — the script refuses to run on any other branch. It also
requires a clean working tree and that `origin/main` is an ancestor of `dev`; if `main`
has commits `dev` does not, sync first with `git merge --ff-only origin/main`.

The release notes are generated from the commit messages. For anything they
cannot say — a summary, upgrade instructions for a major release — commit
`.github/release-notes/vX.Y.Z.md` beforehand. It is put in front of the
generated notes for vX.Y.Z and for its prereleases (vX.Y.Z-rc.N). Commit it
before tagging: the workflow publishes the release on its own once the builds
succeed, so there is no reliable moment to edit the draft by hand.

### 2. Create Release

You can either provide the release type as an argument, or run the script without arguments for an interactive menu.

#### Interactive Mode

```bash
# Run without arguments to see interactive menu
./scripts/release-package.sh

# You'll see:
# Select release type:
#
# 1) patch   - Bug fixes, small improvements (x.y.Z)
# 2) minor   - New features, backward compatible (x.Y.0)
# 3) major   - Breaking changes (X.0.0)
# 4) release - Remove pre-release suffix (x.y.z-rc.N → x.y.z)
# 5) alpha   - Early development, unstable API (x.y.z-alpha.N)
# 6) beta    - Feature complete, testing phase (x.y.z-beta.N)
# 7) rc      - Release candidate, final testing (x.y.z-rc.N)
# 8) retry   - Re-release the current version unchanged (e.g. after a failed CI run)
# 9) resume  - Finish a release that stopped after its green release commit was pushed
# 10) Cancel
#
# Enter selection number:
```

#### Command-Line Mode

##### Stable Releases

```bash
# Patch release (2.3.1 → 2.3.2)
./scripts/release-package.sh patch

# Minor release (2.3.1 → 2.4.0)
./scripts/release-package.sh minor

# Major release (2.3.1 → 3.0.0)
./scripts/release-package.sh major
```

##### Prerelease Versions

The `alpha`, `beta` and `rc` keywords start a prerelease of the next **patch**
version. To start one for a minor or major version, give the version explicitly
(see below) and use the keywords from there on.

**Alpha releases** (early development, unstable):

```bash
# First alpha from 2.3.1 → 2.3.2-alpha.1
./scripts/release-package.sh alpha

# Increment alpha → 2.3.2-alpha.2
./scripts/release-package.sh alpha
```

**Beta releases** (feature complete, testing):

```bash
# From alpha to beta: 2.4.0-alpha.2 → 2.4.0-beta.1
./scripts/release-package.sh beta

# Increment beta → 2.4.0-beta.2
./scripts/release-package.sh beta
```

**Release candidates** (final testing):

```bash
# From beta to rc: 2.4.0-beta.2 → 2.4.0-rc.1
./scripts/release-package.sh rc

# Increment rc → 2.4.0-rc.2
./scripts/release-package.sh rc
```

**Explicit versions** — anything semver, as long as it is newer than the current
version. This is how a minor or major prerelease starts, and the only way to cut
a dev release:

```bash
# Start the 3.0.0 release candidates: 2.3.1 → 3.0.0-rc.1
./scripts/release-package.sh 3.0.0-rc.1

# A dev release (there is no `dev` keyword)
./scripts/release-package.sh 2.4.0-dev.1
```

**Graduating to stable**:

```bash
# From rc to stable: 2.4.0-rc.1 → 2.4.0
./scripts/release-package.sh patch
```

##### Retrying a Failed Release

If a release attempt fails after the version-bump commit has already landed on
`dev` — whether the CI run on that commit went red, or the tag was pushed but
its **release workflow** failed — fix the problem on `dev` with normal commits,
then retry **without** bumping the version again:

```bash
# Re-release the version already in Cargo.toml (no new version-bump commit)
./scripts/release-package.sh retry
```

`retry` reuses the version currently in `Cargo.toml`, skips the version bump and
release commit, and re-runs the rest of the pipeline (checks, push, CI wait,
fast-forward `main`, tag). If that version's tag already exists (the release was
tagged but its workflow failed), `retry` **moves** the tag to the new release
commit and re-pushes it, which retriggers the release workflow. It aborts only
if the release actually finished — detected via a finalized GitHub release.

##### Resuming an Interrupted Release

The script waits for CI before it touches `main` or creates the tag, which can
take twenty minutes. If it stops during or after that wait — the terminal was
closed, the machine slept, the network dropped — the release commit is on
`origin/dev` but `main` and the tag were never updated. The script prints a
note saying so when it stops. Finish the release with:

```bash
./scripts/release-package.sh resume
```

`resume` finds the `release: vX.Y.Z` commit for the version in `Cargo.toml`,
checks that `CI Success` passed on it, fast-forwards `main` to it and tags it.
It does not run the checks or push `dev`, and commits that landed on `dev`
after the release commit stay out of the release. If CI on the release commit
is red, fix forward and use `retry` instead; if the tag is already on origin,
the release workflow has started and `resume` refuses.

While it waits for CI, the script keeps macOS from idle-sleeping
(`caffeinate`); closing the lid still sleeps the machine. If `gh run watch`
drops out, the script asks GitHub for the run's actual result and keeps
watching; only a red run counts as a CI failure.

This script will:

- Check the branch, a clean tree, `cargo-deny`, `gh auth status`, and that
  `origin/main` is an ancestor of `dev`
- Run `cargo fmt-check` and `cargo deny check`, the two checks most likely to
  turn the release CI red. Everything else in `./scripts/check.sh` is checked by
  CI, which the release waits for
- Set the new version in the Cargo manifests, `Cargo.lock`, `package.json` and
  `package-lock.json` (`cargo release version` only edits files)
- Create the signed release commit (`git commit -S`)
- Push `dev` and wait for CI to pass on that exact commit
- Fast-forward `main` to dev's tip (`git push origin dev:main`)
- Create a signed tag (`git tag -s`) on the green commit and push it

There is no separate push step: the script does all of it, in that order, because
branch protection on `main` requires the tip to carry a green `CI Success` check and
the `v*` tag ruleset should only fire once the commit is known good.

Pushing the tag triggers GitHub Actions which will:

- Refuse to run unless `CI Success` passed on the tagged commit
- Validate version synchronization
- Build CLI binaries for 8 platforms (Linux gnu/musl x64/arm64, macOS x64/arm64, Windows x64/arm64)
- Build NAPI-RS bindings for Node.js (8 platform-specific .node files)
- Upload CLI binaries to GitHub release
- Package NAPI bindings using NAPI-RS
- Publish to npmjs.com (main package + 8 platform-specific packages)
- Publish the crates to crates.io (stable releases only)
- Trigger Docker and Homebrew workflows (stable releases only)
- Start the release smoke test, for prereleases too

### 3. Verify

Check the result of the release smoke test. It downloads every published file
and runs it on the platform it is for — the CLI archives, the `.deb` packages
and the npm package on all eight platforms. The release workflow starts it as a
run of its own, so a failure there doesn't show in the release workflow. To run
it again, or for an older release:

```bash
gh workflow run release-smoke-test.yml -f tag=vX.Y.Z
```

For a quick check by hand:

```bash
# Check npm
npm view @versatiles/versatiles-rs

# Check platform packages
npm view @versatiles/versatiles-rs-darwin-arm64
npm view @versatiles/versatiles-rs-linux-x64-gnu

# Check GitHub
gh release view v2.3.2
```

## Prerelease Publishing Behavior

When you publish a prerelease version:

### npm Distribution

- **Alpha**: Published with `--tag alpha`
  - Install: `npm install @versatiles/versatiles-rs@alpha`
- **Beta**: Published with `--tag beta`
  - Install: `npm install @versatiles/versatiles-rs@beta`
- **RC**: Published with `--tag rc`
  - Install: `npm install @versatiles/versatiles-rs@rc`
- **Dev**: Published with `--tag dev`
  - Install: `npm install @versatiles/versatiles-rs@dev`
- **Stable**: Published with `--tag latest` (default)
  - Install: `npm install @versatiles/versatiles-rs`

### GitHub Release

- Marked as "Pre-release" (not "Latest")
- CLI binaries available for download
- Does not update "latest" release badge

### Docker, Homebrew & crates.io

- **Skipped for all prereleases**
- Only published or triggered on stable releases

### Version Examples

```bash
# List all versions including prereleases
npm view @versatiles/versatiles-rs versions

# Get current alpha version
npm view @versatiles/versatiles-rs@alpha version

# Install specific prerelease
npm install @versatiles/versatiles-rs@2.4.0-beta.2
```

## Manual npm Publish (Fallback)

If automated publishing fails, you'll need to rebuild the NAPI bindings locally for each platform:

```bash
cd versatiles_node

# Ensure versions match
npm version $(grep -m1 '^version = ' ../Cargo.toml | sed 's/version = "\(.*\)"/\1/') --no-git-tag-version

# Build for your current platform (example for macOS ARM64)
npm run build

# For cross-platform builds, you'll need:
# - Linux: Docker or cross-compilation toolchain
# - macOS: Access to both x64 and ARM64 machines
# - Windows: Windows build environment or cross-compilation

# Once all .node files are in versatiles_node/, generate platform packages
npm run artifacts

# Publish
npm login
for pkg in npm/*/*.tgz; do
  npm publish "$pkg" --access public
done
# Add the platform packages as optionalDependencies; don't commit this change
npx tsx scripts/platform-packages.ts add "$(node -p "require('./package.json').version")" npm
npm publish --access public --ignore-scripts
git restore package.json
```

**Note:** Manual cross-platform building is complex. If only some platforms failed, you can download the successful `.node` files from the workflow artifacts in GitHub Actions.

## Version Strategy

- **Patch** (x.y.Z): Bug fixes, small improvements
- **Minor** (x.Y.0): New features; may change the parts listed below as not strictly versioned
- **Major** (X.0.0): Breaking changes to the public contract
- **Alpha** (x.y.z-alpha.N): Early development, unstable API
- **Beta** (x.y.z-beta.N): Feature complete, testing phase
- **RC** (x.y.z-rc.N): Release candidate, final testing
- **Dev** (x.y.z-dev.N): Daily builds, experimental features (explicit version only)

We follow Semantic Versioning 2.0.0 with prerelease identifiers, for the parts
of the project that are its public contract:

- the container formats: a file written by one version is read by every later
  one of the same major version;
- the commands `convert`, `probe` and `serve` and their documented options;
- the URLs the server serves tiles and TileJSON under, as documented:
  `/tiles/{name}/{z}/{x}/{y}` with an optional extension, and
  `/tiles/{name}/tiles.json`. Other spellings that happen to be answered are
  not part of it.

A breaking change to any of these needs a major release.

Other parts may change in a minor release. A major release for each of them
would mean one every few weeks, and a version number that says nothing:

- the pipeline language (VPL) and its operations: parameters, defaults, and
  what an operation does in a case it handled badly before;
- the HTTP status codes of everything but a tile with data (which is a 200),
  and response headers;
- the Rust API of the crates, which exists for the CLI and the Node.js
  package first.

The rule that goes with it: such a change is never silent. It is listed in the
"Upgrading" section of the release notes
(`.github/release-notes/vX.Y.Z.md`, written by hand), and where a parameter is
removed, using it is an error that names the replacement. A patch release
changes none of this.

For a Rust crate depending on `versatiles`, this means `^5.0` can pick up a
breaking API change on `cargo update`. Pin the minor version (`~5.1`) to rule
that out.

### Typical Prerelease Progression

```text
2.3.1 (stable)
  ↓ 2.4.0-alpha.1 (explicit version, to start a minor prerelease)
2.4.0-alpha.1
  ↓ alpha (increment)
2.4.0-alpha.2
  ↓ beta (graduate)
2.4.0-beta.1
  ↓ rc (graduate)
2.4.0-rc.1
  ↓ release (graduate to stable; `patch` does the same here)
2.4.0 (stable)
```

## Troubleshooting

### Version Mismatch Error

If pre-flight checks fail with version mismatch:

```bash
./scripts/sync-version.sh --fix
git add versatiles_node/package.json
git commit -m "chore: sync package.json version"
```

### npm Publish Failed

Check what was published:

```bash
npm view @versatiles/versatiles-rs versions
npm view @versatiles/versatiles-rs-darwin-arm64 versions
```

Re-publish missing packages manually (see Manual npm Publish section above).

### Rollback a Release

1. **Delete tag**:

   ```bash
   git push origin :refs/tags/vX.Y.Z
   git tag -d vX.Y.Z
   ```

2. **Deprecate npm packages** (can't unpublish after 72 hours):

   ```bash
   npm deprecate @versatiles/versatiles-rs@X.Y.Z "This version was incorrectly published and should not be used"
   ```

## Configuration

### GitHub Secrets Required

npm publishing uses trusted publishing (OIDC) and needs no token; the rest do:

- `NPM_TOKEN`: Fallback automation token for npm, with publish permissions to the @versatiles scope
- `CRATES_IO_TOKEN`: Publishes the crates to crates.io
- `RELEASE_APP_PRIVATE_KEY`, with the variable `RELEASE_APP_CLIENT_ID`: a
  versatiles-org GitHub App with Actions read and write, installed on
  `versatiles-docker` and `homebrew-versatiles`. The release uses it to trigger
  their workflows
- `DOCKERHUB_USERNAME`, `DOCKERHUB_TOKEN`: Docker Hub login for the Linux build containers

### Local Tools Required

- cargo-release: `cargo install cargo-release`
- cargo-deny: `brew install cargo-deny` or `cargo install cargo-deny`
- GitHub CLI: `brew install gh` or `apt install gh`, logged in (`gh auth login`)
- A git signing key (GPG or SSH): the release commit and tag are signed
- Node.js >= 22.12

## Reference

- GitHub Actions workflow: `.github/workflows/release.yml`
- Version sync script: `scripts/sync-version.sh`
- Local release script: `scripts/release-package.sh`
