{
  description = "Suvi: Crash consistency testing for PM and NVMe File Systems";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    globset = {
      url = "github:pdtpartners/globset";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    panda = {
      url = "github:lluchs/panda/flake";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.panda-config.url = "path:./config.panda";
    };
  };

  outputs = { self, nixpkgs, globset, fenix, panda }:
  let
    system = "x86_64-linux";
    overlays = [ fenix.overlays.default ];
    pkgs = import nixpkgs { inherit system overlays; };
    lib = pkgs.lib;
    rustToolchain = (pkgs.fenix.combine (with pkgs.fenix; [
      stable.defaultToolchain
      stable.rust-src
      stable.rust-analyzer
      targets.x86_64-unknown-linux-musl.stable.rust-std
    ]));

    suviRust = (pkgs.makeRustPlatform {
      cargo = rustToolchain;
      rustc = rustToolchain;
    }).buildRustPackage {
      name = "suviRust";
      version = "1.0";
      src = lib.fileset.toSource {
        root = ./.;
        fileset = globset.lib.globs ./. [
          "Cargo.lock"
          "**/Cargo.toml"
          "**/*.rs"
        ];
      };

      cargoLock.lockFile = ./Cargo.lock;

      buildInputs = with pkgs; [
        glib
      ];

      nativeBuildInputs = with pkgs; [
        pkg-config
      ];
    };

    suvi = pkgs.stdenv.mkDerivation {
      name = "suvi";
      version = "1.0";
      src = lib.fileset.toSource {
        root = ./.;
        fileset = globset.lib.globs ./. [
          "vinter_trace/vinter_trace.py"
        ];
      };

      propagatedBuildInputs = with pkgs.python3Packages; [
        pyyaml
        panda.packages.${system}.pypanda
      ];

      buildInputs = with pkgs; [
        suviRust
        qemu-utils
        panda.packages.${system}.default
      ];

      nativeBuildInputs = with pkgs; [
        makeWrapper
      ];

      dontBuild = true;

      installPhase = ''
        runHook preInstall

        mkdir -p "$out/bin" "$out/lib/panda/x86_64-softmmu/panda/plugins"

        cp "${suviRust}/lib/libvinter_trace.so" "$out/lib/panda/x86_64-softmmu/panda/plugins/panda_vinter_trace.so" 

        cp -t "$out/bin" "${suviRust}"/bin/{vinter_trace2img,vinter_report} vinter_trace/vinter_trace.py

        wrapProgram "$out/bin/vinter_trace.py" \
          --set PANDA_DIR "$out/lib/panda" \
          --prefix PATH : "${pkgs.python3Full}/bin:${pkgs.qemu-utils}/bin"
          
        wrapProgram "$out/bin/vinter_trace2img" \
          --set VINTER_TRACE_CMD "$out/bin/vinter_trace.py" \
          --prefix PATH : "${pkgs.qemu-utils}/bin"

        runHook postInstall
      '';
    };
  in
  {
    packages.${system} = {
      default = suvi;
      suvi = suvi;
    };
    
    devShells.${system}.default = pkgs.mkShell {
      inputsFrom = with pkgs; [
        linux
        suvi
        suviRust
      ];
      shellHook = ''
        # Set up a plugin directory for PANDA
        dir=target/panda/x86_64-softmmu/panda/plugins
        mkdir -p "$dir"
        [[ -e "$dir/panda_vinter_trace.so" ]] || ln -s "../../../../release/libvinter_trace.so" "$dir/panda_vinter_trace.so"
        export PANDA_DIR="$PWD/target/panda"
        export VINTER_TRACE_CMD="$PWD/vinter_trace/vinter_trace.py"
        # Put python3Full first so that we don't get python3
        export PATH="${pkgs.python3Full}/bin:$PATH"
      '';
    };
  };
}
