{
  lib, stdenv,

  kernels,
  initramfs,
}:

stdenv.mkDerivation {
  name = "suvi-test-vms";
  version = "1.0";
  src = builtins.filterSource (path: type: ! builtins.elem (baseNameOf path) [
      "default.nix"
    ]) ./.;

  buildPhase = ''
    runHook preBuild

    substituteInPlace *.yaml \
      --replace-fail ../initramfs "${initramfs}" \
      ${lib.concatStringsSep " " (lib.attrValues (lib.mapAttrs (name: kernel: "--replace-quiet ../linux/${name}_build ${kernel}") kernels))} \
      --replace-quiet ../zil-pmem/linux_build "${kernels.zilpmem}"

    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall

    mkdir -p "$out"
    cp -t "$out" *.yaml

    runHook postInstall
  '';
}
