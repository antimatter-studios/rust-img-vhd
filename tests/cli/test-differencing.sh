# A differencing image reads through to its parent: a sector the child
# holds is the child's, every other is the parent's.
#
# Nothing here or in the oracle creates a differencing VHD (qemu-img:
# "Backing file not supported for file format 'vpc'"), so the child is a
# dynamic image qemu-io wrote, turned into a child of the parent by
# make-differencing.py, which rewrites three fields from the specification.
# The expected bytes are the parent's raw image, from qemu-img, with the
# child's writes laid over it by dd: no step of the expectation goes
# through this crate.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1
MAKE_DIFFERENCING="$(dirname "$0")/make-differencing.py"
[ -f "$MAKE_DIFFERENCING" ] || MAKE_DIFFERENCING="$REPO/tests/cli/make-differencing.py"

# Record the qemu-io actually resolved at run time, never a pinned one.
qemu_io_version="$(qemu-io --version | sed -n '1p')"
echo "== qemu-io: $qemu_io_version"
check "qemu-io reports a version" test -n "$qemu_io_version"

MiB=1048576
qemu-img create -q -f vpc parent.vhd 8M
qemu-io -f vpc -c "write -P 0x11 0 $((6 * MiB))" parent.vhd >/dev/null
qemu-img create -q -f vpc child.vhd 8M
# Inside a block the parent also has, and one sector past the parent's
# data. qemu-io allocates both blocks whole, 0xee and 0xdd where it wrote
# and zeros around them; make-differencing.py marks only the written
# sectors as the child's, so the zeros around them must read through.
qemu-io -f vpc -c "write -P 0xee 1024 1536" -c "write -P 0xdd $((7 * MiB)) 512" \
    -c "write -P 0x99 $((3 * MiB)) 512" child.vhd >/dev/null
python3 "$MAKE_DIFFERENCING" child.vhd parent.vhd 2:3 $((7 * MiB / 512)):1
check "make-differencing.py turned the child into one" test $? -eq 0

qemu-img convert -f vpc -O raw parent.vhd want.raw
cp want.raw parent.before.raw
printf '\356%.0s' $(seq 1536) | dd of=want.raw bs=1 seek=1024 conv=notrunc 2>/dev/null
printf '\335%.0s' $(seq 512) | dd of=want.raw bs=1 seek=$((7 * MiB)) conv=notrunc 2>/dev/null

img.vhd child.vhd info >child.json
jq_check "the child reports itself differencing" '.vhd.disk_type == "differencing"' child.json
jq_check "the child's backing is its parent's name" '.backing == "parent.vhd"' child.json
jq_check "the child names its parent's unique id" \
    ".vhd.parent.unique_id == \"$(img.vhd parent.vhd get vhd.unique_id --text)\"" child.json

# The 0x99 sector at 3 MiB is in a block the child allocated and marked
# none of: it is the parent's 0x11, not the child's 0x99.
img.vhd child.vhd read >child.raw
same "the child reads through to its parent where it holds nothing" child.raw want.raw

# Opened from another directory: the parent is found beside the child,
# not in the working directory.
mkdir elsewhere
(cd elsewhere && img.vhd ../child.vhd read >../from-elsewhere.raw)
same "the parent is found beside the child" from-elsewhere.raw want.raw

# Writes land in the child, marking only the sectors written; every
# other sector still reads through to the parent. The expected image is
# the parent's raw bytes from qemu-img with dd overlaying the writes:
# no step of the expectation goes through this crate.
overlay() {
    dd if="$3" of="$1" bs=1 seek="$2" conv=notrunc 2>/dev/null
}
cp parent.vhd parent.before

head -c 512 /dev/zero | tr '\0' '\173' >full.bin
head -c 16 /dev/zero | tr '\0' '\134' >partial.bin

# A full sector over a clear bit inside a block the child allocated:
# before the write it reads through to the parent's 0x11.
img.vhd child.vhd write --offset 2560 <full.bin >w1.json
jq_check "write reports the full sector" '.offset == 2560 and .bytes == 512' w1.json
overlay want.raw 2560 full.bin

# A partial sector over a clear bit inside an allocated block: the rest
# of the sector must be the parent's 0x11, not zero or stale bytes.
img.vhd child.vhd write --offset $((6 * 512 + 16)) <partial.bin >w2.json
jq_check "write reports the partial sector" ".offset == $((6 * 512 + 16)) and .bytes == 16" w2.json
overlay want.raw $((6 * 512 + 16)) partial.bin

# A partial sector in a block the child has not allocated: allocating
# it must preserve the parent's bytes around the write.
img.vhd child.vhd write --offset $((5 * MiB + 100)) <partial.bin >w3.json
jq_check "write reports the new block's partial sector" ".offset == $((5 * MiB + 100)) and .bytes == 16" w3.json
overlay want.raw $((5 * MiB + 100)) partial.bin

# qemu-io's vpc driver does not resolve a backing parent: it reads the
# child's own marked sectors and treats unmarked ones as zeros. Read
# only the sectors the child's bitmap marks, so qemu-io cross-validates
# the child's bytes directly: the 0xee and 0xdd sectors make-differencing.py
# marked, the full 0x7b sector written above, and both sectors the partial
# writes marked, each with the parent's 0x11 filled around its 0x5c payload.
qemu_io_read() {
    local what="$1" pattern="$2" offset="$3" length="$4"
    check "$what" qemu-io -f vpc -c "read -q -P $pattern $offset $length" child.vhd
}
qemu_io_read "qemu-io reads the child's marked 0xee sectors" 0xee 1024 1536
qemu_io_read "qemu-io reads the child's marked 0xdd sector" 0xdd $((7 * MiB)) 512
qemu_io_read "qemu-io reads the full 0x7b sector written over the parent" 0x7b 2560 512
qemu_io_read "qemu-io reads the parent's 0x11 before the partial sector's payload" \
    0x11 $((6 * 512)) 16
qemu_io_read "qemu-io reads the partial sector's 0x5c payload" 0x5c $((6 * 512 + 16)) 16
qemu_io_read "qemu-io reads the parent's 0x11 after the partial sector's payload" \
    0x11 $((6 * 512 + 32)) 480
qemu_io_read "qemu-io reads the parent's 0x11 before the new block's partial payload" \
    0x11 $((5 * MiB)) 100
qemu_io_read "qemu-io reads the new block's partial 0x5c payload" 0x5c $((5 * MiB + 100)) 16
qemu_io_read "qemu-io reads the parent's 0x11 after the new block's partial payload" \
    0x11 $((5 * MiB + 116)) 396

img.vhd child.vhd info >after.json
jq_check "writing kept it a differencing image" '.vhd.disk_type == "differencing"' after.json
jq_check "writing kept its backing" '.backing == "parent.vhd"' after.json
same "writing left the parent untouched" parent.vhd parent.before

img.vhd child.vhd read >child.raw
same "the child reads what was written over the parent" child.raw want.raw
qemu-img convert -f vpc -O raw parent.vhd parent.after.raw
same "qemu-img still reads the parent as it was" parent.after.raw parent.before.raw

# Without its parent the child cannot be read, and says so.
mv parent.vhd parent.moved
expect_error "a child whose parent is gone" 1 img.vhd child.vhd read
check "the error names the missing parent" grep -q 'parent' "$SANDBOX/error.json"
mv parent.moved parent.vhd

finish
