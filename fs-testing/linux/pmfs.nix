{
  pkgs,
  callPackage,
  fetchFromGitHub,
}:

(callPackage ./build-kernel.nix {
  stdenv = pkgs.gcc49Stdenv;

  name = "pmfs";
  version = "3.11.0";
  src = fetchFromGitHub {
    owner = "linux-pmfs";
    repo = "pmfs";
    rev = "28aaf606ff076080a72174e9f5a7be13979a8b97";
    hash = "sha256-LRqowOq4xNUIlarck+gOTVCH5Lh9aWPDqFrPcMlKZfs=";
  };
  config = ./pmfs.config;
}).overrideAttrs (final: prev: {
  hardeningDisable = [ "pic" "stackprotector" ];
})
