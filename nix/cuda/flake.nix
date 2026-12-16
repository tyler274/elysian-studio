# Opt-in CUDA dev shell for the `cuda` feature (cuda-oxide SIMT + cutile-rs Tile).
#
# Kept out of the top-level flake on purpose: CUDA is unfree, and evaluating it
# from ../../flake.nix would make `nix flake show/check` need allowUnfree.
# Enter it with `scripts/cuda-env.sh <cmd>` from the repo root.
{
  description = "Elysian Studio CUDA Rust dev shell (CUDA 13.4, clang 21)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        config.allowUnfree = true;
        config.cudaSupport = true;
      };
      cp = pkgs.cudaPackages_13_4;
      llvm = pkgs.llvmPackages_21;

      # cuda-oxide and cutile look for one CUDA_HOME holding nvcc, libNVVM,
      # libdevice, nvJitLink, tileiras and headers. nixpkgs splits those
      # across outputs, so merge them into a single tree.
      toolkit = pkgs.runCommand "cuda-13.4-tree" { } ''
        mkdir -p $out
        for p in ${
          pkgs.lib.concatMapStringsSep " " toString [
            cp.cuda_nvcc
            (cp.cuda_nvcc.dev or cp.cuda_nvcc)
            cp.cuda_cudart
            (cp.cuda_cudart.dev or cp.cuda_cudart)
            (cp.cuda_cudart.lib or cp.cuda_cudart)
            cp.cuda_crt
            cp.cuda_cccl
            cp.libnvvm
            cp.libnvjitlink
            (cp.libnvjitlink.lib or cp.libnvjitlink)
            (cp.libnvjitlink.dev or cp.libnvjitlink)
            (cp.libcurand.include or cp.libcurand)
            (cp.libcurand.dev or cp.libcurand)
            cp.cuda_tileiras
            cp.cuda_sanitizer_api
          ]
        }; do
          cp -rL --no-preserve=mode $p/. $out/ 2>/dev/null || true
        done
        chmod -R u+w $out
        chmod +x $out/bin/* || true
        find $out -name '*.so*' -exec chmod +x {} \; || true
        if [ -d $out/lib ] && [ ! -e $out/lib64 ]; then ln -s lib $out/lib64; fi
      '';

      # rustup's 1.99.1 picks its self-contained rust-lld (`-fuse-ld=lld` plus
      # `-B.../gcc-ld`), which is broken on this host. Strip both and link with
      # the shell's cc. Device code is unaffected (libNVVM/nvJitLink).
      ccNoLld = pkgs.writeShellScriptBin "cc-nolld" ''
        args=()
        for a in "$@"; do
          case "$a" in
            -fuse-ld=lld) ;;
            -B*gcc-ld) ;;
            *) args+=("$a") ;;
          esac
        done
        exec cc "''${args[@]}"
      '';
    in
    {
      packages.${system} = {
        inherit toolkit;
        cc-nolld = ccNoLld;
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [
          llvm.clang
          llvm.llvm
          llvm.libclang
          ccNoLld
          pkgs.pkg-config
          pkgs.openssl
          pkgs.libffi
          pkgs.zlib
          pkgs.libxml2
        ];
        CUDA_HOME = toolkit;
        CUDA_PATH = toolkit;
        CUDA_TOOLKIT_PATH = toolkit;
        LIBCLANG_PATH = "${llvm.libclang.lib}/lib";
        BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.lib.getDev pkgs.stdenv.cc.libc}/include -isystem ${llvm.libclang.lib}/lib/clang/21/include";
        shellHook = ''
          export PATH=${toolkit}/bin:$PATH
          export LD_LIBRARY_PATH=/run/opengl-driver/lib:${toolkit}/lib:${toolkit}/nvvm/lib64''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
        '';
      };
    };
}
