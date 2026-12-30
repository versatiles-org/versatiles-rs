#!/usr/bin/env bash
# Run all quality checks: Rust, Node.js, and Markdown.
#
# Delegates to check-rust.sh, check-node.sh, and check-markdown.sh in order.
# Before that, clean-target.py deletes build files that have been unused for days.
# Run this before committing or opening a pull request.

cd "$(dirname "$0")/.."

set -e

# A failed cleanup says nothing about the code.
python3 scripts/clean-target.py || echo "clean-target.py failed, continuing with the checks"

./scripts/check-rust.sh
./scripts/check-node.sh
./scripts/check-markdown.sh

echo ""
echo "=========================================="
echo "All checks passed!"
echo "=========================================="

exit 0
