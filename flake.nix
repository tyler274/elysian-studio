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
            ./scripts
            ./resources
            ./tests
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
    in
    {
      packages = forAllSystems (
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
          common = {
            pname = "elysian-studio";
            version = "0.1.0";
            src = srcFor pkgs;
            cargoLock.lockFile = ./Cargo.lock;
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
          };
          wrapVulkan =
            drv:
            drv.overrideAttrs (old: {
              postFixup = (old.postFixup or "") + ''
                for bin in "$out"/bin/*; do
                  wrapProgram "$bin" \
                    --set WGPU_BACKEND vulkan \
                    --set LIB_VULKAN_PATH ${pkgs.vulkan-loader}/lib \
                    --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath gpuLibs} \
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
                  "-p"
                  "elysian-cli"
                  "-p"
                  "elysian-geom"
                  "-p"
                  "elysian-slicer"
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

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          rust = rustFor pkgs;
          gpuLibs = with pkgs; [
            vulkan-loader
            wayland
            libxkbcommon
            libGL
            libx11
            libxcursor
            libxi
            libxrandr
            pkg-config
            openssl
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
            ++ gpuLibs;
            WGPU_BACKEND = "vulkan";
            LIB_VULKAN_PATH = "${pkgs.vulkan-loader}/lib";
            PKG_CONFIG_PATH = "${pkgs.vulkan-loader.dev}/lib/pkgconfig";
            LD_LIBRARY_PATH = "${pkgs.lib.makeLibraryPath gpuLibs}:/run/opengl-driver/lib";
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
