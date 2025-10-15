
HYPERCALL ?= ../../vinter_trace/hypercall/hypercall
FS_DUMP ?= ../fs-dump/target/x86_64-unknown-linux-musl/release/fs-dump
JLANG ?= ../ace/jlang
ZFS ?= ../zil-pmem/initramfs_zfs/bin
INITRAMFS_DEPS := \
	create-initramfs.sh \
	busybox \
	$(HYPERCALL) \
	$(FS_DUMP) \
	$(JLANG)

export HYPERCALL FS_DUMP JLANG

default: initramfs.cpio.gz initramfs_pmfs.cpio.gz initramfs_winefs.cpio.gz initramfs_mainline.cpio.gz
.PHONY: default

initramfs.cpio.gz: $(INITRAMFS_DEPS)
	./create-initramfs.sh > $@

initramfs_winefs.cpio.gz: $(INITRAMFS_DEPS) gcov_gather_on_test.sh
	rm -rf initramfs_winefs
	mkdir -p initramfs_winefs/{bin,lib}
	ln -s lib initramfs_winefs/lib64
	cp -a gcov_gather_on_test.sh initramfs_winefs/bin
	./copy-binary.sh hwclock initramfs_winefs
	./create-initramfs.sh initramfs_winefs > $@

# Newer busybox does not work with the old PMFS kernel.
initramfs_pmfs.cpio.gz: $(INITRAMFS_DEPS) busybox_pmfs
	rm -rf initramfs_pmfs
	mkdir -p initramfs_pmfs/{bin,lib,init.d}
	ln -s lib initramfs_pmfs/lib64
	echo "export LD_LIBRARY_PATH=/lib" > initramfs_pmfs/init.d/lib
	./copy-binary.sh `which fallocate` initramfs_pmfs
	./copy-binary.sh `which truncate` initramfs_pmfs
	BUSYBOX=./busybox_pmfs ./create-initramfs.sh initramfs_pmfs > $@
	
initramfs_mainline.cpio.gz: $(INITRAMFS_DEPS)
	rm -rf initramfs_mainline
	mkdir -p initramfs_mainline/{bin,lib,init.d}
	ln -s lib initramfs_mainline/lib64
	echo "export LD_LIBRARY_PATH=/lib" > initramfs_mainline/init.d/lib
	./copy-binary.sh `which mkfs.ext4` initramfs_mainline
	./copy-binary.sh `which fsck.ext4` initramfs_mainline
	./copy-binary.sh `which mkfs.xfs` initramfs_mainline
	./copy-binary.sh `which xfs_repair` initramfs_mainline
	./create-initramfs.sh initramfs_mainline > $@

initramfs_zilpmem.cpio.gz: $(INITRAMFS_DEPS)
	rm -rf initramfs_zilpmem
	mkdir -p initramfs_zilpmem/{bin,lib,init.d}
	ln -s lib initramfs_zilpmem/lib64
	echo "export LD_LIBRARY_PATH=/lib" > initramfs_zilpmem/init.d/zfs_path
	./copy-binary.sh $(ZFS)/mount.zfs initramfs_zilpmem
	./copy-binary.sh $(ZFS)/zpool initramfs_zilpmem
	./create-initramfs.sh initramfs_zilpmem > $@

busybox:
	curl -o $@ https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox
	chmod +x $@

busybox_pmfs:
	curl -o $@ https://busybox.net/downloads/binaries/1.21.1/busybox-x86_64
	chmod +x $@
