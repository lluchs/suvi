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
      "vinter_trace/vinter_trace.py"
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

    ln -s "${suvi-rust}/lib/libvinter_trace.so" "$out/lib/panda/x86_64-softmmu/panda/plugins/panda_vinter_trace.so"

    ln -st "$out/bin" "${suvi-rust}"/bin/{vinter_trace2img,vinter_report}
    cp -t "$out/bin" vinter_trace/vinter_trace.py

    wrapProgram "$out/bin/vinter_trace.py" \
      --set PANDA_DIR "$out/lib/panda" \
      --set PYTHONPATH "$PYTHONPATH" \
      --prefix PATH : "${pkgs.python3Full}/bin:${pkgs.qemu-utils}/bin"
      
    wrapProgram "$out/bin/vinter_trace2img" \
      --set VINTER_TRACE_CMD "$out/bin/vinter_trace.py" \
      --prefix PATH : "${pkgs.qemu-utils}/bin"

    runHook postInstall
  '';
}
