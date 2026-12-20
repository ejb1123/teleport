#!/usr/bin/env bash
# Verify the requested Linux paths on real devices. For a hybrid host run
# tools/check-gpu.sh nvenc vaapi qsv. Each target requires H.264 and HEVC
# encode/decode on that backend. NVENC and VA-API also require DMA-BUF
# capture and GPU presentation. Optional tests can report success on SKIP,
# so check their per-device evidence even when cargo exits successfully.
set -euo pipefail
cd "$(dirname "$0")/.."

if (($# == 0)); then
    echo 'Usage: tools/check-gpu.sh <nvenc|vaapi|qsv> [...]' >&2
    exit 2
fi
for target in "$@"; do
    case "$target" in
        nvenc|vaapi|qsv) ;;
        *) echo "Unknown GPU target: $target" >&2; exit 2 ;;
    esac
done
if [[ -z ${TELEPORT_GPU_SHELL:-} ]]; then
    exec nix develop --command env TELEPORT_GPU_SHELL=1 bash tools/check-gpu.sh "$@"
fi

export TELEPORT_TEST_HARDWARE=1 TELEPORT_VIDEO_BACKEND=ffmpeg
# Reuse the same binary for every device. A timed test must never include
# compilation or waiting for another Cargo process to release its lock.
binary=$(cargo test --locked --bin teleport --no-run --message-format=json-render-diagnostics |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "teleport" and .profile.test and .executable) | .executable')
[[ -x $binary ]] || { echo 'Missing Teleport test executable' >&2; exit 1; }
log=$(mktemp)
trap 'rm -f "$log"' EXIT
run_gpu_test() {
    timeout --kill-after=10s 120s "$binary" --ignored --nocapture --test-threads=1 "$@" 2>&1 | tee "$log"
}
require_gpu_pass() {
    if ! grep -Eq "PASS $1" "$log"; then
        echo "Missing GPU test result for $1. Check device access and SKIP lines above." >&2
        exit 1
    fi
}

capture=()
for target in "$@"; do
    decoder=$target
    case "$target" in
        nvenc) decoder=cuda; capture+=("$target") ;;
        vaapi) capture+=("$target") ;;
    esac
    TELEPORT_TEST_ENCODER="$target" run_gpu_test direct_hardware_encode_decode_both_codecs
    for codec in h264 hevc; do
        require_gpu_pass "${codec}_$target -> $decoder: [1-9][0-9]* frames"
    done
done

if ((${#capture[@]})); then
    run_gpu_test zero_copy_dmabuf_encode_matches_source_colours
    for target in "${capture[@]}"; do
        require_gpu_pass "h264_$target (Some|None).*crop=false"
        require_gpu_pass "hevc_$target (Some|None).*crop=false"
    done
    for target in "${capture[@]}"; do
        if [[ $target == nvenc ]]; then
            run_gpu_test zero_copy_cuda_gl_presentation_matches_cpu_decode
            require_gpu_pass 'cuda H264 '
        else
            run_gpu_test zero_copy_vaapi_egl_presentation_matches_cpu_decode
            require_gpu_pass 'vaapi@/dev/dri/renderD[0-9]+ .* H264'
        fi
    done
fi
