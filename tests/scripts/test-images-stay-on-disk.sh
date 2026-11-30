#!/usr/bin/env bash
# No test holds a disk image in memory.
#
# A disk image belongs on disk. A test reads the structure it inspects -- a
# footer is the last 512 bytes, a header its own 1 KiB -- and compares
# images a mebibyte at a time (tests/common/mod.rs has the helpers). An
# image read whole into a Vec is held for as long as the test runs, and
# libtest runs many tests at once, so a few hundred MiB per test is
# gigabytes per test binary. The qemu suite read 512 MiB fixed images whole,
# three times each, to look at their last 512 bytes.
#
# The way back in is always one of these, so this refuses each in a tracked
# tests/ source file:
#
#   - a whole-file read: `fs::read(` or `.read_to_end(`;
#   - a buffer the size of a whole image or disk: `vec![0u8; ...` sized by
#     `virtual_size()` or `size_bytes()`;
#   - an in-memory image device: a type that implements `BlockRead` or
#     `BlockDevice` and holds its bytes in a `Vec<u8>`, a `Box<[u8]>` or a
#     map of them.
#
# A line that must hold a whole buffer anyway -- a fuzz case, which is a
# byte slice by definition -- says why with `image-in-memory: <reason>` on
# that line or the line above it. fuzz/ is not scanned: libFuzzer hands its
# targets byte slices, and fuzz/shared/walk.rs is that tier's device.
#
#   bash tests/scripts/test-images-stay-on-disk.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

fail() { echo "FAIL  $*" >&2; exit 1; }

# One `path:line: what` per offence in <file>, a file of the work tree
# <root>.
scan_file() {
    local root="$1" file="$2" names
    # Every type the file gives a block-device trait.
    names="$(grep -oE 'impl[^{]*(BlockRead|BlockDevice)[[:space:]]+for[[:space:]]+[A-Za-z_][A-Za-z0-9_]*' \
        "$root/$file" | awk '{print $NF}' | sort -u | tr '\n' ' ')"
    awk -v file="$file" -v names="$names" '
        BEGIN { n = split(names, list, " "); for (i = 1; i <= n; i++) device[list[i]] = 1 }
        function allowed() { return $0 ~ /image-in-memory:/ || prev ~ /image-in-memory:/ }
        {
            if (!allowed()) {
                if ($0 ~ /(^|[^A-Za-z0-9_])fs::read\(/ || $0 ~ /\.read_to_end\(/)
                    print file ":" FNR ": a whole-file read"
                if ($0 ~ /vec!\[0u8;[^]]*(virtual_size|size_bytes)\(\)/)
                    print file ":" FNR ": a buffer the size of a whole image"
            }
            # The declaration of a device type, gathered to its end.
            if (!open && match($0, /struct [A-Za-z_][A-Za-z0-9_]*/)) {
                name = substr($0, RSTART + 7, RLENGTH - 7)
                if (name in device) { open = 1; at = FNR; ok = allowed(); body = "" }
            }
            if (open) {
                body = body $0
                if ($0 ~ /[;}][[:space:]]*$/) {
                    if (!ok && body ~ /(Vec<u8>|Box<\[u8\]>|Map<[^>]*u8)/)
                        print file ":" at ": an in-memory image device (" name ")"
                    open = 0
                }
            }
            prev = $0
        }
    ' "$root/$file"
}

# Every offence in the tracked tests/ sources of the work tree <root>.
scan() {
    local file
    git -C "$1" ls-files -- 'tests/*.rs' | while IFS= read -r file; do
        scan_file "$1" "$file"
    done
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/images-stay-on-disk.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

# --- 1. The scan recognises every shape it refuses. ----------------------
#
# Without this a pattern that matched nothing -- a typo, an awk that reads
# a bracket differently -- would pass the real tree having checked nothing.
git -C "$SANDBOX" init -q
mkdir -p "$SANDBOX/tests/common" "$SANDBOX/src"
cat > "$SANDBOX/tests/bad.rs" <<'EOF'
struct Memory(Vec<u8>);
impl BlockRead for Memory {}
struct Sectors {
    size: u64,
    map: std::collections::BTreeMap<u64, [u8; 512]>,
}
impl fs_core::BlockDevice for Sectors {}
fn whole(p: &Path) {
    let bytes = std::fs::read(p).unwrap();
    f.read_to_end(&mut out).unwrap();
    let mut disk = vec![0u8; reader.virtual_size() as usize];
}
EOF
cat > "$SANDBOX/tests/common/fine.rs" <<'EOF'
struct Counting { inner: FileDevice, lens: Mutex<Vec<u64>> }
impl BlockRead for Counting {}
struct NotADevice(Vec<u8>);
fn fine(p: &Path) {
    let text = std::fs::read_to_string(p).unwrap();
    let footer = read_tail(p, 512);
    // image-in-memory: a fuzz case is a byte slice.
    let seed = std::fs::read(p).unwrap();
    let case = std::fs::read(p).unwrap(); // image-in-memory: one seed at a time
    let mut sector = vec![0u8; 512];
}
// image-in-memory: a 4 KiB structure, not an image.
struct Tiny(Vec<u8>);
impl BlockRead for Tiny {}
EOF
# Outside tests/, and untracked: neither is scanned.
printf 'fn f() { std::fs::read("x"); }\n' > "$SANDBOX/src/lib.rs"
printf 'fn f() { std::fs::read("x"); }\n' > "$SANDBOX/tests/untracked.rs"
git -C "$SANDBOX" add tests/bad.rs tests/common/fine.rs src/lib.rs

found="$(scan "$SANDBOX")"
expect=(
    "tests/bad.rs:1: an in-memory image device (Memory)"
    "tests/bad.rs:3: an in-memory image device (Sectors)"
    "tests/bad.rs:9: a whole-file read"
    "tests/bad.rs:10: a whole-file read"
    "tests/bad.rs:11: a buffer the size of a whole image"
)
for e in "${expect[@]}"; do
    grep -qF "$e" <<<"$found" || fail "the scan missed $e:"$'\n'"$found"
done
count="$(grep -c . <<<"$found")"
[[ "$count" -eq ${#expect[@]} ]] ||
    fail "the scan found $count lines, expected ${#expect[@]}:"$'\n'"$found"

# --- 2. The repository's tests hold no image in memory. -------------------
found="$(scan "$REPO")"
if [[ -n "$found" ]]; then
    echo "FAIL  these hold a disk image in memory; read regions and compare a mebibyte at a time" \
        "(tests/common/mod.rs), or say why with 'image-in-memory: <reason>':" >&2
    printf '%s\n' "$found" >&2
    exit 1
fi

echo "PASS  no test holds a disk image in memory"
