#!/usr/bin/env bash

set -eu

# Usage: copy-binary.sh <binary> <initramfs root>

binary=${1:?need binary}
initramfs=${2:?need initramfs root}

cp "$binary" "$initramfs/bin/"

# Copy libraries from host system.
ldd "$binary" | \
  awk '/ => \// { print $3; next }' | \
  xargs cp -n -t "$initramfs/lib"

# The absolute path of the dynamic linker must match.
ldlinux=$(ldd "$binary" | awk '/ld-linux/ { print $1 }')
if [[ -e "$ldlinux" ]]; then
  mkdir -p "$initramfs$(dirname "$ldlinux")"
  cp -n "$ldlinux" "$initramfs$ldlinux"
fi
    
