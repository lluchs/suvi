{
  fetchFromGitHub,
  dockerTools,
  pkgsStatic,
}:

let
  gcc-container = dockerTools.pullImage {
    imageName = "gcc";
    imageDigest = "sha256:6356ef8b29cc3522527a85b6c58a28626744514bea87a10ff2bf67599a7474f5";
    sha256 = "sha256-vcmwMYX5t8ZMhs+Y/z+M4Cu6OUs0N5iyrfD3x6b0tGk=";
    finalImageTag = "4";
  };

  pmfs-src = fetchFromGitHub {
    owner = "linux-pmfs";
    repo = "pmfs";
    rev = "28aaf606ff076080a72174e9f5a7be13979a8b97";
    hash = "sha256-LRqowOq4xNUIlarck+gOTVCH5Lh9aWPDqFrPcMlKZfs=";
  };
in
dockerTools.runWithOverlay {
  name = "linux-pmfs-3.11.0";
  fromImage = gcc-container;
  diskSize = 10 * 1024;
  buildVMMemorySize = 4 * 1024;
  postMount = ''
    cp ${pkgsStatic.bc}/bin/bc mnt/usr/bin
    mkdir mnt/kernel-src mnt/build
    mount --bind ${pmfs-src} mnt/kernel-src
    cp ${./pmfs.config} mnt/build/.config
    chroot mnt /bin/bash -c 'export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; cd /kernel-src && make -j$(nproc) O=/build bzImage'
    umount mnt/kernel-src
    mkdir -p "$out/arch/x86/boot"
    cp -t "$out/arch/x86/boot" mnt/build/arch/x86/boot/bzImage
    cp -t "$out" mnt/build/{System.map,vmlinux}
  '';
}
