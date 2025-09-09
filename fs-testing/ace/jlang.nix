{
  stdenv,
  zig,
  zig015,
}:

stdenv.mkDerivation {
  name = "jlang";

  src = ./jlang.zig;
  dontUnpack = true;

  nativeBuildInputs = [ zig015 zig.hook ];

  buildPhase = ''
    runHook preBuild
    zig build-exe -O ReleaseSafe --name jlang -mcpu x86_64 "$src"
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -D -m 755 jlang $out/bin/jlang
    runHook postInstall
  '';
}
