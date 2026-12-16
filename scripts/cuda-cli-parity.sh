#!/usr/bin/env bash
# Slice each fixture with `--cpu` and each requested `--cuda=<kernel>` through
# the real CUDA-built CLI, in plain, by-object and adaptive modes, and require
# byte-identical G-code. Run after building:
#
#   scripts/cuda-env.sh cargo oxide build --device-codegen-crate elysian_cuda_simt -- \
#     --release -p elysian-cli --features cuda
#   scripts/cuda-cli-parity.sh [simt tile]
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
kernels=("$@")
[ ${#kernels[@]} -gt 0 ] || kernels=(simt tile)
cli="$root/target/cuda/release/elysian-cli"
[ -x "$cli" ] || { echo "missing $cli (build it first)" >&2; exit 1; }
models=(
  tests/golden/cube_20mm.stl
  tests/corpus/modifiers_and_negatives.3mf
  tests/corpus/arachne_thin_walls.3mf
  "tests/calibration_block/3D+Printer+Test.3mf"
)
modes=("" "--by-object" "--adaptive-layer-height")
tmp=$(mktemp -d -t cuda-cli-parity.XXXXXX)
fail=0
for model in "${models[@]}"; do
  for mode in "${modes[@]}"; do
    # shellcheck disable=SC2086 # mode is empty or one flag
    scripts/cuda-env.sh "$cli" slice "$model" -o "$tmp/cpu.gcode" --cpu $mode >"$tmp/cpu.log" 2>&1
    for k in "${kernels[@]}"; do
      # shellcheck disable=SC2086
      if ! RUST_LOG=info scripts/cuda-env.sh "$cli" slice "$model" -o "$tmp/$k.gcode" --cuda="$k" $mode >"$tmp/$k.log" 2>&1; then
        echo "FAIL  $k ${mode:-plain} $model: $(tail -n1 "$tmp/$k.log")"
        fail=1
        continue
      fi
      backend=$(grep -oE "sliced .*cuda-[a-z]+\)" "$tmp/$k.log" | head -n1 || true)
      if cmp -s "$tmp/cpu.gcode" "$tmp/$k.gcode"; then
        echo "OK    $k ${mode:-plain} $model ($(wc -l <"$tmp/$k.gcode") lines, log: $backend)"
      else
        echo "DIFF  $k ${mode:-plain} $model"
        fail=1
      fi
    done
  done
done
rm -rf "$tmp"
exit "$fail"
