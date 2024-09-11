{
  description = "Suvi: Crash consistency testing for PM and NVMe File Systems";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
  let
    system = "x86_64-linux";
    overlays = [ (import rust-overlay) ];
    pkgs = import nixpkgs { inherit system overlays; };
  in
  {
    devShells.${system}.default = pkgs.mkShell {
      inputsFrom = with pkgs; [
        linux
      ];
      buildInputs = with pkgs; [
        # Suvi
        (rust-bin.stable.latest.default.override {
          extensions = [ "rust-analyzer" ];
          targets = [ "x86_64-unknown-linux-gnu" "x86_64-unknown-linux-musl" ];
        })
        qemu-utils
        python3Packages.pyyaml
        glibc
        glibc.static

        # Panda
        chrpath
        pkg-config
        python3Full
        zlib
        glib
        libarchive
        openssl
        pixman
        capstone
        protobufc
        protobuf
        cargo
        curl
        libdwarf
        zip
        libelf
        jsoncpp
        python3Packages.pycparser
        python3Packages.libfdt
        python3Packages.setuptools
        python3Packages.cffi
        python3Packages.colorama
      ];
      shellHook = ''
        export PYTHONPATH="$PWD/panda/panda/python/core:$PYTHONPATH"
        # Put python3Full first so that we don't get python3
        export PATH="${pkgs.python3Full}/bin:$PATH"
      '';
    };
  };
}
