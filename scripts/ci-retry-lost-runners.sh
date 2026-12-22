#!/usr/bin/env bash
# Run the failed jobs of a CI run or a release smoke test again if all they
# lacked was a runner.
#
# GitHub gives up on a job it finds no runner for within about 15 minutes,
# which happens to the macOS job when those runners are short. Such a job says
# nothing about the commit, unlike one that ran and failed: a run with one of
# those is left alone, so that a flaky test stays visible.
#
# Used by .github/workflows/ci-retry.yml. By hand:
#   ./scripts/ci-retry-lost-runners.sh <run-id> [--dry-run]

set -euo pipefail

REPO="${GITHUB_REPOSITORY:-versatiles-org/versatiles-rs}"
# The first attempt included.
MAX_ATTEMPTS=4
LOST_RUNNER="was not acquired by Runner"

RUN_ID="${1:?usage: $0 <run-id> [--dry-run]}"
DRY_RUN="${2:-}"

run=$(gh api "repos/$REPO/actions/runs/$RUN_ID")
field() { jq -r "$1" <<<"$run"; }

if [ "$(field .status)" != "completed" ]; then
	echo "Run $RUN_ID has not completed, nothing to do."
	exit 0
fi

attempt=$(field .run_attempt)
if [ "$attempt" -ge "$MAX_ATTEMPTS" ]; then
	echo "Run $RUN_ID was tried $attempt times already, giving up."
	exit 0
fi

# A branch has one CI run at a time, so running an old one again would cancel
# the one of a newer commit.
newest=$(gh api --method GET "repos/$REPO/actions/workflows/$(field .workflow_id)/runs" \
	-f branch="$(field .head_branch)" -F per_page=100 |
	jq --argjson repo "$(field .head_repository.id)" \
		'[.workflow_runs[] | select(.head_repository.id == $repo) | .run_number] | max')
if [ "$newest" != "$(field .run_number)" ]; then
	echo "Run $RUN_ID is not the newest of its branch, nothing to do."
	exit 0
fi

# "CI Success" only sums up the others.
jobs=$(gh api "repos/$REPO/actions/runs/$RUN_ID/attempts/$attempt/jobs?per_page=100" --jq \
	'.jobs[] | select(.name != "CI Success" and .conclusion != "success" and .conclusion != "skipped") | "\(.id) \(.name)"')
if [ -z "$jobs" ]; then
	echo "No job of run $RUN_ID failed, nothing to do."
	exit 0
fi

while read -r id name; do
	messages=$(gh api "repos/$REPO/check-runs/$id/annotations" --jq '.[].message')
	if [[ "$messages" != *"$LOST_RUNNER"* ]]; then
		echo "'$name' did not fail for lack of a runner, nothing to do."
		exit 0
	fi
	echo "'$name' got no runner."
done <<<"$jobs"

echo "Running the failed jobs of run $RUN_ID again, after attempt $attempt of $MAX_ATTEMPTS."
if [ "$DRY_RUN" != "--dry-run" ]; then
	gh run rerun "$RUN_ID" --repo "$REPO" --failed
fi
