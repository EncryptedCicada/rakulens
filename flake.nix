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

        # --- Android (rakulens-android + android/ Kotlin shell) ---
        # Separate package set so accepting the Android SDK license only affects the
        # Android shell. NOTE: accept_license = true means accepting Google's Android SDK
        # license terms (decided 2026-12-06).
        androidPkgs = import nixpkgs {
          inherit system overlays;
          config = {
            allowUnfree = true;
            android_sdk.accept_license = true;
          };
        };
        androidBuildTools = "36.0.0";
        androidComposition = androidPkgs.androidenv.composeAndroidPackages {
          platformVersions = [ "36" ];
          buildToolsVersions = [ androidBuildTools ];
          includeNDK = true;
          includeEmulator = false;
          includeSystemImages = false;
          includeSources = false;
        };
        androidSdk = androidComposition.androidsdk;
        androidSdkRoot = "${androidSdk}/libexec/android-sdk";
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

        # --- ANDROID DEVSHELL (nix develop .#android) ---
        # Builds the Rust core with cargo-ndk and the APK with the Gradle wrapper in android/.
        devShells.android =
          with androidPkgs;
          mkShell {
            nativeBuildInputs = [
              (rust-bin.stable.latest.default.override {
                extensions = [
                  "rust-src"
                  "rust-analyzer"
                  "clippy"
                ];
                # arm64 for phones, x86_64 for the emulator.
                targets = [
                  "aarch64-linux-android"
                  "x86_64-linux-android"
                ];
              })
              cargo-ndk
              jdk17
              protobuf
              androidSdk
            ];

            ANDROID_HOME = androidSdkRoot;
            ANDROID_SDK_ROOT = androidSdkRoot;
            ANDROID_NDK_ROOT = "${androidSdkRoot}/ndk-bundle";
            ANDROID_NDK_HOME = "${androidSdkRoot}/ndk-bundle";
            JAVA_HOME = jdk17.home;
            # NOTE: The aapt2 that Gradle downloads from Maven is a generic Linux binary
            # that can't run on NixOS; point the Android Gradle Plugin at the SDK's own.
            GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidSdkRoot}/build-tools/${androidBuildTools}/aapt2";
          };
      }
    );
}
