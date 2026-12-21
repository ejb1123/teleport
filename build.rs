fn main() {
    println!("cargo:rerun-if-changed=src/ffmpeg_codec.c");
    for file in [
        "src/cuda_gl.c",
        "src/vaapi_egl.c",
        "src/gl_nv12.c",
        "src/gl_nv12.h",
        "src/dmabuf_encode.c",
        "src/dmabuf_encode.h",
        "src/kms_grab.c",
        "src/kms_grab.h",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let mut build = cc::Build::new();
    if windows {
        println!("cargo:rerun-if-changed=src/windows_present.c");
        build.file("src/windows_present.c");
        println!("cargo:rerun-if-changed=src/windows_capture.c");
        build.file("src/windows_capture.c");
        println!("cargo:rerun-if-changed=src/windows_loopback.c");
        let opus = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("opus")
            .expect("libopus is required on Windows");
        build
            .file("src/windows_loopback.c")
            .includes(opus.include_paths);
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=gdi32");
        println!("cargo:rustc-link-lib=user32");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/mac_loopback.m");
        let app = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("gstreamer-app-1.0")
            .expect("GStreamer app headers are required on macOS");
        cc::Build::new()
            .file("src/mac_loopback.m")
            .includes(app.include_paths)
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("teleport_system_audio");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        // ScreenCaptureKit audio is optional, available since macOS 13.
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
    build
        .file("src/ffmpeg_codec.c")
        .opt_level(2)
        .flag_if_supported("-std=c11");
    for library in ["libavcodec", "libavutil", "libswscale"] {
        let library = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(library)
            .expect("FFmpeg development libraries are required");
        build.includes(library.include_paths);
    }
    // Linux: zero-copy presentation of CUDA- and VA-API-decoded frames in
    // OpenGL, and zero-copy DMA-BUF capture into NVENC / VA-API encoders.
    // libcuda, libEGL and GL are resolved at runtime; libva is FFmpeg's own
    // VA-API dependency.
    if linux {
        let headers = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("ffnvcodec")
            .expect("nv-codec-headers (ffnvcodec) are required on Linux");
        let va = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("libva")
            .expect("libva is required on Linux");
        let drm = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("libdrm")
            .expect("libdrm is required on Linux");
        build
            .files([
                "src/gl_nv12.c",
                "src/cuda_gl.c",
                "src/vaapi_egl.c",
                "src/dmabuf_encode.c",
                "src/kms_grab.c",
            ])
            .includes(headers.include_paths)
            .includes(va.include_paths)
            .includes(drm.include_paths);
        println!("cargo:rustc-link-lib=dl");
    }
    build
        .warnings(true)
        .warnings_into_errors(true)
        .compile("teleport_ffmpeg");
    // The shim must precede its dynamic dependencies with --as-needed linkers.
    for library in ["libavcodec", "libavutil", "libswscale"] {
        pkg_config::Config::new()
            .probe(library)
            .expect("FFmpeg library disappeared");
    }
    // Windows: libopus for audio, which GStreamer decodes elsewhere.
    if windows {
        pkg_config::Config::new()
            .probe("opus")
            .expect("libopus is required on Windows");
    }
    if linux {
        // libva for the shim; libdrm for KMS capture; GStreamer's DMA-BUF
        // memory accessors for capture.
        for library in ["libva", "libdrm", "gstreamer-allocators-1.0"] {
            pkg_config::Config::new()
                .probe(library)
                .unwrap_or_else(|error| panic!("{library} is required on Linux: {error}"));
        }
    }
}
