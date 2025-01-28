{
  callPackage,
  fetchFromGitHub,
}:

(callPackage ./build-kernel.nix {
  name = "winefs";
  version = "5.1.0";
  src = fetchFromGitHub {
    owner = "utsaslab";
    repo = "WineFS";
    rev = "b4017d0fa5fd2b526e870b0338c311829e5f4464";
    hash = "sha256-fvwGRlA7ZlaLSXHerg798jcUXvCQp9FFiuTw/ZTcVPI=";
  };
  config = ./winefs.config;
}).overrideAttrs (final: prev: {
  prePatch = ''
    cd Linux-5.1
  '';
})
