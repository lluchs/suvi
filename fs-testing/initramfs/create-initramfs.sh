#!/usr/bin/env bash
set -eu

# Usage: create-initramfs.sh [folder with extra files] > initramfs.cpio.gz

cd "$( dirname "${BASH_SOURCE[0]}" )"

rm -rf initramfs

# put extra stuff in $1
if [[ -n "${1:-}" ]]; then
	cp -rH "$1" initramfs
fi

mkdir -p initramfs/{bin,mnt,proc,sys}

cp init initramfs
"${BUSYBOX:-./busybox}" --install initramfs/bin
cp "$HYPERCALL" initramfs/bin
cp "$FS_DUMP" initramfs/bin
cp "$JLANG" initramfs/bin

(cd initramfs && find . -print0 | cpio --owner root:root --null -ov --format=newc | gzip -9)
