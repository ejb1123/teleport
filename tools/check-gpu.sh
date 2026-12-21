#!/usr/bin/env bash
# Verify the requested Linux paths on real devices. For a hybrid host run
# tools/check-gpu.sh nvenc vaapi qsv. Use amd to verify each AMD render
# node, or pin one with TELEPORT_VAAPI_DEVICE=/dev/dri/renderDNNN.
# Each target requires H.264 and HEVC
# encode/decode on that backend. NVENC and VA-API also require DMA-BUF
# capture and GPU presentation. Optional tests can report success on SKIP,
# so check their per-device evidence even when cargo exits successfully.
set -euo pipefail
cd "$(dirname "$0")/.."

if (($# == 0)); then
    echo 'Usage: tools/check-gpu.sh <nvenc|vaapi|qsv|amd> [...]' >&2
    exit 2
fi
for target in "$@"; do
    case "$target" in
        nvenc|vaapi|qsv|amd) ;;
        *) echo "Unknown GPU target: $target" >&2; exit 2 ;;
    esac
done
if [[ -n ${TELEPORT_VAAPI_DEVICE:-} && ! ${TELEPORT_VAAPI_DEVICE} =~ ^/dev/dri/renderD[0-9]+$ ]]; then
    echo 'TELEPORT_VAAPI_DEVICE must be a DRM render node such as /dev/dri/renderD129' >&2
    exit 2
fi
amd_nodes=()
for target in "$@"; do
    if [[ $target == amd ]]; then
        for sysnode in /sys/class/drm/renderD[0-9]*; do
            node=/dev/dri/${sysnode##*/}
            [[ -r $sysnode/device/vendor && -c $node ]] || continue
            [[ -z ${TELEPORT_VAAPI_DEVICE:-} || $TELEPORT_VAAPI_DEVICE == "$node" ]] || continue
            if [[ $(<"$sysnode/device/vendor") == 0x1002 ]]; then
                amd_nodes+=("$node")
            fi
        done
        if ((${#amd_nodes[@]} == 0)); then
            echo 'No AMD DRM render node matches the request (PCI vendor 0x1002).' >&2
            exit 1
        fi
        break
    fi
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

check_gpu_device() {
    local target=$1 decoder=$1 codec
    local node=${TELEPORT_VAAPI_DEVICE:-}
    if [[ $target == nvenc ]]; then decoder=cuda; fi
    TELEPORT_TEST_ENCODER="$target" run_gpu_test direct_hardware_encode_decode_both_codecs
    for codec in h264 hevc; do
        require_gpu_pass "${codec}_$target -> $decoder: [1-9][0-9]* frames"
    done
    if [[ $target == qsv ]]; then return; fi
    TELEPORT_TEST_ENCODER="$target" run_gpu_test zero_copy_dmabuf_encode_matches_source_colours
    for codec in h264 hevc; do
        if [[ $target == vaapi && -n $node ]]; then
            require_gpu_pass "${codec}_vaapi Some\(\"$node\"\).*crop=false"
        else
            require_gpu_pass "${codec}_$target (Some|None).*crop=false"
        fi
    done
    if [[ $target == nvenc ]]; then
        run_gpu_test zero_copy_cuda_gl_presentation_matches_cpu_decode
        require_gpu_pass 'cuda H264 '
        require_gpu_pass 'cuda H265 '
    else
        run_gpu_test zero_copy_vaapi_egl_presentation_matches_cpu_decode
        require_gpu_pass "vaapi@${node:-/dev/dri/renderD[0-9]+} .* H264"
        require_gpu_pass "vaapi@${node:-/dev/dri/renderD[0-9]+} .* H265"
    fi
}

for target in "$@"; do
    if [[ $target == amd ]]; then
        for node in "${amd_nodes[@]}"; do
            echo "Checking AMD VA-API on $node"
            TELEPORT_VAAPI_DEVICE="$node" check_gpu_device vaapi
        done
    else
        check_gpu_device "$target"
    fi
done
