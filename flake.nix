{
  description = "A terminal album art viewer for mpd, now made in Rust!";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    git-hooks.url = "github:cachix/git-hooks.nix";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      inherit (self) inputs;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      overlays = [ (import rust-overlay) ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            system = system;
            pkgs = import nixpkgs { inherit system overlays; };
          }
        );
      mkSawari =
        package: pkgs:
        pkgs.callPackage ./nix/${package}.nix {
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        };
    in
    {
      formatter = forAllSystems (
        { pkgs, system }:
        let
          config = self.checks.${system}.pre-commit-check.config;
          inherit (config) package configFile;
          script = ''
            ${pkgs.lib.getExe package} run --all-files --config ${configFile}
          '';
        in
        pkgs.writeShellScriptBin "pre-commit-run" script
      );

      packages = forAllSystems (
        { pkgs, system }:
        {
          default = mkSawari "build" pkgs;
          dev = mkSawari "dev" pkgs;
          dev-shell = mkSawari "dev-shell" pkgs;
          sawari-vis = self.packages.${system}.default;
        }
      );

      overlays = {
        default = final: _: {
          sawari-vis = mkSawari "build" final;
        };
        sawari-vis = self.overlays.default;
      };

      checks = forAllSystems (
        { pkgs, system }:
        {
          pre-commit-check = inputs.git-hooks.lib.${system}.run {
            src = ./.;
            settings.rust = {
              check.cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };
            };
            hooks = {
              nixfmt.enable = true;

              clippy =
                let
                  rust-toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
                  clippy = pkgs.writeShellApplication {
                    name = "my-clippy";
                    runtimeInputs = [
                      rust-toolchain
                    ];
                    text = ''
                      export LIBCLANG_PATH="${pkgs.libclang.lib}/lib"
                      ${rust-toolchain}/bin/cargo clippy --offline
                    '';
                  };
                in
                {
                  enable = true;
                  extraPackages = with pkgs; [
                    libpulseaudio
                    pkg-config
                    clang
                    rust-toolchain
                  ];
                  package = clippy;
                  entry = "${pkgs.lib.getExe clippy}";
                  pass_filenames = false;
                };

              cargo-test =
                let
                  rust-toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
                  cargo-test = pkgs.writeShellApplication {
                    name = "cargo-test";
                    runtimeInputs = [
                      rust-toolchain
                    ];
                    text = ''
                      export LIBCLANG_PATH="${pkgs.libclang.lib}/lib"
                      ${rust-toolchain}/bin/cargo test --release
                    '';
                  };
                in
                {
                  enable = true;
                  extraPackages = with pkgs; [
                    libpulseaudio
                    pkg-config
                    clang
                    rust-toolchain
                  ];
                  package = cargo-test;
                  entry = "${pkgs.lib.getExe cargo-test}";
                  pass_filenames = false;
                };
            };
            package = pkgs.prek;
          };
        }
      );

      devShells = forAllSystems (
        { pkgs, system }:
        let
          inherit (self.checks.${system}.pre-commit-check) shellHook enabledPackages;
        in
        {
          default = pkgs.mkShell {
            buildInputs = enabledPackages;

            nativeBuildInputs = [
              self.packages.${system}.dev-shell
            ];

            shellHook = shellHook + ''
              cargo build
              export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:${pkgs.libpulseaudio}/lib"
            '';

            LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
          };
        }
      );

      homeModules.default = import ./nix/hm.nix self;
    };
}
