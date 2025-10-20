{
  pkgs,
  lib,
  stdenv,
  fenix,

  globset,
  qemu-suvi
}:

let
  rustToolchain = (fenix.combine (with fenix; [
    stable.defaultToolchain
    stable.rust-src
    stable.rust-analyzer
  ]));
in
(pkgs.makeRustPlatform {
  cargo = rustToolchain;
  rustc = rustToolchain;
}).buildRustPackage {
  name = "suvi-rust";
  version = "1.0";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = globset.lib.globs ../. [
      "Cargo.lock"
      "**/Cargo.toml"
      "**/*.rs"
    ];
  };

  postPatch = ''
    substituteInPlace suvi_pipeline/src/vm/qemu/vm.rs \
      --replace-fail '"qemu_bin"' '"${qemu-suvi}/bin"' \
      --replace-fail 'target/release/libsuvi_tcg_plugin.so' "$out/lib/libsuvi_tcg_plugin.so"
  '';

  cargoLock.lockFile = ../Cargo.lock;

  buildInputs = with pkgs; [
    glib
    qemu-suvi
  ];

  nativeBuildInputs = with pkgs; [
    pkg-config
  ];
}

