{
  callPackage,
  fetchurl,
}:

callPackage ./build-kernel.nix {
  name = "mainline";
  version = "6.13.2";
  src = fetchurl {
    url = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.13.2.tar.xz";
    hash = "sha256-zfYpgZBru+lwGutzxPn8yAegmEbCiHMWY9YnF+0a5wU=";
  };
  config = ./mainline.config;
}
