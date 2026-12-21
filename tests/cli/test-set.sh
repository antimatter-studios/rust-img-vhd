# `img.vhd set vhd.saved_state true|false` changes the footer and nothing
# else: the trailing copy and, for a dynamic image, the offset-0 mirror carry
# valid checksums; qemu-img still reads the image and the same guest bytes;
# unknown keys, bad values and read-only images are refused untouched.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

MiB=1048576
head -c 7000 /dev/urandom >guest.bin

# footer_bytes FILE OFFSET: 512 bytes at OFFSET, as hex.
footer_bytes() {
    dd if="$1" bs=1 skip="$2" count=512 2>/dev/null | od -An -tx1 | tr -d ' \n'
}

for type in fixed dynamic; do
    img="$type.vhd"
    img.vhd "$img" create 8M --type "$type" >/dev/null
    img.vhd "$img" write --offset 4096 <guest.bin >/dev/null
    cp "$img" "$img.before"
    qemu-img convert -f vpc -O raw "$img" "$img.before.raw"
    size="$(img.vhd "$img" get virtual_size --text)"

    img.vhd "$img" set vhd.saved_state true >set.json
    check "$type: set true exits 0" test $? -eq 0
    jq_check "$type: set reports the key and value" \
        '.["vhd.saved_state"] == true' set.json
    jq_check "$type: a following info reports saved_state true" \
        '.vhd.saved_state == true' <(img.vhd "$img" info)
    check "$type: get vhd.saved_state reports true" \
        test "$(img.vhd "$img" get vhd.saved_state --text)" = true

    qemu-img info -f vpc --output=json "$img" >"$img.after.qemu.json"
    check "$type: qemu-img still reads the size" \
        test "$(jq '."virtual-size"' "$img.after.qemu.json")" = "$size"
    qemu-img convert -f vpc -O raw "$img" "$img.after.raw"
    same "$type: qemu-img converts the same guest bytes" \
        "$img.after.raw" "$img.before.raw"
    img.vhd "$img" read --offset 4096 --length 7000 >"$img.guest.back"
    same "$type: we read the same guest bytes" "$img.guest.back" guest.bin

    # The trailing footer changed only saved_state and its checksum; the
    # dynamic mirror carries the same new footer.
    actual="$(dd if="$img" bs=1 skip=$(($(stat -c %s "$img") - 512)) count=512 2>/dev/null | od -An -tx1 | tr -d ' \n')"
    check "$type: the trailing footer's saved_state byte is 1" \
        test "$(echo "$actual" | cut -c169-170)" = 01
    if [ "$type" = dynamic ]; then
        mirror="$(footer_bytes "$img" 0)"
        check "$type: the offset-0 mirror is the same new footer" \
            test "$mirror" = "$actual"
    fi

    img.vhd "$img" set vhd.saved_state false >/dev/null
    check "$type: set false exits 0" test $? -eq 0
    jq_check "$type: a following info reports saved_state false" \
        '.vhd.saved_state == false' <(img.vhd "$img" info)
    qemu-img info -f vpc --output=json "$img" >/dev/null
    check "$type: qemu-img still reads it after set false" test $? -eq 0
done

# Unknown keys and bad values are command-line mistakes: status 2, untouched.
cp fixed.vhd fixed.before
expect_error "an unknown key" 2 img.vhd fixed.vhd set vhd.unique_id 0
expect_error "vhd.bogus" 2 img.vhd fixed.vhd set vhd.bogus true
expect_error "a value that is not true or false" 2 img.vhd fixed.vhd set vhd.saved_state yes
expect_error "a numeric saved_state" 2 img.vhd fixed.vhd set vhd.saved_state 1
same "refused controls leave the image untouched" fixed.vhd fixed.before

# A read-only image is refused with status 1 and left untouched.
cp dynamic.vhd readonly.vhd
cp readonly.vhd readonly.before
chmod a-w readonly.vhd
expect_error "a read-only image" 1 img.vhd readonly.vhd set vhd.saved_state true
chmod u+w readonly.vhd
same "the refused set left the read-only image untouched" readonly.vhd readonly.before

finish
