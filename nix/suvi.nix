{
  pkgs,
  lib,
  stdenv,
  fenix,

  globset,
  panda,
  pypanda,
  qemu-suvi,
  suvi-rust,
}:

stdenv.mkDerivation {
  pname = "suvi";
  version = "1.0";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = globset.lib.globs ../. [
      "suvi_panda_plugin/suvi_panda.py"
    ];
  };

  propagatedBuildInputs = with pkgs.python3Packages; [
    pyyaml
    pypanda
  ];

  buildInputs = with pkgs; [
    suvi-rust
    qemu-utils
    panda
  ];

  nativeBuildInputs = with pkgs; [
    makeWrapper
  ];

  dontBuild = true;

  installPhase = ''
    runHook preInstall

    mkdir -p "$out/bin" "$out/lib/panda/x86_64-softmmu/panda/plugins"

    ln -s "${suvi-rust}/lib/libsuvi_panda_plugin.so" "$out/lib/panda/x86_64-softmmu/panda/plugins/panda_suvi_trace.so"

    ln -st "$out/bin" "${suvi-rust}"/bin/suvi
    cp -t "$out/bin" suvi_panda_plugin/suvi_panda.py

    wrapProgram "$out/bin/suvi_panda.py" \
      --set PANDA_DIR "$out/lib/panda" \
      --set PYTHONPATH "$PYTHONPATH" \
      --prefix PATH : "${pkgs.python3Full}/bin:${pkgs.qemu-utils}/bin"
      
    wrapProgram "$out/bin/suvi" \
      --set SUVI_PANDA_CMD "$out/bin/suvi_panda.py" \
      --prefix PATH : "${pkgs.qemu-utils}/bin"

    runHook postInstall
  '';
}
