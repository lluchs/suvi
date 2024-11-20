{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };
  
  outputs = { self, nixpkgs }:
  {
    packages.x86_64-linux.hypercall = with nixpkgs.legacyPackages.x86_64-linux; stdenv.mkDerivation {
      name = "hypercall";
      version = "1.0";
      src = ./.;

      buildInputs = [ glibc.static ];

      installPhase = ''
        runHook preInstall

        mkdir -p "$out/bin"
        cp hypercall "$out/bin"

        runHook postInstall
      '';
    };
  };
}
