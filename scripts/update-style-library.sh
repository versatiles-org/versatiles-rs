#!/usr/bin/env bash
# Update the copy of @versatiles/style that `versatiles serve` runs to build
# styles (Cargo feature `styles`).
#
# USAGE
#   ./scripts/update-style-library.sh          # the latest release
#   ./scripts/update-style-library.sh v9.2.0   # a certain release
#
# Downloads the browser bundle from the GitHub release of versatiles-style and
# replaces the files in versatiles/src/server/styles/library/, and what Node.js
# builds with it, which the tests compare with (needs Node.js). Run
# `cargo test -p versatiles --features styles styles` afterwards.
#
# `options` in the server config are passed to this library unchanged, so its
# next major version can break existing configs. It has to wait for a major
# version of versatiles, and this script refuses it.

set -euo pipefail
cd "$(dirname "$0")/../versatiles/src/server/styles/library"

repo="https://github.com/versatiles-org/versatiles-style"
tag="${1:-}"
if [ -z "$tag" ]; then
	# The release page redirects to the latest tag, without the API's rate limit.
	tag=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
	tag="${tag##*/}"
fi

old=$(cat VERSION 2>/dev/null || true)
new="${tag#v}"
if [ -n "$old" ] && [ "${old%%.*}" != "${new%%.*}" ]; then
	echo "$old -> $new is a new major version: it has to wait for a major version of versatiles" >&2
	exit 1
fi

temp=$(mktemp -d)
trap 'rm -f "$temp/style.tar.gz" "$temp/versatiles-style.js"; rmdir "$temp"' EXIT

curl -fsSL -o "$temp/style.tar.gz" "$repo/releases/download/$tag/versatiles-style.tar.gz"
member=$(tar -tzf "$temp/style.tar.gz" | grep -E '(^|/)versatiles-style\.js$')
tar -xzOf "$temp/style.tar.gz" "$member" >"$temp/versatiles-style.js"
test -s "$temp/versatiles-style.js"

# Without the reference to the source map, which is not copied.
sed '/^\/\/# sourceMappingURL=/d' "$temp/versatiles-style.js" >versatiles-style.js
curl -fsSL -o LICENSE "https://raw.githubusercontent.com/versatiles-org/versatiles-style/$tag/LICENSE.md"
echo "$new" >VERSION
node ../../../../../scripts/build-style-references.mjs
echo "@versatiles/style: ${old:-none} -> $new"
