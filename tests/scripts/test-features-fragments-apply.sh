#!/usr/bin/env bash
# Applying features.d/ must replace the differencing-writes row, not append
# a contradictory one beside it.
#
# `features.d/README.md` keys a row by its first cell: a missing match appends
# a new row instead of replacing the old one. #180 added a Supported row for
# writes to differencing images with a longer first cell than the Refused row
# already in docs/features.md, so gathering the page leaves both saying what
# can be done. The check below also confirms the crate docs no longer call
# those writes TODO.
#
# Run with rust-fs-core checked out beside this repository, as it is in CI.
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SELF="$(basename "${BASH_SOURCE[0]}")"
fails=0
ok() { echo "ok    $1"; }
fail() { echo "FAIL  $1" >&2; fails=$((fails + 1)); }

GATHER=""
for candidate in \
    "${FS_CORE_DIR:-}/scripts/features-gather.sh" \
    "$REPO/../rust-fs-core/scripts/features-gather.sh" \
    "$REPO/../../rust-fs-core/scripts/features-gather.sh" \
    "$REPO/../../../rust-fs-core/scripts/features-gather.sh"
do
    if [ -f "$candidate" ]; then GATHER="$candidate"; break; fi
done
if [ -z "$GATHER" ]; then
    fail "no rust-fs-core checkout found: run with rust-fs-core beside this repository (chore lint provides it)"
    exit 1
fi

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/features-fragments.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

mkdir -p "$SANDBOX/docs"
cp "$REPO/docs/features.md" "$SANDBOX/docs/features.md"
cp -R "$REPO/features.d" "$SANDBOX/features.d"

if FS_CORE_CALLER="$SANDBOX" bash "$GATHER" 9.9.9 >"$SANDBOX/gather.log" 2>&1; then
    ok "features-gather.sh applied features.d/ to a copy of the page"
else
    fail "features-gather.sh refused the fragments: $(cat "$SANDBOX/gather.log")"
fi

rows="$(python3 - "$SANDBOX/docs/features.md" <<'PY'
import sys

section = None
rows = []
with open(sys.argv[1], encoding="utf-8") as f:
    for line in f:
        if line.startswith("## "):
            section = line[3:].strip()
        elif section == "Writing" and line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if cells and cells[0].startswith("Writes to differencing images"):
                rows.append(cells)
for cells in rows:
    print("|".join(cells))
PY
)"

count="$(printf '%s\n' "$rows" | grep -c . || true)"
if [ "$count" -eq 1 ]; then
    ok "the gathered Writing table has one differencing-writes row"
else
    fail "the gathered Writing table has $count differencing-writes rows, expected 1:"$'\n'"$rows"
fi

if printf '%s\n' "$rows" | grep -q '|Supported|'; then
    ok "the gathered differencing-writes row is Supported"
else
    fail "the gathered differencing-writes row is not Supported:"$'\n'"$rows"
fi

if printf '%s\n' "$rows" | grep -q '|Refused'; then
    fail "the gathered Writing table still has a Refused row for differencing writes:"$'\n'"$rows"
else
    ok "no Refused differencing-writes row survives the gather"
fi

stale_interface="$(python3 - "$SANDBOX/docs/features.md" <<'PY'
import sys

section = None
with open(sys.argv[1], encoding="utf-8") as f:
    for line in f:
        if line.startswith("## "):
            section = line[3:].strip()
        elif section == "Interfaces" and line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if (
                cells
                and "write" in cells[0]
                and "differencing image" in cells[0]
                and len(cells) > 1
                and cells[1].startswith("Not supported")
            ):
                print("|".join(cells))
PY
)"
if [ -n "$stale_interface" ]; then
    fail "the gathered Interfaces table still refuses CLI writes to a differencing image: $stale_interface"
else
    ok "the gathered Interfaces table no longer refuses CLI writes to a differencing image"
fi

if grep -q 'writes are still TODO' "$REPO/src/lib.rs"; then
    fail "src/lib.rs still says differencing writes are TODO"
else
    ok "src/lib.rs no longer says differencing writes are TODO"
fi

if [ "$fails" -eq 0 ]; then
    echo "$SELF: all checks passed"
fi
exit $((fails > 0))
