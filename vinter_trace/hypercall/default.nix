{
  stdenv,
  glibc,
}:

stdenv.mkDerivation {
  name = "hypercall";
  version = "1.0";
  src = builtins.filterSource (path: type: ! builtins.elem (baseNameOf path) [
      "default.nix"
    ]) ./.;

  buildInputs = [ glibc.static ];

  installPhase = ''
    runHook preInstall

    mkdir -p "$out/bin"
    cp hypercall "$out/bin"

    runHook postInstall
  '';
}
