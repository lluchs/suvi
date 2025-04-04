{
  callPackage,
  fetchFromGitHub,
}:

callPackage ./build-kernel.nix {
  name = "nova";
  version = "5.1.0";
  src = fetchFromGitHub {
    owner = "NVSL";
    repo = "linux-nova";
    rev = "593f927a78a6900d7cfec58199fb0a4a4fd1d646";
    hash = "sha256-34N2AhLq51JM7iPbjxqkxJq5g7FSeyT5dp0ePpIXFis=";
  };
  config = ./nova.config;
}
