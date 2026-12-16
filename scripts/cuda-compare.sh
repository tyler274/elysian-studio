#!/usr/bin/env bash
# Compare the contour pass on CPU, Vulkan, CUDA SIMT and CUDA Tile.
#
#   scripts/cuda-compare.sh [rounds] [model ...]
#
# Builds the `contour_bench` example in release with the `cuda` feature via
# `cargo oxide` (scripts/cuda-env.sh), then runs each backend in a fresh
# process per round, alternating backends so warmup and machine noise favor
# none. Every run checks all layers against the CPU contours first (Vulkan
# mismatches are reported, CUDA mismatches abort). Prints per-backend medians
# and ranges for cold init, warm contour time and toolpath time.
#
# Env: CARGO_OXIDE_BIN (dir with cargo-oxide), BACKENDS (default
# "cpu vulkan simt tile"), RUNS_PER_PROCESS (warm runs per process, default 3).
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
rounds=${1:-5}
shift || true
models=("$@")
if [ ${#models[@]} -eq 0 ]; then
  models=(
    tests/golden/cube_20mm.stl
    tests/corpus/modifiers_and_negatives.3mf
    tests/corpus/arachne_thin_walls.3mf
    "tests/calibration_block/3D+Printer+Test.3mf"
  )
fi
backends=${BACKENDS:-"cpu vulkan simt tile"}
per_process=${RUNS_PER_PROCESS:-3}

scripts/cuda-env.sh cargo oxide build --device-codegen-crate elysian_cuda_simt -- \
  --release -p elysian-gpu --features cuda --example contour_bench >&2
bin="$root/target/cuda/release/examples/contour_bench"
[ -x "$bin" ] || { echo "missing $bin" >&2; exit 1; }

# On NixOS after a driver update without reboot, /run/opengl-driver holds
# userspace newer than the loaded kernel module and Vulkan finds no adapter.
# Point the Vulkan loader at the booted system's driver when it exists.
if [ -z "${VK_DRIVER_FILES:-}" ] && [ -e /run/booted-system ] && command -v nix-store >/dev/null; then
  booted=$(nix-store -qR /run/booted-system 2>/dev/null | grep -E -- '-graphics-drivers$' | head -n1 || true)
  if [ -n "$booted" ] && [ -e "$booted/share/vulkan/icd.d/nvidia_icd.json" ]; then
    export VK_DRIVER_FILES="$booted/share/vulkan/icd.d/nvidia_icd.json"
    echo "vulkan driver: $VK_DRIVER_FILES" >&2
  fi
fi

out=$(mktemp -t cuda-compare.XXXXXX)
echo "uptime: $(uptime)" >&2
echo "raw results: $out" >&2
for model in "${models[@]}"; do
  for ((r = 0; r < rounds; r++)); do
    for b in $backends; do
      # Run inside the CUDA shell for the driver/toolkit library paths.
      scripts/cuda-env.sh "$bin" "$model" "$b" "$per_process" 2>>"$out.log" |
        sed "s|^|$model\t|" >>"$out"
    done
  done
done

python3 - "$out" <<'EOF'
import collections, statistics, sys
cold = collections.defaultdict(list)
warm = collections.defaultdict(list)
tool = collections.defaultdict(list)
mism = collections.defaultdict(int)
for line in open(sys.argv[1]):
    f = line.rstrip("\n").split("\t")
    model, kind, backend = f[0], f[1], f[2]
    key = (model, backend)
    if kind == "COLD":
        cold[key].append(float(f[3]))
    elif kind == "RESULT":
        warm[key].append(float(f[4]))
        tool[key].append(float(f[5]))
        mism[key] += int(f[6])
def fmt(v):
    return f"{statistics.median(v):9.2f} [{min(v):.2f}-{max(v):.2f}] n={len(v)}" if v else "n/a"
print(f"{'model':45} {'backend':7} {'cold init ms':32} {'warm contours ms':32} {'toolpaths ms':32} mismatched_layers")
for key in sorted(warm):
    print(f"{key[0][-45:]:45} {key[1]:7} {fmt(cold[key]):32} {fmt(warm[key]):32} {fmt(tool[key]):32} {mism[key]}")
EOF
