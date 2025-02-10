{
  stdenv,
  fetchurl,
  cpio,
  which,
  e2fsprogs,
  xfsprogs,

  hypercall,
  fs-dump,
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
  ];

  installPhase = ''
    runHook preInstall

    mkdir -p "$out"
    cp -t "$out" *.cpio.gz

    runHook postInstall
  '';
}
