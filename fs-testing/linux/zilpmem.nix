{
  pkgs, lib, stdenv,
  fetchurl, fetchFromGitHub, fetchpatch,
}:

stdenv.mkDerivation rec {
  pname = "linux-zilpmem";
  version = "5.11.22";
  srcs = [
    (fetchurl {
      url = "https://cdn.kernel.org/pub/linux/kernel/v5.x/linux-5.11.22.tar.xz";
      hash = "sha256-EQJ8YRTrkW7bzDeJcib7YmOykxkR0tUJNVBHPOGldgA=";
    })
    (fetchFromGitHub {
      name = "zfs";
      owner = "lluchs";
      repo = "zfs";
      rev = "a8fd257e8adf36ff4be4bb69b79949456cca6baf";
      hash = "sha256-RtGRXsxdGkCKs0W8RWkb4bfWep0yr/V30wG/oZkuBoM=";
    })
  ];
  sourceRoot = "linux-${version}";
  postUnpack = ''
    chmod -R u+w zfs
  '';

  nativeBuildInputs = with pkgs; [
    # kernel
    perl gmp libmpc mpfr bison flex bc openssl elfutils
    # ZFS
    autoconf automake libtool pkg-config
    zlib libuuid libtirpc
  ];

  patches = [
    # libsubcmd: Fix use-after-free for realloc(..., 0)
    (fetchpatch {
      url = "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/patch/?id=52a9dab6d892763b2a8334a568bd4e2c1a6fde66";
      hash = "sha256-Shz9SZ3QMywoC3hbNXJvwhzurIbYOayIQCGXvpdoPKY=";
    })
  ];
  
  postPatch = ''
    patchShebangs scripts/ld-version.sh
    patchShebangs ../zfs/scripts
  '';

  configurePhase = ''
    runHook preConfigure

    make defconfig

    # Enable ZFS and additional dependencies.
    cat >>".config" <<EOF
    CONFIG_CRYPTO_DEFLATE=y
    CONFIG_ZLIB_DEFLATE=y
    CONFIG_KALLSYMS=y
    CONFIG_EFI_PARTITION=y
    CONFIG_ZFS=y

    CONFIG_DAX=y
    CONFIG_DEV_DAX=y
    CONFIG_DEV_DAX_PMEM=y
    CONFIG_NVDIMM_DAX=y
    CONFIG_NVDIMM_PFN=y
    CONFIG_FS_DAX=y
    CONFIG_LIBNVDIMM=y
    CONFIG_BLK_DEV_PMEM=y
    CONFIG_ND_BLK=y
    CONFIG_BTT=y
    CONFIG_X86_PMEM_LEGACY=y
    CONFIG_MEMORY_HOTPLUG=y
    CONFIG_ACPI_HOTPLUG_MEMORY=y
    CONFIG_MEMORY_HOTREMOVE=y
    CONFIG_ZONE_DEVICE=y
    CONFIG_MEMORY_HOTPLUG_DEFAULT_ONLINE=n
    CONFIG_ARCH_MEMORY_PROBE=n
    CONFIG_DEVICE_PRIVATE=n
    CONFIG_PCI_P2PDMA=n

    CONFIG_BLK_DEV_NVME=y
    CONFIG_NVME_MULTIPATH=n
    CONFIG_NVME_HWMON=n
    CONFIG_NVME_TCP=n

    CONFIG_RANDOMIZE_BASE=n
    CONFIG_SMP=n
    CONFIG_CPU_FREQ=n
    CONFIG_RETPOLINE=n

    CONFIG_DYNAMIC_DEBUG=y
    EOF
    
    make -j$(nproc) prepare

    kernel=$PWD
    pushd ../zfs
    sh ./autogen.sh
    ./configure --enable-linux-builtin --enable-debug --with-linux="$kernel"
    sh ./copy-builtin "$kernel"
    popd

    # Disable modules.
    sed -i 's/CONFIG_MODULES=y/CONFIG_MODULES=n/' .config

    runHook postConfigure
  '';

  makeFlags = [ "bzImage" ];
  enableParallelBuilding = true;

  installPhase = ''
    runHook preInstall

    mkdir -p "$out/arch/x86/boot"
    cp -t "$out/arch/x86/boot" arch/x86/boot/bzImage
    cp -t "$out" System.map vmlinux

    runHook postInstall
  '';
}
