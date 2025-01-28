{
  pkgs, lib, stdenv,

  # Name, version, source of the kernel
  name, version, src,
  # Path to .config file
  config,
}:

stdenv.mkDerivation {
  pname = "linux-${name}";
  inherit version src;

  nativeBuildInputs = with pkgs; [ perl gmp libmpc mpfr bison flex bc elfutils ];

  postPatch = ''
    cp "${config}" .config
  '';

  configurePhase = ''
    runHook preConfigure
    make olddefconfig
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
