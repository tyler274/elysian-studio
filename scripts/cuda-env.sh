#!/usr/bin/env bash
# Run a command inside the opt-in CUDA dev shell (nix/cuda): CUDA 13.4 toolkit
# (nvcc, libNVVM, libdevice, nvJitLink, tileiras), clang 21 for bindgen, and
# the cc-nolld linker shim.
#
#   scripts/cuda-env.sh cargo oxide build --device-codegen-crate elysian_cuda_simt \
#     -- -p elysian-cli --features cuda
#   scripts/cuda-env.sh cargo oxide test --device-codegen-crate elysian_cuda_simt \
#     -- -p elysian-gpu --features cuda --test cuda_selftest
#
# One-time setup (cargo-oxide and its codegen backend are pinned to the same
# cuda-rust rev as Cargo.toml and built with rustc 1.99.1):
#
#   cargo +1.99.1 install --locked --git https://github.com/NVIDIA/cuda-rust.git \
#     --rev 6450374d9b346a46c0de11f283ebd4d8db036622 cargo-oxide
#   scripts/cuda-env.sh cargo oxide setup   # caches ~/.cargo/cuda-oxide/
#
# Env knobs: CARGO_OXIDE_BIN (dir holding cargo-oxide, default: PATH),
# RUSTUP_TOOLCHAIN (default 1.99.1, must match the cached backend),
# CARGO_TARGET_DIR (default target/cuda, so CUDA builds never share the
# default target dir).
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)

if [ "$#" -eq 0 ]; then
  set -- bash
fi

export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.1}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/cuda}"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=cc-nolld
export CARGO_OXIDE_BIN="${CARGO_OXIDE_BIN:-}"

# Prepend inside the shell so the dev shell's own PATH entries survive.
exec nix develop "$root/nix/cuda" -c bash -c \
  'PATH="${CARGO_OXIDE_BIN:+$CARGO_OXIDE_BIN:}$PATH" exec "$@"' cuda-env "$@"
