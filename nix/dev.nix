{
  rustToolchain,
  rustPlatform,
  libpulseaudio,
  pkg-config,
  libclang,
  clang,
  lib,
}:
let
  sawariCargoLock = fromTOML (builtins.readFile ../Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = "sawari-vis";
  version = sawariCargoLock.package.version;
  src = ../.;

  buildType = "debug";

  buildInputs = [
    libpulseaudio
  ];

  nativeBuildInputs = [
    pkg-config
    clang
  ];

  LIBCLANG_PATH = "${libclang.lib}/lib";

  cargoLock.lockFile = ../Cargo.lock;

  rustToolchain = rustToolchain;

  meta = with lib; {
    description = "A modern, high-performance, ultra-customizable terminal audio visualizer written in Rust (Drop-in replacement for Cava).";
    homepage = "https://github.com/Immelancholy/sawari-vis";
    license = licenses.mit;
    maintainers = with maintainers; [ Immelancholy ];
    mainProgram = "sawari";
  };
}
