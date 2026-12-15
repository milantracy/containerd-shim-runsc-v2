#!/usr/bin/env bash
# Copyright 2026 The gVisor Authors.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Compares two integration runs (normally Go, then Rust) test by test:
# pass/fail status, the recorded observations (error texts, counts), and
# the normalized event stream. Does not need root.
#
#   tests/integration/compare.sh test-results/integration-go-... test-results/integration-rust-...
set -uo pipefail
A="${1:?usage: $0 RUN_A RUN_B}"; B="${2:?usage: $0 RUN_A RUN_B}"
diffs=0
status_of() { awk -F'\t' -v n="$2" '$3 == n { print $1 }' "$1/results.tsv"; }
for name in $(cut -f3 "$A/results.tsv" "$B/results.tsv" | sort -u); do
	sa="$(status_of "$A" "$name")"; sb="$(status_of "$B" "$name")"
	lines=()
	[ "$sa" = "$sb" ] || lines+=("  status: ${sa:-missing} -> ${sb:-missing}")
	for f in observed.txt events.norm; do
		if [ -f "$A/t/$name/$f" ] && [ -f "$B/t/$name/$f" ] && ! cmp -s "$A/t/$name/$f" "$B/t/$name/$f"; then
			lines+=("  $f:")
			while IFS= read -r l; do lines+=("    $l"); done < <(diff -u "$A/t/$name/$f" "$B/t/$name/$f" | tail -n +3)
		fi
	done
	if [ "${#lines[@]}" -gt 0 ]; then
		diffs=$((diffs + 1))
		echo "$name"
		printf '%s\n' "${lines[@]}"
	fi
done
echo "$diffs test(s) differ between $(basename "$A") and $(basename "$B")"
