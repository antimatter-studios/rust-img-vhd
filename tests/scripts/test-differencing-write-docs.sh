#!/usr/bin/env bash
# The published docs no longer say differencing writes are refused.
#
# #180 made writes to differencing images work: write_at uses write_sparse
# and marks only the written sectors in the child's bitmap, so every other
# sector reads through to its parent. Some docs and comments still told
# callers the old refusal (#185):
#
#   - src/reader.rs, on VhdReader::writable;
#   - src/capi.rs, on vhd_open_rw;
#   - include/img_vhd.h, on vhd_open_rw;
#   - tests/scripts/test-features-fragments-apply.sh, in its header.
#
# The stale phrases are written as extended regular expressions with
# `[[:space:]]+`, so this guard's own source does not contain the literal
# claim it refuses.
#
#   bash tests/scripts/test-differencing-write-docs.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fails=0
ok() { echo "ok    $1"; }
fail() { echo "FAIL  $1" >&2; fails=$((fails + 1)); }

STALE=(
    'until[[:space:]]+the[[:space:]]+differencing[[:space:]]+write[[:space:]]+path[[:space:]]+lands'
    'until[[:space:]]+that[[:space:]]+path[[:space:]]+lands'
    'differencing[[:space:]]+rejects[[:space:]]+with'
    'still[[:space:]]+say[[:space:]]+those[[:space:]]+writes[[:space:]]+are[[:space:]]+TODO'
)

# Every tracked line under src/, include/ and tests/ that makes one of the
# stale claims, as `path:line:text`.
scan() {
    local root="$1" pattern
    for pattern in "${STALE[@]}"; do
        git -C "$root" grep -nIiE -e "$pattern" -- src include tests || true
    done
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/differencing-write-docs.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

# --- 1. The scan recognises every stale claim it refuses. ------------------
#
# Fixtures are assembled from pieces so the exact literal never appears in
# this tracked file.
git -C "$SANDBOX" init -q
mkdir -p "$SANDBOX/src" "$SANDBOX/include" "$SANDBOX/tests/scripts"
bad1="until the differencing write"" path lands"
bad2="until that"" path lands"
bad3="differencing rejects"" with Error::ReadOnly"
bad4="still say those"" writes are TODO"
printf '%s\n' "$bad1" "$bad2" "$bad3" "$bad4" >"$SANDBOX/src/lib.rs"
printf 'Differencing writes mark only the written sectors in the child.\n' >"$SANDBOX/include/img_vhd.h"
printf 'Differencing writes mark only the written sectors in the child.\n' >"$SANDBOX/tests/scripts/clean.sh"
git -C "$SANDBOX" add src/lib.rs include/img_vhd.h tests/scripts/clean.sh

found="$(scan "$SANDBOX" | sort -u)"
count="$(printf '%s\n' "$found" | grep -c . || true)"
if [ "$count" -eq 4 ]; then
    ok "the scan found all four stale claims"
else
    fail "the scan found $count stale claims, expected 4:"$'\n'"$found"
fi

# --- 2. Source, header and tests make none of the stale claims. ------------
found="$(scan "$REPO" | sort -u)"
if [ -n "$found" ]; then
    fail "these docs still claim differencing writes are refused:"$'\n'"$found"
else
    ok "src/, include/ and tests/ make no stale refusal claim about differencing writes"
fi

# --- 3. The reader's writable field describes the flag and every subtype. ---
reader_doc="$(awk '
    /^[[:space:]]*\/\/\// { doc = doc $0 "\n"; next }
    /^[[:space:]]*writable:[[:space:]]*bool,/ { printf "%s", doc; exit }
    { doc = "" }
' "$REPO/src/reader.rs")"
reader_ok=1
for want in "opened RW" "fixed" "dynamic" "differencing" "path"; do
    grep -qiF -- "$want" <<<"$reader_doc" || reader_ok=0
done
if grep -qi 'rejects' <<<"$reader_doc"; then reader_ok=0; fi
if [ "$reader_ok" -eq 1 ]; then
    ok "the VhdReader::writable field doc says RW opens gate an existing write path"
else
    fail "the VhdReader::writable field doc does not describe writes for every subtype:"$'\n'"$reader_doc"
fi

# --- 4. The C ABI docs say differencing writes mark written sectors. --------
capi_doc="$(awk '
    /^[[:space:]]*\/\/\// { doc = doc $0 "\n"; next }
    /^[[:space:]]*#\[/ { next }
    /pub unsafe extern "C" fn vhd_open_rw\(/ { printf "%s", doc; exit }
    { doc = "" }
' "$REPO/src/capi.rs")"
capi_ok=1
for want in "differencing" "written sectors" "reads through" "parent"; do
    grep -qiF -- "$want" <<<"$capi_doc" || capi_ok=0
done
if grep -qF 'FS_CORE_READ_ONLY' <<<"$capi_doc"; then capi_ok=0; fi
if [ "$capi_ok" -eq 1 ]; then
    ok "the vhd_open_rw Rust doc says differencing writes mark only written sectors"
else
    fail "the vhd_open_rw Rust doc still refuses or omits differencing writes:"$'\n'"$capi_doc"
fi

header_doc="$(awk '
    /\/\*/ { block = ""; in_block = 1 }
    in_block { block = block $0 "\n" }
    /\*\// { in_block = 0; last = block }
    /vhd_open_rw[[:space:]]*\(/ { printf "%s", last; exit }
' "$REPO/include/img_vhd.h")"
header_ok=1
for want in "differencing" "written sectors" "reads through" "parent"; do
    grep -qiF -- "$want" <<<"$header_doc" || header_ok=0
done
if grep -qF 'FS_CORE_READ_ONLY' <<<"$header_doc"; then header_ok=0; fi
if [ "$header_ok" -eq 1 ]; then
    ok "the vhd_open_rw C header comment says differencing writes mark only written sectors"
else
    fail "the vhd_open_rw C header comment still refuses or omits differencing writes:"$'\n'"$header_doc"
fi

if [ "$fails" -eq 0 ]; then
    echo "all differencing-write doc checks passed"
fi
exit $((fails > 0))
