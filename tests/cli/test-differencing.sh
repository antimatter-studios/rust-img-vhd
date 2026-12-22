# A differencing image reads through to its parent: a sector the child
# holds is the child's, every other is the parent's.
#
# The child is created by `img.vhd create --type differencing --parent`;
# the parent is made by qemu-img. The expected bytes are the parent's raw
# image, from qemu-img, with the child's writes laid over it by dd: no
# step of the expectation goes through this crate.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

MiB=1048576
qemu-img create -q -f vpc parent.vhd 8M
qemu-io -f vpc -c "write -P 0x11 0 $((6 * MiB))" parent.vhd >/dev/null

img.vhd child.vhd create 8M --type differencing --parent parent.vhd >create.json
check "creating the child through the CLI exits 0" test $? -eq 0
jq_check "create reports a differencing image" '.vhd.disk_type == "differencing"' create.json
jq_check "create reports its backing" '.backing == "parent.vhd"' create.json
jq_check "create names its parent's unique id" \
    ".vhd.parent.unique_id == \"$(img.vhd parent.vhd get vhd.unique_id --text)\"" create.json

qemu-img convert -f vpc -O raw parent.vhd want.raw
cp want.raw parent.before.raw

img.vhd child.vhd info >child.json
jq_check "the child reports itself differencing" '.vhd.disk_type == "differencing"' child.json
jq_check "the child's backing is its parent's name" '.backing == "parent.vhd"' child.json
jq_check "the child names its parent's unique id" \
    ".vhd.parent.unique_id == \"$(img.vhd parent.vhd get vhd.unique_id --text)\"" child.json

# A fresh differencing image holds no sectors of its own: everything
# reads through to the parent, including in a block the parent has data in.
img.vhd child.vhd read >child.raw
same "the fresh child reads through to its parent everywhere" child.raw want.raw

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

# A full sector in an unallocated block: the child marks that sector and
# leaves the rest of the block to read through to the parent.
img.vhd child.vhd write --offset 2560 <full.bin >w1.json
jq_check "write reports the full sector" '.offset == 2560 and .bytes == 512' w1.json
overlay want.raw 2560 full.bin

# A partial sector over a clear bit in that block: the rest of the
# sector must be the parent's 0x11, not zero or stale bytes.
img.vhd child.vhd write --offset $((6 * 512 + 16)) <partial.bin >w2.json
jq_check "write reports the partial sector" ".offset == $((6 * 512 + 16)) and .bytes == 16" w2.json
overlay want.raw $((6 * 512 + 16)) partial.bin

# A partial sector in a block the child has not allocated: allocating
# it must preserve the parent's bytes around the write.
img.vhd child.vhd write --offset $((5 * MiB + 100)) <partial.bin >w3.json
jq_check "write reports the new block's partial sector" ".offset == $((5 * MiB + 100)) and .bytes == 16" w3.json
overlay want.raw $((5 * MiB + 100)) partial.bin

# A full sector past the parent's data: the child holds it and the
# bytes before it in that block read through to the parent's zeros.
img.vhd child.vhd write --offset $((7 * MiB)) <full.bin >w4.json
jq_check "write reports the sector past the parent's data" ".offset == $((7 * MiB)) and .bytes == 512" w4.json
overlay want.raw $((7 * MiB)) full.bin

# qemu-io's vpc driver reads the child's marked sectors directly; it
# does not resolve the backing parent for unmarked sectors. A partial
# write's sector is marked whole, with the parent's bytes filled around
# its payload, and every marked sector is checked here.
qemu_io_read() {
    local what="$1" pattern="$2" offset="$3" length="$4"
    check "$what" qemu-io -f vpc -c "read -q -P $pattern $offset $length" child.vhd
}
qemu_io_read "qemu-io reads the full 0x7b sector written over the parent" 0x7b 2560 512
qemu_io_read "qemu-io reads the parent's 0x11 before the partial sector's payload" \
    0x11 $((6 * 512)) 16
qemu_io_read "qemu-io reads the partial sector's 0x5c payload" 0x5c $((6 * 512 + 16)) 16
qemu_io_read "qemu-io reads the parent's 0x11 after the partial sector's payload" \
    0x11 $((6 * 512 + 32)) 480
qemu_io_read "qemu-io reads the new block's partial 0x5c payload" 0x5c $((5 * MiB + 100)) 16
qemu_io_read "qemu-io reads the parent's 0x11 before the new block's partial payload" \
    0x11 $((5 * MiB)) 100
qemu_io_read "qemu-io reads the parent's 0x11 after the new block's partial payload" \
    0x11 $((5 * MiB + 116)) 396
qemu_io_read "qemu-io reads the 0x7b sector past the parent's data" 0x7b $((7 * MiB)) 512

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
