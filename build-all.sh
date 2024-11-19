# build panda and vinter
./build-panda.sh
./build-vinter.sh

# build kernels
# NOVA - https://github.com/NVSL/linux-nova - cloned to fs-testing/linux/nova
git -C fs-testing/linux/nova clean -fxd
git -C fs-testing/linux/nova checkout 593f927a78a6900d7cfec58199fb0a4a4fd1d646
fs-testing/linux/build-kernel.sh nova

# PMFS - https://github.com/linux-pmfs/pmfs - cloned to fs-testing/linux/pmfs
git -C fs-testing/linux/pmfs clean -fxd
# Note: Building PMFS requires gcc4, build from a suitable container. For example:
podman run --rm -v"$PWD/fs-testing/linux:/mnt" docker.io/library/gcc:4 \
sh -c 'echo "deb [check-valid-until=no] http://archive.debian.org/debian jessie-backports main\n
deb [check-valid-until=no] http://archive.debian.org/debian jessie main" > /etc/apt/sources.list &&
apt-get -o Acquire::Check-Valid-Until=false update &&
apt-get install bc -y --force-yes &&
/mnt/build-kernel.sh pmfs'


# WineFS - https://github.com/utsaslab/WineFS - Linux-5.1 folder symlinked to fs-testing/linux/winefs
if test -d fs-testing/linux/winefs_source/Linux-5.1; then
  git -C fs-testing/linux/winefs_source clean -fxd
  if ! test -d fs-testing/linux/winefs; then
    ln -s winefs_source/Linux-5.1 fs-testing/linux/winefs
  fi
fi
fs-testing/linux/build-kernel.sh winefs
make -C aged_images

# ZFS - 5.11.y cloned to fs-testing/zil-pmem/linux and openzfs cloned to fs-testing/zil-pmem/openzfs
fs-testing/zil-pmem/build-zfs-builtin.sh
fs-testing/zil-pmem/build-zfs-tools.sh
make -Cfs-testing/initramfs O="fs-testing/zil-pmem" initramfs_zilpmem.cpio.gz

# build patched qemu
mkdir -p qemu_bin && pushd qemu_bin && ../qemu/configure --target-list=x86_64-softmmu --enable-debug --enable-plugins && popd
make -C qemu_bin -j$(nproc)
