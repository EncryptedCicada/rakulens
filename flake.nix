{
  description = "A flake for building and developing rakulens";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      flake-utils,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs { inherit system overlays; };

        runtimeLibs = with pkgs; [
          wayland
          libxkbcommon
          # libusb1
          pipewire
          ffmpeg
          systemd
          gst_all_1.gstreamer
          # appsrc, videoconvert (+ gstreamer-app headers for the crate)
          gst_all_1.gst-plugins-base
          gst_all_1.gst-plugins-good
          # h264parse, va (VA-API hardware decoders)
          gst_all_1.gst-plugins-bad
          # avdec_h264 (software fallback decoder)
          gst_all_1.gst-libav
          # x264enc: only used to generate H.264 test streams (tests, test_camera example)
          gst_all_1.gst-plugins-ugly
        ];

        buildDeps = with pkgs; [
          protobuf
          openssl
          pkg-config
          clang
          llvmPackages.libclang
        ];

        cargoToml = with builtins; fromTOML (readFile ./Cargo.toml);
      in
      {
        # --- THE PACKAGE (nix build & nix run) ---
        packages.default =
          with pkgs;
          rustPlatform.buildRustPackage {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;

            src = ./.;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = [
              pkg-config
              makeWrapper
              clang
              llvmPackages.libclang
            ];

            buildInputs = buildDeps ++ runtimeLibs;

            LIBCLANG_PATH = "${llvmPackages.libclang.lib}/lib";

            postInstall = ''
              wrapProgram $out/bin/${cargoToml.package.name} \
                --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath runtimeLibs}"
            '';
          };

        # --- THE DEVSHELL (nix develop) ---
        devShells.default =
          with pkgs;
          mkShell {
            nativeBuildInputs = [
              (rust-bin.stable.latest.default.override {
                extensions = [
                  "rust-src"
                  "rust-analyzer"
                  "clippy"
                ];
              })
              # rust-bin.stable.latest.rust-analyzer
              pkg-config
              clang
              llvmPackages.libclang
            ];

            buildInputs = buildDeps ++ runtimeLibs;

            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
          };
      }
    );
}
