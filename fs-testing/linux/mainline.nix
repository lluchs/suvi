{
  callPackage,
  fetchurl,
}:

callPackage ./build-kernel.nix {
  name = "mainline";
  version = "5.15.177";
  src = fetchurl {
    url = "https://cdn.kernel.org/pub/linux/kernel/v5.x/linux-5.15.177.tar.xz";
    hash = "sha256-6p64CI1CMfigGxkc7vX02SI49sdRn2+8tX5EjungpuA=";
  };
  config = ./mainline.config;
}
