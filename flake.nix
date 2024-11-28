{
  description = "Suvi: Crash consistency testing for PM and NVMe File Systems";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, fenix }:
  let
    system = "x86_64-linux";
    overlays = [ fenix.overlays.default ];
    pkgs = import nixpkgs { inherit system overlays; };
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
      src = ./.;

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
      src = ./.;

      propagatedBuildInputs = with pkgs.python3Packages; [
        pyyaml
        pycparser
        libfdt
        cffi
        colorama
      ];

      buildInputs = with pkgs; [
        # Suvi
        suviRust
        qemu-utils

        # Panda
        chrpath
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
      ];

      nativeBuildInputs = with pkgs; [
        pkg-config
        makeWrapper
        python3Packages.setuptools
        python3Packages.pip
      ];

      patches = [
        # from panda/flake.nix
        (pkgs.writeText "fix-rpath-error.patch" ''
          diff --git a/panda/Makefile b/panda/Makefile
          index cc2064de42..8b357e9a9a 100644
          --- a/panda/Makefile
          +++ b/panda/Makefile
          @@ -653,7 +653,6 @@ newtoobig=$(shell oldrp="$(rppart)" ; oldrplen=`expr $''${$(number_sign)oldrp} - 6
           endif

           install: all $(if $(BUILD_DOCS),install-doc) install-datadir install-localstatedir
          -ifeq ($(newtoobig), false)
           ifneq ($(TOOLS),)
           	$(call install-prog,$(subst qemu-ga,qemu-ga$(EXESUF),$(TOOLS)),$(DESTDIR)$(bindir))
           endif
          @@ -684,9 +683,6 @@ endif
           	for d in $(TARGET_DIRS); do \
           	$(MAKE) $(SUBDIR_MAKEFLAGS) TARGET_DIR=$$d/ -C $$d $@ || exit 1 ; \
                   done
          -else
          -	$(error new RPATH too long - cannot adjust .so files for installation)
          -endif

           # various test targets
           test speed: all
        '')
      ];
      postPatch = ''
        (
          cd panda
          patchShebangs --build panda/scripts/*.py panda/python/core/create_panda_datatypes.py
          # from panda/flake.nix
          substituteInPlace panda/python/core/pandare/utils.py \
            --replace \
            'pjoin(python_package, arch_dir), pjoin(local_build, arch_dir)' \
            'realpath(pjoin(dirname(__file__), "../../../../bin"))'
          substituteInPlace panda/python/core/pandare/panda.py \
            --replace 'self.plugin_path = plugin_path' "self.plugin_path = plugin_path or pjoin('$out', 'lib/panda', arch)" \
            --replace 'if libpanda_path:' 'if True:' \
            --replace '= libpanda_path' "= libpanda_path or pjoin('$out', 'bin', f'libpanda-{arch}.so')" \
            --replace 'realpath(pjoin(self.get_build_dir(), "pc-bios"))' "pjoin('$out', 'share/panda')"
          )
      '';

      buildPhase = ''
        runHook preBuild

        prefix="$out" bash ./build-panda.sh

        runHook postBuild
      '';

      installPhase = ''
        runHook preInstall

        mkdir -p "$out/bin" "$out/lib"

        make -C panda/build install
        cp -rt "$out/lib/panda" panda/panda/python
        cp "${suviRust}/lib/libvinter_trace.so" "$out/lib/panda/x86_64/panda_vinter_trace.so" 

        cp -t "$out/bin" "${suviRust}"/bin/{vinter_trace2img,vinter_report} vinter_trace/vinter_trace.py

        wrapProgram "$out/bin/vinter_trace.py" \
          --prefix PYTHONPATH : "$PYTHONPATH:$out/lib/panda/python/core" \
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
        export PYTHONPATH="$PWD/panda/panda/python/core:$PYTHONPATH"
        # Put python3Full first so that we don't get python3
        export PATH="${pkgs.python3Full}/bin:$PATH"
      '';
    };
  };
}
