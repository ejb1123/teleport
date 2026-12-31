{ pkgs }:
# Windows preview (x86_64-pc-windows-gnu), cross-compiled with MinGW-w64
# (docs/windows.md). No GStreamer: video is the direct FFmpeg path and
# audio is libopus played through SDL. View-only hosting uses H.264.
let
  inherit (pkgs) lib;
  w = pkgs.pkgsCross.mingwW64;
  # Nixpkgs' FFmpeg is marked broken for MinGW; limit the build to the codecs used here:
  # H.264/HEVC/AV1 decoders with D3D11VA, DXVA2 and NVDEC (loaded at run time,
  # like the drivers). Decoder probes use embedded samples.
  ffmpeg = w.stdenv.mkDerivation {
    pname = "ffmpeg-teleport-windows";
    inherit (pkgs.ffmpeg-headless) version src;
    nativeBuildInputs = [
      w.buildPackages.nasm
      w.buildPackages.pkg-config
    ];
    buildInputs = [
      w.nv-codec-headers-12
      w.dav1d
      w.x264
    ];
    depsBuildBuild = [ pkgs.buildPackages.stdenv.cc ];
    configurePlatforms = [ ];
    configureFlags = [
      "--host-cc=${pkgs.buildPackages.stdenv.cc}/bin/cc"
      "--target-os=mingw32"
      "--arch=x86_64"
      "--enable-cross-compile"
      "--cross-prefix=${w.stdenv.cc.targetPrefix}"
      "--pkg-config=${w.stdenv.cc.targetPrefix}pkg-config"
      "--enable-shared"
      "--disable-static"
      "--disable-autodetect"
      "--disable-programs"
      "--disable-doc"
      "--disable-network"
      "--disable-avdevice"
      "--disable-avformat"
      "--disable-avfilter"
      "--disable-swresample"
      "--disable-everything"
      "--enable-libdav1d"
      "--enable-gpl"
      "--enable-libx264"
      "--enable-nvenc"
      "--enable-encoder=libx264,h264_nvenc"
      "--enable-decoder=h264,hevc,av1,libdav1d"
      "--enable-parser=h264,hevc,av1"
      "--enable-w32threads"
      "--enable-d3d11va"
      "--enable-dxva2"
      "--enable-ffnvcodec"
      "--enable-nvdec"
      "--enable-hwaccel=h264_d3d11va,h264_d3d11va2,h264_dxva2,h264_nvdec,hevc_d3d11va,hevc_d3d11va2,hevc_dxva2,hevc_nvdec,av1_d3d11va,av1_d3d11va2,av1_dxva2,av1_nvdec"
    ];
    enableParallelBuilding = true;
    meta.platforms = lib.platforms.windows;
  };
  # Builtin FreeType, no HarfBuzz: Nixpkgs' MinGW HarfBuzz pulls in a broken
  # Python, and the client renders only simple UI text.
  sdl2Ttf = w.stdenv.mkDerivation {
    pname = "SDL2_ttf";
    inherit (pkgs.SDL2_ttf) version src;
    nativeBuildInputs = [ w.buildPackages.pkg-config ];
    buildInputs = [ w.SDL2 ];
    configureFlags = [
      "--enable-freetype-builtin"
      "--disable-harfbuzz"
      "--disable-sdltest"
      "--disable-static"
    ];
    enableParallelBuilding = true;
  };
  # Plain C: MinGW GCC cannot align the stack for spilled AVX2 registers
  # (GCC bug 54412), so libopus' AVX2 paths crash with an aligned store
  # (seen under Wine on an AVX2 CPU). 10 ms packets need no intrinsics.
  opus = w.libopus.override { withIntrinsics = false; };
  # The SDL3 that sdl2-compat (SDL2.dll) loads at run time.
  sdl3 = w.sdl3.override { traySupport = false; };
  libraries = [
    w.SDL2
    sdl2Ttf
    opus
    sdl3
    ffmpeg
  ];
  # Run-time DLLs: the libraries above, their dependencies, and the MinGW
  # runtime (libgcc, mcfgthread).
  dllPaths = libraries ++ [
    w.dav1d
    w.x264
    w.windows.mcfgthreads
  ];
  setEnv = {
    CARGO_BUILD_TARGET = "x86_64-pc-windows-gnu";
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${w.stdenv.cc}/bin/${w.stdenv.cc.targetPrefix}cc";
    CC_x86_64_pc_windows_gnu = "${w.stdenv.cc}/bin/${w.stdenv.cc.targetPrefix}cc";
    AR_x86_64_pc_windows_gnu = "${w.stdenv.cc.bintools}/bin/${w.stdenv.cc.targetPrefix}ar";
    PKG_CONFIG_ALLOW_CROSS = "1";
    # sched.h for aws-lc (rustls' default provider, enabled by dependencies);
    # the MCF-threaded toolchain ships no winpthreads headers of its own.
    CFLAGS_x86_64_pc_windows_gnu = "-I${lib.getDev w.windows.pthreads}/include";
    # Rust's windows-gnu std links winpthreads statically (-l:libpthread.a).
    # MinGW GCC uses MCF threads for TLS in libgcc. Link after the Rust runtime.
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${w.windows.pthreads}/lib -L native=${w.windows.mcfgthreads}/lib -C link-arg=-lmcfgthread";
  };
  version = (lib.importTOML ../Cargo.toml).package.version;
  teleport = w.rustPlatform.buildRustPackage (
    {
      pname = "teleport";
      inherit version;
      src = lib.fileset.toSource {
        root = ../.;
        fileset = lib.fileset.unions [
          ../Cargo.toml
          ../Cargo.lock
          ../build.rs
          ../src
          ../tests
          ../packaging/icons
          ../packaging/windows
        ];
      };
      cargoLock = {
        lockFile = ../Cargo.lock;
        # Git dependencies (the moq-net fork) at the revision Cargo.lock
        # pins, without a hash to update when it changes.
        allowBuiltinFetchGit = true;
      };
      nativeBuildInputs = [ w.buildPackages.pkg-config ];
      buildInputs = libraries;
      # Tests run on Linux; the Wine smoke test is docs/windows.md.
      doCheck = false;
    }
    // removeAttrs setEnv [ "PKG_CONFIG_ALLOW_CROSS" ] # already set by buildRustPackage
  );
  # Take the notices from the exact sources used for the shipped native DLLs.
  notices = pkgs.runCommand "teleport-windows-native-notices" { } ''
    mkdir -p "$out"
    cp ${../LICENSE} "$out/Teleport-MIT.txt"
    cp ${ffmpeg.src}/COPYING.GPLv2 "$out/FFmpeg-GPLv2.txt"
    cp ${ffmpeg.src}/LICENSE.md "$out/FFmpeg-LICENSE.md"
    cp ${w.x264.src}/COPYING "$out/x264.txt"
    cp ${w.dav1d.src}/COPYING "$out/dav1d.txt"
    cp ${w.SDL2.src}/LICENSE.txt "$out/sdl2-compat.txt"
    cp ${sdl3.src}/LICENSE.txt "$out/SDL3.txt"
    mkdir "$out/HIDAPI"
    cp ${sdl3.src}/src/hidapi/LICENSE*.txt "$out/HIDAPI/"
    cp ${pkgs.dejavu_fonts.full-ttf.src}/LICENSE "$out/DejaVu.txt"
    cp ${w.windows.mcfgthreads.src}/LICENSE.TXT "$out/MCF-Gthread.txt"
    cp ${w.windows.mcfgthreads.src}/licenses/*.txt "$out/"
    tar xOf ${sdl2Ttf.src} --wildcards 'SDL2_ttf-*/LICENSE.txt' > "$out/SDL2_ttf.txt"
    tar xOf ${sdl2Ttf.src} --wildcards '*/external/freetype/docs/FTL.TXT' > "$out/FreeType.txt"
    tar xOf ${opus.src} --wildcards 'opus-*/COPYING' > "$out/Opus.txt"
    tar xOf ${w.windows.pthreads.src} --wildcards '*/COPYING.MinGW-w64-runtime/*.txt' '*/COPYING.MinGW-w64/*.txt' '*/winpthreads/COPYING' > "$out/MinGW-w64.txt"
    for notice in "$out"/* "$out"/HIDAPI/*; do test -s "$notice"; done
  '';
  dlls = lib.concatMapStringsSep " " (p: "${lib.getLib p}/bin ${p}/bin ${lib.getDev p}/bin") dllPaths;
in
{
  inherit
    ffmpeg
    sdl2Ttf
    opus
    sdl3
    libraries
    notices
    teleport
    setEnv
    w
    ;
  # teleport.exe, every DLL it loads (found by walking its imports), a font
  # and the docs, zipped.
  zip =
    pkgs.runCommand "teleport-windows-${version}.zip"
      {
        nativeBuildInputs = [
          pkgs.zip
          w.stdenv.cc.bintools.bintools
        ];
        passthru = {
          inherit teleport;
        };
      }
      ''
        root=teleport-${version}-windows-x86_64
        mkdir $root
        install -m755 ${teleport}/bin/teleport.exe $root/teleport.exe
        find_dll() {
          for dir in ${dlls} ${w.stdenv.cc.cc.lib}/${w.stdenv.hostPlatform.config}/lib; do
            if [ -f "$dir/$1" ]; then echo "$dir/$1"; return 0; fi
          done
          return 1
        }
        # Breadth-first over PE imports; system DLLs are not in the store.
        # sdl2-compat loads SDL3 at run time rather than importing it.
        install -m644 ${sdl3.out}/bin/SDL3.dll $root/SDL3.dll
        queue="$root/teleport.exe $root/SDL3.dll"
        while [ -n "$queue" ]; do
          next=""
          for file in $queue; do
            for dll in $(${w.stdenv.cc.targetPrefix}objdump -p "$file" | sed -n 's/^\s*DLL Name: //p'); do
              [ -e "$root/$dll" ] && continue
              if source=$(find_dll "$dll"); then
                install -m644 "$source" "$root/$dll"
                next="$next $root/$dll"
              fi
            done
          done
          queue="$next"
        done
        install -m644 ${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSans.ttf $root/DejaVuSans.ttf
        cp -r ${notices} "$root/licenses"
        install -m644 ${../packaging/windows/README.txt} $root/README.txt
        # Missing non-system dependencies otherwise look like Windows DLLs.
        for required in SDL2.dll SDL2_ttf.dll SDL3.dll libdav1d.dll libx264-*.dll libopus-*.dll avcodec-*.dll avutil-*.dll swscale-*.dll libmcfgthread-*.dll; do
          test -s "$root"/$required || { echo "Missing Windows dependency $required" >&2; exit 1; }
        done
        ${w.stdenv.cc.targetPrefix}strip $root/*.exe $root/*.dll
        mkdir -p $out
        zip -9 -r $out/$root.zip $root
        ls -l $root > $out/contents.txt
      '';
}
