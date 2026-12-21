# `resize SIZE` grows a fixed and a dynamic VHD, keeping every existing
# guest byte and the footer's original size, unique id and timestamp.
# qemu-img reports the new virtual size, reads the old bytes unchanged,
# sees the grown range as zero, and sees writes into the new range.
# Shrinking and invalid sizes are refused and leave the image untouched.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

head -c 512 /dev/zero | tr '\0' '\252' >mark.bin
head -c 512 /dev/zero | tr '\0' '\132' >last.bin
head -c 512 /dev/zero | tr '\0' '\173' >newblock.bin

# grow TYPE: grow TYPE.vhd from 8M to 16M and check the result.
grow() {
    local type="$1"
    img.vhd "$type.vhd" create 8M --type "$type" >"$type-create.json"
    check "$type: create exits 0" test $? -eq 0
    local old orig uid timestamp
    old="$(jq '.virtual_size' "$type-create.json")"
    orig="$(img.vhd "$type.vhd" get vhd.original_size --text)"
    uid="$(img.vhd "$type.vhd" get vhd.unique_id --text)"
    timestamp="$(img.vhd "$type.vhd" get vhd.timestamp --text)"

    img.vhd "$type.vhd" write --offset 0 <mark.bin >/dev/null
    img.vhd "$type.vhd" write --offset $((old - 512)) <last.bin >/dev/null
    qemu-img convert -f vpc -O raw "$type.vhd" "$type-before.raw"

    img.vhd "$type.vhd" resize 16M >"$type-resize.json"
    check "$type: resize exits 0" test $? -eq 0
    jq_check "$type: resize reports the disk type" \
        ".vhd.disk_type == \"$type\"" "$type-resize.json"
    jq_check "$type: resize reports no backing" '.backing == null' "$type-resize.json"
    local new
    new="$(jq '.virtual_size' "$type-resize.json")"
    check "$type: resize grew the virtual size" test "$new" -gt "$old"
    jq_check "$type: resize reports the new size as current_size" \
        ".vhd.current_size == $new" "$type-resize.json"
    jq_check "$type: resize kept original_size" \
        ".vhd.original_size == $orig" "$type-resize.json"
    check "$type: resize kept the unique id" \
        test "$(img.vhd "$type.vhd" get vhd.unique_id --text)" = "$uid"
    check "$type: resize kept the timestamp" \
        test "$(img.vhd "$type.vhd" get vhd.timestamp --text)" = "$timestamp"

    local theirs
    theirs="$(qemu-img info -f vpc --output=json "$type.vhd" | jq '."virtual-size"')"
    check "$type: qemu-img reports the new size $new, not $theirs" \
        test "$new" = "$theirs"

    qemu-img convert -f vpc -O raw "$type.vhd" "$type-after.raw"
    check "$type: qemu-img keeps the existing guest bytes" \
        cmp -s -n "$old" "$type-before.raw" "$type-after.raw"
    dd if=/dev/zero of="$type.zeros" bs=512 count=$(((new - old) / 512)) 2>/dev/null
    tail -c +$((old + 1)) "$type-after.raw" >"$type-new.tail"
    same "$type: qemu-img reads the new range as zero" "$type-new.tail" "$type.zeros"
    img.vhd "$type.vhd" read >"$type-ours.raw"
    same "$type: our read agrees with qemu-img" "$type-ours.raw" "$type-after.raw"

    img.vhd "$type.vhd" write --offset "$old" <newblock.bin >/dev/null
    check "$type: writing into the new range exits 0" test $? -eq 0
    check "$type: qemu-io reads the new range's write" \
        qemu-io -f vpc -c "read -q -P 0x7b $old 512" "$type.vhd"
    qemu-img convert -f vpc -O raw "$type.vhd" "$type-written.raw"
    tail -c +$((old + 1)) "$type-written.raw" | head -c 512 >"$type-written.block"
    same "$type: qemu-img reads the new range's write" "$type-written.block" newblock.bin
    img.vhd "$type.vhd" info >"$type-info.json"
    jq_check "$type: it is still its disk type after writing" \
        ".vhd.disk_type == \"$type\"" "$type-info.json"
}

grow fixed
grow dynamic

# Refusals: zero, non-sector and shrinking leave the image untouched.
for type in fixed dynamic; do
    cp "$type.vhd" "$type.before"
    expect_error "$type: a zero size" 2 img.vhd "$type.vhd" resize 0
    same "$type: a zero resize changed nothing" "$type.vhd" "$type.before"
    expect_error "$type: a size not whole sectors" 2 img.vhd "$type.vhd" resize 1000
    same "$type: a non-sector resize changed nothing" "$type.vhd" "$type.before"
    expect_error "$type: shrinking" 1 img.vhd "$type.vhd" resize 4M
    same "$type: a refused shrink changed nothing" "$type.vhd" "$type.before"
    img.vhd "$type.vhd" info >"$type-after-refusals.json"
    jq_check "$type: the refused resizes kept its virtual size" \
        '.virtual_size > 4194304' "$type-after-refusals.json"
done

finish
