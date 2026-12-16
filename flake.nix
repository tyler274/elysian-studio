{
  description = "Safe-Rust Elysian Studio rewrite (iced + wgpu/Vulkan)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # GitHub ElyMalloc (not path:) so gitignored rust/target stays out of the store.
    elymalloc = {
      url = "github:tyler274/ElyMalloc";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-overlay.follows = "rust-overlay";
    };
    elyld = {
      url = "github:tyler274/ElyLD";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      elymalloc,
      elyld,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [
            rust-overlay.overlays.default
            elyld.overlays.default
            elymalloc.overlays.default
          ];
        };
      rustFor =
        pkgs:
        pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rustfmt"
            "clippy"
          ];
        };
      srcFor =
        pkgs:
        pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./.cargo
            ./crates
            ./vendor
            ./scripts
            ./resources
            ./tests
            ./deny.toml
            ./rust-toolchain.toml
            ./LICENSE
            ./README.md
          ];
        };
      placeMimalloc = ''
        mkdir -p "$NIX_BUILD_TOP/mimalloc"
        cp -a "${elymalloc}/rust" "$NIX_BUILD_TOP/mimalloc/rust"
        chmod -R u+w "$NIX_BUILD_TOP/mimalloc"
      '';
      mkBuildEnv =
        system:
        let
          pkgs = pkgsFor system;
          rust = rustFor pkgs;
          rustPlatform = pkgs.makeRustPlatform {
            rustc = rust;
            cargo = rust;
          };
          gpuLibs = with pkgs; [
            vulkan-loader
            wayland
            libxkbcommon
            libGL
            libx11
            libxcursor
            libxi
            libxrandr
          ];
          # Include libstdc++.so.6 for native C++ deps (e.g. openh264 in elysian-protocol).
          runtimeLibs = gpuLibs ++ [ pkgs.stdenv.cc.cc.lib ];
          common = {
            pname = "elysian-studio";
            version = "0.1.0";
            src = srcFor pkgs;
            cargoLock = {
              lockFile = ./Cargo.lock;
              # NVIDIA cuda-rust (opt-in `cuda` feature). One checkout serves
              # every crate from that rev; bump this hash with the rev.
              outputHashes."cuda-core-0.5.0" = "sha256-Trb53IiJGdUPNtEtbOaJM3IXIbV7JoDHuUMt4cCqY98=";
            };
            auditable = false;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
              pkgs.elyld
              pkgs.autoAddDriverRunpath
            ];
            buildInputs = gpuLibs ++ [
              pkgs.openssl
            ];
            env = {
              WGPU_BACKEND = "vulkan";
              LIB_VULKAN_PATH = "${pkgs.vulkan-loader}/lib";
              PKG_CONFIG_PATH = "${pkgs.vulkan-loader.dev}/lib/pkgconfig";
            };
            postUnpack = placeMimalloc;
            preCheck = ''
              export HOME="$TMPDIR/home"
              mkdir -p "$HOME"
              # Work around #31: ElyLD currently misaligns .rodata.cst32 on x86_64 AVX2
              # (crc32fast::calculate_avx2 / sha2::sha512_compress_x86_64_avx2).
              export ELYSIAN_USE_SYSTEM_LD=1
              export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath runtimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            '';
          };
        in
        {
          inherit
            pkgs
            rust
            rustPlatform
            gpuLibs
            runtimeLibs
            common
            ;
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          env = mkBuildEnv system;
          inherit (env)
            pkgs
            rustPlatform
            runtimeLibs
            common
            ;
          wrapVulkan =
            drv:
            drv.overrideAttrs (old: {
              postFixup = (old.postFixup or "") + ''
                for bin in "$out"/bin/*; do
                  wrapProgram "$bin" \
                    --set WGPU_BACKEND vulkan \
                    --set LIB_VULKAN_PATH ${pkgs.vulkan-loader}/lib \
                    --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath runtimeLibs} \
                    --prefix LD_LIBRARY_PATH : /run/opengl-driver/lib \
                    --prefix XDG_DATA_DIRS : /run/opengl-driver/share \
                    --prefix XDG_DATA_DIRS : "$out/share"
                done
              '';
            });
        in
        rec {
          elysian-cli = wrapVulkan (
            rustPlatform.buildRustPackage (
              common
              // {
                pname = "elysian-cli";
                cargoBuildFlags = [
                  "-p"
                  "elysian-cli"
                  "-p"
                  "elysian-vmp-dump"
                ];
                cargoTestFlags = [
                  "--workspace"
                ];
                doCheck = true;
              }
            )
          );
          elysian-studio = wrapVulkan (
            rustPlatform.buildRustPackage (
              common
              // {
                pname = "elysian-studio";
                cargoBuildFlags = [
                  "-p"
                  "elysian-ui"
                  "-p"
                  "elysian-vmp-dump"
                ];
                doCheck = false;
                postInstall = ''
                  install -Dm644 ${./resources/elysian-studio.desktop} \
                    "$out/share/applications/elysian-studio.desktop"
                  mkdir -p "$out/share/icons"
                  cp -R ${./resources/icons}/hicolor "$out/share/icons/hicolor"
                '';
              }
            )
          );
          default = elysian-cli;
        }
      );

      checks = forAllSystems (
        system:
        let
          env = mkBuildEnv system;
          inherit (env)
            pkgs
            rust
            rustPlatform
            common
            ;
        in
        {
          workspace-tests = rustPlatform.buildRustPackage (
            common
            // {
              pname = "elysian-studio-workspace-tests";
              dontBuild = true;
              doCheck = true;
              cargoTestFlags = [
                "--workspace"
              ];
              installPhase = ''
                touch "$out"
              '';
              dontFixup = true;
            }
          );

          clippy = rustPlatform.buildRustPackage (
            common
            // {
              pname = "elysian-studio-clippy";
              doCheck = false;
              buildPhase = ''
                runHook preBuild
                cargo clippy --workspace --all-targets --offline -- -D warnings
                runHook postBuild
              '';
              installPhase = ''
                touch "$out"
              '';
              dontFixup = true;
            }
          );

          fmt = pkgs.runCommand "elysian-studio-fmt" { nativeBuildInputs = [ rust ]; } ''
            find ${srcFor pkgs}/crates -name '*.rs' -print0 \
              | xargs -0 rustfmt --edition 2021 --check
            touch "$out"
          '';
        }
      );

      devShells = forAllSystems (
        system:
        let
          env = mkBuildEnv system;
          inherit (env) pkgs rust gpuLibs;
          devLibs = gpuLibs ++ [
            pkgs.pkg-config
            pkgs.openssl
            pkgs.stdenv.cc.cc.lib
          ];
        in
        {
          default = pkgs.mkShell {
            packages = [
              rust
              pkgs.cargo-deny
              pkgs.git-lfs
              pkgs.pkg-config
              pkgs.elyld
              # Mirror tooling (scripts/mirror-push.sh, .github/workflows/mirror.yml)
              pkgs.jq
              pkgs.bitwarden-cli
              pkgs.openssh
              pkgs.curl
              pkgs.shellcheck
              pkgs.actionlint
            ]
            ++ gpuLibs
            ++ [
              pkgs.openssl
            ];
            WGPU_BACKEND = "vulkan";
            LIB_VULKAN_PATH = "${pkgs.vulkan-loader}/lib";
            PKG_CONFIG_PATH = "${pkgs.vulkan-loader.dev}/lib/pkgconfig";
            LD_LIBRARY_PATH = "${pkgs.lib.makeLibraryPath devLibs}:/run/opengl-driver/lib";
            # Prefer the proprietary ICD when the host has it (NixOS NVIDIA).
            # Mesa nouveau/lvp JSONs sit in the same directory otherwise.
            VK_ICD_FILENAMES = "/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json";
            VK_DRIVER_FILES = "/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json";
          };
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt-rfc-style);
    };
}
