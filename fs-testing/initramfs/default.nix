{
  stdenv,
  callPackage,
  fetchurl,
  cpio,
  which,
  e2fsprogs,
  xfsprogs,

  hypercall,
  fs-dump,
  jlang,
}:

let
  busybox = fetchurl {
    url = "https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox";
    hash = "sha256-mVOoYPn3r9NYiZjQf5AF2p7hXy1Q4kN5RSscc/PGpiY=";
    executable = true;
  };
  busybox_pmfs = fetchurl {
    url = "https://busybox.net/downloads/binaries/1.21.1/busybox-x86_64";
    hash = "sha256-H6AulfLu6371dFF3wRyHy9fTZMPIh9F+QgA8I/r9F7A=";
    executable = true;
  };

  libndctl = callPackage ./libndctl.nix {};
  pmdk = callPackage ./pmdk.nix { inherit libndctl; };
  zfs = callPackage ./zfs.nix { inherit pmdk; configFile = "user"; } {
    version = "2.1.99";
    rev = "a8fd257e8adf36ff4be4bb69b79949456cca6baf";
    hash = "sha256-RtGRXsxdGkCKs0W8RWkb4bfWep0yr/V30wG/oZkuBoM=";
    tests = null;
    kernelModuleAttribute = null;
    latestCompatibleLinuxPackages = null;
  };
in

stdenv.mkDerivation {
  name = "suvi-initramfs";
  version = "1.0";

  src = builtins.filterSource (path: type: ! builtins.elem (baseNameOf path) [
      "default.nix"
    ]) ./.;

  nativeBuildInputs = [
    cpio
    which
    e2fsprogs
    xfsprogs
  ];

  postPatch = ''
    patchShebangs copy-binary.sh create-initramfs.sh
    cp ${busybox} busybox
    cp ${busybox_pmfs} busybox_pmfs
  '';

  makeFlags = [
    "HYPERCALL=${hypercall}/bin/hypercall"
    "FS_DUMP=${fs-dump}/bin/fs-dump"
    "JLANG=${jlang}/bin/jlang"
    "ZFS=${zfs}/bin"
    "default"
    "initramfs_zilpmem.cpio.gz"
  ];

  installPhase = ''
    runHook preInstall

    mkdir -p "$out"
    cp -t "$out" *.cpio.gz

    runHook postInstall
  '';
}
