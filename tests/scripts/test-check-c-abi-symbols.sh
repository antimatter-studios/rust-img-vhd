#!/usr/bin/env bash
# scripts/check-c-abi-symbols.sh passes an archive defining every declared
# function, and fails one missing a function, an empty header and a missing
# archive (#176). A gate that cannot fail is no gate.
#
#   bash tests/scripts/test-check-c-abi-symbols.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CHECK="$REPO/scripts/check-c-abi-symbols.sh"
SELF="$(basename "${BASH_SOURCE[0]}")"

fails=0
ok()   { echo "ok    $*"; }
fail() { echo "FAIL  $*" >&2; fails=$((fails + 1)); }

command -v cc >/dev/null || { echo "FAIL  $SELF needs cc (a C compiler) to build its stand-in archive" >&2; exit 1; }
command -v ar >/dev/null || { echo "FAIL  $SELF needs ar to build its stand-in archive" >&2; exit 1; }

mkdir -p "$REPO/tmp"
work="$(mktemp -d "$REPO/tmp/c-abi-symbols.XXXXXX")"
trap 'rm -rf "$work"' EXIT

cat >"$work/h.h" <<'EOF'
#include <stdint.h>
typedef struct FsCoreDevice FsCoreDevice;
typedef int (*FsCoreReadCb)(void *ctx, uint64_t offset);
/* vhd_comment(void) is prose, not a declaration. */
FsCoreDevice *vhd_open(const char *path);
FsCoreDevice *vhd_create_fixed(const char *path, uint64_t virtual_size_bytes);
void fs_core_close(FsCoreDevice *dev);
EOF
printf 'void *vhd_open(const char *p){(void)p;return 0;}\nvoid *vhd_create_fixed(const char *p, unsigned long n){(void)p;(void)n;return 0;}\nvoid fs_core_close(void *d){(void)d;}\n' >"$work/all.c"
printf 'void *vhd_open(const char *p){(void)p;return 0;}\nvoid fs_core_close(void *d){(void)d;}\n' >"$work/short.c"
for v in all short; do
    cc -c "$work/$v.c" -o "$work/$v.o" && ar rcs "$work/lib$v.a" "$work/$v.o" \
        || { echo "FAIL  could not build the stand-in archive lib$v.a" >&2; exit 1; }
done
printf '/* nothing declared */\n' >"$work/empty.h"

out="$(bash "$CHECK" "$work/liball.a" "$work/h.h" 2>&1)"
if [ $? -eq 0 ] && grep -q 'all 3 declared' <<<"$out"; then ok "a complete archive passes, and all 3 declarations were read"; else fail "complete archive: $out"; fi

out="$(bash "$CHECK" "$work/libshort.a" "$work/h.h" 2>&1)"
if [ $? -ne 0 ] && grep -q 'vhd_create_fixed' <<<"$out"; then ok "a missing function fails and is named"; else fail "missing function: $out"; fi

out="$(bash "$CHECK" "$work/liball.a" "$work/empty.h" 2>&1)"
if [ $? -ne 0 ]; then ok "a header with no readable declaration fails"; else fail "empty header passed: $out"; fi

out="$(bash "$CHECK" "$work/nope.a" "$work/h.h" 2>&1)"
if [ $? -ne 0 ]; then ok "a missing archive fails"; else fail "missing archive passed: $out"; fi

if [ "$fails" -gt 0 ]; then
    echo "$SELF: $fails check(s) failed" >&2
    exit 1
fi
echo "$SELF: all checks passed"
