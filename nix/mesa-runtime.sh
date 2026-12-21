# Shared by the Nix development shell and the package wrapper. The wrapper
# clears foreign library overrides first. Relocatable bundles use AppRun.
# Keep Mesa and its DRI modules on the same glibc as Teleport. The NixOS
# system Mesa can require newer symbols, which silently hides that EGL GPU.
# Outside NixOS leave proprietary NVIDIA installations to their own loader.
if [ -d /run/opengl-driver/lib ] || [ ! -d /sys/module/nvidia ]; then
    export LD_LIBRARY_PATH="@mesa@/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    if [ -z "${LIBGL_DRIVERS_PATH+x}" ]; then
        export LIBGL_DRIVERS_PATH="@mesa@/lib/dri"
    fi
    if [ -z "${__EGL_VENDOR_LIBRARY_FILENAMES+x}" ] && [ -z "${__EGL_VENDOR_LIBRARY_DIRS+x}" ]; then
        # GLVND manifests contain absolute paths. Keep other system vendors
        # (especially NVIDIA, whose userspace must match the kernel module).
        teleport_egl_vendors=
        for teleport_vendor in /run/opengl-driver/share/glvnd/egl_vendor.d/*.json; do
            [ -f "$teleport_vendor" ] || continue
            case "$teleport_vendor" in
                *mesa.json) continue ;;
            esac
            teleport_egl_vendors="$teleport_egl_vendors$teleport_vendor:"
        done
        export __EGL_VENDOR_LIBRARY_FILENAMES="${teleport_egl_vendors}@mesa@/share/glvnd/egl_vendor.d/50_mesa.json"
        unset teleport_egl_vendors teleport_vendor
    fi
fi
