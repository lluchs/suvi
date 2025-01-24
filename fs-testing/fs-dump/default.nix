{
  pkgs,
  lib,
  stdenv,
  fenix,

  globset,
}:

let
  rustToolchain = (fenix.combine (with fenix; [
    stable.defaultToolchain
    stable.rust-src
    stable.rust-analyzer
    targets.x86_64-unknown-linux-musl.stable.rust-std
  ]));
in
(pkgs.makeRustPlatform {
  cargo = rustToolchain;
  rustc = rustToolchain;
}).buildRustPackage {
  name = "fs-dump";
  version = "1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = globset.lib.globs ./. [
      "Cargo.lock"
      "Cargo.toml"
      "**/*.rs"
    ];
  };

  cargoBuildFlags = [
    "--target=x86_64-unknown-linux-musl"
  ];
  cargoLock.lockFile = ./Cargo.lock;

  installPhase = ''
    runHook preInstall

    mkdir -p "$out/bin"
    cp -t "$out/bin" target/x86_64-unknown-linux-musl/release/fs-dump

    runHook postInstall
  '';
}


