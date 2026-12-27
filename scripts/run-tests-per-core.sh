#!/usr/bin/env bash
#
# Runs the tests of one test program in several processes, one for each core.
#
# Meant for coverage, as Cargo's runner, which starts every test program with it:
#
#   CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=scripts/run-tests-per-core.sh
#
# All threads of a program count in the same coverage counters, and wait for each
# other to do so: four planet tests took 4 s in one thread and 37 s in four. So
# every process has one test thread, and is tied to its core where `taskset`
# exists, so that a test that starts threads of its own does not slow down either.

set -uo pipefail

program=$1
shift

# macOS removes the `DYLD_*` variables that Cargo sets from everything a script
# starts, and the tests of a proc-macro crate then miss Rust's own library.
if [[ $(uname) == Darwin ]]; then
	DYLD_FALLBACK_LIBRARY_PATH=$(rustc --print target-libdir)
	export DYLD_FALLBACK_LIBRARY_PATH
fi

tests=()
while IFS= read -r line; do
	[[ $line == *": test" ]] && tests+=("${line%: test}")
done < <("$program" "$@" --list --format terse)

if [ ${#tests[@]} -eq 0 ]; then
	# None, or no list. Running it as usual tells which.
	exec "$program" "$@"
fi

# `nproc` knows how many cores this process may use, but macOS has none.
cores=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)
groups=$((cores < ${#tests[@]} ? cores : ${#tests[@]}))
logs=$(mktemp -d)

pids=()
for ((group = 0; group < groups; group++)); do
	names=()
	for ((i = group; i < ${#tests[@]}; i += groups)); do
		names+=("${tests[i]}")
	done
	# The filters are in the list of names already.
	command=("$program" --test-threads=1)
	[[ " $* " == *" --quiet "* ]] && command+=(--quiet)
	command+=(--exact "${names[@]}")
	if command -v taskset >/dev/null; then
		command=(taskset -c "$group" "${command[@]}")
	fi
	"${command[@]}" >"$logs/$group.log" 2>&1 &
	pids+=($!)
done

status=0
for ((group = 0; group < groups; group++)); do
	wait "${pids[group]}" || status=$?
	cat "$logs/$group.log"
	rm "$logs/$group.log"
done
rmdir "$logs"
exit $status
