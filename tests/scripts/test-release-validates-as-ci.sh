#!/usr/bin/env bash
# release.yml validates the crate against qemu-img before it publishes, and
# has to build that test as ci.yml does. v0.9.0 did not: the C ABI had moved
# behind the `ffi` feature, ci.yml asked for it and release.yml did not, so
# the test compiled on every pull request and not on the tag, and nothing was
# published (run 51203242932).
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# features FILE: each distinct --features value a qemu_validation test run in
# FILE passes, one per line, its names sorted.
features() {
    grep -E '^[^#]*cargo test .*--test qemu_validation' "$1" |
        sed -nE 's/.*--features[ =]([^ ]+).*/\1/p' |
        while IFS= read -r list; do
            tr ',' '\n' <<<"$list" | sort | paste -sd, -
        done | sort -u
}

fails=0
ci="$(features "$ROOT/.github/workflows/ci.yml")"
release="$(features "$ROOT/.github/workflows/release.yml")"
if [ -z "$ci" ] || [ "$(wc -l <<<"$ci")" -ne 1 ]; then
    echo "FAIL  ci.yml must run qemu_validation with one set of features, found: '$ci'" >&2
    fails=$((fails + 1))
fi
if [ "$release" != "$ci" ]; then
    echo "FAIL  release.yml runs qemu_validation with '$release', and ci.yml with '$ci'" >&2
    fails=$((fails + 1))
fi

[ "$fails" -eq 0 ] || exit 1
echo "PASS  release.yml runs qemu_validation with the features ci.yml does ($ci)"
