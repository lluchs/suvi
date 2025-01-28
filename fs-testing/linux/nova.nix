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
    rev = "976a4d1f3d5282863b23aa834e02012167be6ee2";
    hash = "sha256-QUIs367joMJJCO2esrYaEX13h1ivHepipMGk9rKh/xs=";
  };
  config = ./nova.config;
}
