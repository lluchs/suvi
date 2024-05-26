[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.6544868.svg)](https://doi.org/10.5281/zenodo.6544868)
<img src="misc/vinter_logo.svg" align="right">

# Vinter: Automatic Non-Volatile Memory Crash Consistency Testing for Full Systems

This is the source code of Vinter, a tool for automated NVM crash consistency testing.

## Source Code Overview

Short overview over the main components of Vinter:

* `vinter_common/`: Shared library, contains, among other things, the Failure Point Tree, and its example that can be executed with `cargo run --example fptree`.
* `vinter_report/`: Script for analyzing output from the testing pipeline as well as the "Trace Analyzer" and "Trace Reader" components
* `vinter_trace/`: The "Tracer" component of Vinter.
* `vinter_trace2img/`: The "Crash Image Generator" and "Tester" components
    of Vinter. Runs the full testing pipeline.
* `fs-testing/`: Everything related to the analysis of file systems.
  * `scripts/`: Helper scripts, VM definitions, and test case definitions.
  * `initramfs/`: Busybox-based userspace of the test VMs.
  * `fs-dump/`: State extraction program for file systems.
  * `linux/`: Source code and binaries of the Linux kernels we test.
* `panda/`: The underlying hypervisor based on QEMU.
* `aged_images/`: Source to build aged_images to be used in tests

## Setup

```sh
# install dependencies
# on Fedora:
sudo dnf install python3 python3-pip python3-mypy python3-capstone glibc-static \
	elfutils-libelf-devel dtc capstone-devel libdwarf-devel glib2-devel \
	pixman-devel protobuf-devel protobuf-c-devel curl-devel jsoncpp-devel \
	chrpath datamash nmap-ncat git libfdt-devel zlib-devel bzip2 ninja-build

pip install yq sortedcontainers

# Rust via rustup (see https://rustup.rs)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup target add x86_64-unknown-linux-musl

# build panda and vinter
./build-panda.sh
./build-vinter.sh

# build kernels
# NovaFS
git clone https://github.com/NVSL/linux-nova fs-testing/linux/nova
git -C fs-testing/linux/nova checkout 593f927a78a6900d7cfec58199fb0a4a4fd1d646
fs-testing/linux/build-kernel.sh nova

# PMFS
git clone https://github.com/linux-pmfs/pmfs fs-testing/linux/pmfs
# Note: Building PMFS requires gcc4, build from a suitable container. For example:
podman run --rm -v"$PWD/fs-testing/linux:/mnt" docker.io/library/gcc:4 \
sh -c 'echo "deb [check-valid-until=no] http://archive.debian.org/debian jessie-backports main\n
deb [check-valid-until=no] http://archive.debian.org/debian jessie main" > /etc/apt/sources.list &&
apt-get -o Acquire::Check-Valid-Until=false update &&
apt-get install bc -y --force-yes && 
/mnt/build-kernel.sh pmfs'

# WineFS
git clone https://github.com/utsaslab/WineFS fs-testing/linux/winefs_source
ln -s winefs_source/Linux-5.1 fs-testing/linux/winefs
fs-testing/linux/build-kernel.sh winefs
make -C aged_images

# ZFS
git clone -b linux-5.11.y https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/ fs-testing/zil-pmem/linux
git clone -b zil-pmem/vinter https://github.com/lluchs/zfs/ fs-testing/zil-pmem/openzfs
fs-testing/zil-pmem/build-zfs-builtin.sh
fs-testing/zil-pmem/build-zfs-tools.sh
make -Cfs-testing/initramfs O="fs-testing/zil-pmem" initramfs_zilpmem.cpio.gz

# build patched qemu
# NOTE: If you choose to move qemu_bin to a different location you need to adjust the QEMU_PATH variable in vinter_trace/vm.rs
git clone -b v8.0.5 --recurse-submodules -j8 https://gitlab.com/qemu-project/qemu.git qemu
pushd qemu && patch -p1 < ../qemu.patch && popd
mkdir -p qemu_bin && pushd qemu_bin && ../qemu/configure --target-list=x86_64-softmmu --enable-debug --enable-plugins && popd
make -C qemu_bin -j$(nproc)
```

If the Kernels are cloned to the directories mentioned above `./build-all.sh` can be used to run all build steps.

## License

Vinter is released under the MIT license, see `LICENSE` for details.