{
  description = "Teleport remote desktop development environment";

  # 26.05 retains Intel macOS support, which newer nixpkgs has dropped.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  # Builds the Cargo dependencies as their own derivation (keyed on
  # Cargo.lock), so a source change recompiles only this crate.
  # v0.24 is the last release that supports nixpkgs 26.05 (v0.25 needs 26.11).
  inputs.crane.url = "github:ipetkov/crane/v0.24.0";

  outputs =
    {
      self,
      nixpkgs,
      crane,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      environment = pkgs: {
        mesaRuntime = pkgs.replaceVars ./nix/mesa-runtime.sh { mesa = pkgs.mesa; };
        # winit and softbuffer load these at runtime, so the linker cannot
        # infer the full search path from the binary's dependencies.
        launcherLibPath = pkgs.lib.makeLibraryPath [
          pkgs.libxkbcommon
          pkgs.libx11
          pkgs.libxcursor
          pkgs.libxi
          pkgs.libxcb
          pkgs.wayland
        ];
        vaDrivers = pkgs.buildEnv {
          name = "teleport-va-drivers";
          paths = [
            pkgs.mesa
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isx86_64 [
            pkgs.intel-media-driver
            pkgs.intel-vaapi-driver
          ];
          pathsToLink = [ "/lib/dri" ];
        };
        tools = with pkgs; [
          pkg-config
          cmake
          ninja
        ];
        media =
          with pkgs;
          [
            gst_all_1.gstreamer
            gst_all_1.gst-plugins-base
            gst_all_1.gst-plugins-good
            (
              if pkgs.stdenv.hostPlatform.isDarwin then
                import ./nix/gst-applemedia-lowlatency.nix { inherit pkgs; }
              else
                gst_all_1.gst-plugins-bad
            )
            gst_all_1.gst-plugins-ugly
            gst_all_1.gst-libav
            (ffmpeg-headless.override {
              withVpl = stdenv.hostPlatform.isLinux && stdenv.hostPlatform.isx86_64;
            })
            SDL2
            SDL2_ttf
            libfido2
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            (import ./nix/pipewire-hdr.nix { inherit pkgs; })
            pkgs.libei
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.libdrm
            pkgs.libva
            # Header-only: CUDA driver API declarations for zero-copy GL presentation
            # (libcuda itself is loaded at runtime only when present).
            pkgs.nv-codec-headers-12
            pkgs.libx11
            pkgs.libxext
            pkgs.libxdamage
            pkgs.libxtst
            pkgs.wl-clipboard
            pkgs.xclip
            pkgs.pam
          ];
      };
    in
    {
      nixosModules.default = import ./nix/module.nix;
      nixosModules.experimental-kwin-hdr = import ./nix/kwin-hdr-module.nix;
      # Explicit opt-in: building the app never replaces the running compositor.
      overlays.kwin-hdr = _final: prev: {
        kdePackages = prev.kdePackages.overrideScope (
          _kfinal: kprev: {
            kwin = import ./nix/kwin-hdr.nix {
              pkgs = prev // {
                kdePackages = kprev;
              };
            };
          }
        );
      };
      checks = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          applemedia-lowlatency = import ./nix/gst-applemedia-lowlatency-check.nix { inherit pkgs; };
          teleport-tests = self.packages.${system}.default.tests.cargo;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          pipewire-hdr = import ./nix/pipewire-hdr-check.nix { inherit pkgs; };
          # NixOS module options (SDDM autologin, lock, WoL), evaluated only.
          module-eval = import ./nix/module-eval.nix { inherit nixpkgs system; };
          # mode = "system" in a VM: the daemon from boot, polkit, the agent.
          daemon = import ./nix/daemon-test.nix {
            inherit pkgs;
            package = self.packages.${system}.default;
          };
        }
      );
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          deps = environment pkgs;
          craneLib = crane.mkLib pkgs;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./src
              ./tests
              # Not packaging/linux: the relocatable bundle's scripts must
              # not rebuild the application.
              ./packaging/pam
              ./packaging/polkit
              ./packaging/icons
              ./packaging/teleport.desktop
              ./packaging/teleport-open.desktop
              ./packaging/Info.plist
              ./nix/mesa-runtime.sh
            ];
          };
          # Shared by the dependency build and the package, so the package
          # reuses the dependencies' target directory.
          cargoArgs = {
            pname = "teleport";
            # Cargo.toml is the one place the version is set (docs/distribution.md).
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
            inherit src;
            # Git dependencies (moq-net from the fork in Cargo.toml's
            # [patch.crates-io]) are fetched with builtins.fetchGit at the
            # revision Cargo.lock pins, so changing that revision needs no
            # hash here.
            cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.cmake
              pkgs.makeWrapper
            ];
            dontUseCmakeConfigure = true;
            buildInputs = deps.media;
          };
          # Compiled dependencies (release, including dev-dependencies for the
          # tests); rebuilt only when Cargo.lock, Cargo.toml or the toolchain
          # and libraries change. CI caches it (.github/actions/nix).
          # Teleport's own version is left out (0.0.0 in Cargo.toml and
          # Cargo.lock), so a release's version bump reuses them too.
          cargoArtifacts = craneLib.buildDepsOnly (
            cargoArgs
            // {
              version = "0.0.0";
              src = null;
              dummySrc = craneLib.mkDummySrc {
                # Without Cargo.lock, which comes normalised below.
                src = pkgs.lib.fileset.toSource {
                  root = ./.;
                  fileset = pkgs.lib.fileset.unions [
                    ./Cargo.toml
                    ./src
                  ];
                };
                cleanCargoTomlFilter =
                  path:
                  path != [
                    "package"
                    "version"
                  ]
                  && craneLib.filters.cargoTomlDefault path;
                cargoLock = builtins.toFile "Cargo.lock" (
                  builtins.replaceStrings
                    [ "name = \"teleport\"\nversion = \"${cargoArgs.version}\"\n" ]
                    [ "name = \"teleport\"\nversion = \"0.0.0\"\n" ]
                    (builtins.readFile ./Cargo.lock)
                );
              };
              # Only `cargo build` and `cargo test` run here; skip crane's
              # `cargo check` pass, whose metadata nothing reuses.
              cargoCheckCommand = "true";
            }
          );
          # The tests (`cargo test --release` and the PAM helper's), apart
          # from the package so the two build in parallel and the package is
          # ready without waiting for them: `nix flake check`, CI and the
          # release workflow build `checks.<system>.teleport-tests`.
          teleportTests = craneLib.cargoTest (
            cargoArgs
            // {
              inherit cargoArtifacts;
              doInstallCargoArtifacts = false;
              # The UI font the wrapper sets, for the unit tests that draw
              # text (the sandbox has no fonts of its own).
              preBuild = ''
                export TELEPORT_FONT=${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSans.ttf
              ''
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                $CC -O2 -Wall -Wextra -Werror packaging/pam/test-teleport-pam.c -o test-teleport-pam
                ./test-teleport-pam
              '';
            }
          );
          teleport = craneLib.buildPackage (
            cargoArgs
            // {
              inherit cargoArtifacts;
              doCheck = false;
              passthru.tests.cargo = teleportTests;
              postBuild = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                $CC -O2 -Wall -Wextra -Werror packaging/pam/teleport-pam.c -o teleport-pam -lpam
              '';
              postInstall = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                install -Dm755 teleport-pam $out/libexec/teleport-pam
                install -Dm644 packaging/pam/teleport-pam.c $out/share/teleport/teleport-pam.c
                install -Dm644 packaging/pam/teleport.arch $out/share/teleport/teleport.pam.arch
              '';
              postFixup = ''
                ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                  # The relocatable bundle also follows the executable's RPATH.
                  patchelf --add-rpath "${deps.launcherLibPath}" $out/bin/teleport
                ''}
                wrapProgram $out/bin/teleport \
                  ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                    --unset LD_LIBRARY_PATH --unset LD_PRELOAD \
                    --run '. ${deps.mesaRuntime}' \
                    --unset SDL_DYNAMIC_API --unset SDL3_DYNAMIC_API \
                    --set FONTCONFIG_FILE "${import ./nix/fontconfig.nix { inherit pkgs; }}" \
                    --set FONTCONFIG_PATH "${pkgs.fontconfig.out}/etc/fonts" \
                    --set-default LIBVA_DRIVERS_PATH "${deps.vaDrivers}/lib/dri" \
                    ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isx86_64 ''--set-default ONEVPL_PRIORITY_PATH "${pkgs.vpl-gpu-rt}/lib"''} \
                    --run 'export GST_REGISTRY="''${GST_REGISTRY:-''${XDG_CACHE_HOME:-$HOME/.cache}/teleport/${builtins.baseNameOf (toString deps.vaDrivers)}-registry.bin}"' \
                  ''} \
                  --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : "${pkgs.lib.makeSearchPath "lib/gstreamer-1.0" (map pkgs.lib.getLib deps.media)}" \
                  --set TELEPORT_FONT "${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSans.ttf" \
                  --set TELEPORT_LIBFIDO2 "${pkgs.lib.getLib pkgs.libfido2}/lib/libfido2${pkgs.stdenv.hostPlatform.extensions.sharedLibrary}" \
                  ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''--prefix PATH : "${
                    pkgs.lib.makeBinPath [
                      pkgs.wl-clipboard
                      pkgs.xclip
                      # pw-cli: the host's virtual microphone (host --microphone)
                      pkgs.pipewire
                    ]
                  }"''} \
                  --set TELEPORT_PACKAGED 1
              ''
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                install -Dm644 packaging/teleport.desktop $out/share/applications/teleport.desktop
                install -Dm644 packaging/polkit/dev.teleport.policy $out/share/polkit-1/actions/dev.teleport.policy
                substituteInPlace $out/share/applications/teleport.desktop --replace-fail 'Exec=teleport' "Exec=$out/bin/teleport"
                install -Dm644 packaging/teleport-open.desktop $out/share/applications/teleport-open.desktop
                substituteInPlace $out/share/applications/teleport-open.desktop --replace-fail 'Exec=teleport' "Exec=$out/bin/teleport"
                install -Dm644 packaging/icons/dev.teleport.Teleport.svg $out/share/icons/hicolor/scalable/apps/dev.teleport.Teleport.svg
                for size in 16 24 32 48 64 128 256 512; do
                  install -Dm644 packaging/icons/hicolor/''${size}x''${size}/dev.teleport.Teleport.png \
                    $out/share/icons/hicolor/''${size}x''${size}/apps/dev.teleport.Teleport.png
                done
              ''
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
                mkdir -p $out/Applications/Teleport.app/Contents/MacOS
                cp packaging/Info.plist $out/Applications/Teleport.app/Contents/Info.plist
                makeWrapper $out/bin/teleport $out/Applications/Teleport.app/Contents/MacOS/teleport
              '';
              meta.mainProgram = "teleport";
            }
          );
          # Relocatable Linux bundle and its packages (docs/distribution.md).
          # The system-login PAM helper, linked to run on the distribution's
          # glibc and libpam (.deb, .rpm, Arch package; nix/pam-helper.nix).
          pamHelper = import ./nix/pam-helper.nix { inherit pkgs; };
          bundle = import ./nix/bundle.nix {
            inherit pkgs teleport pamHelper;
            inherit (deps) media;
          };
        in
        {
          default = teleport;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          inherit bundle;
          pam-helper = pamHelper;
          relay-image = import ./nix/relay-image.nix { inherit pkgs teleport; };
          web-client = import ./nix/web-client.nix { inherit pkgs; };
          appimage = import ./nix/appimage.nix { inherit pkgs bundle; };
          tarball = import ./nix/tarball.nix { inherit pkgs bundle; };
          deb = import ./nix/linux-packages.nix {
            inherit pkgs bundle;
            format = "deb";
          };
          rpm = import ./nix/linux-packages.nix {
            inherit pkgs bundle;
            format = "rpm";
          };
        }
        # Windows client, cross-compiled with MinGW-w64 (docs/windows.md).
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          teleport-windows = (import ./nix/windows.nix { inherit pkgs; }).zip;
        }
      );
      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          deps = environment pkgs;
        in
        {
          default = pkgs.mkShell {
            packages =
              with pkgs;
              [
                cargo
                rustc
                rustfmt
                clippy
                rust-analyzer
                git
                openssh
                nixfmt
              ]
              ++ deps.tools
              ++ deps.media
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                pkgs.xorg-server
                # tools/check-gpu.sh reads Cargo's test executable path.
                pkgs.jq
                # tests/network.rs: netem link shaping in a user namespace
                pkgs.iproute2
                pkgs.util-linux
              ];

            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            TELEPORT_FONT = "${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSans.ttf";
            TELEPORT_LIBFIDO2 = "${pkgs.lib.getLib pkgs.libfido2}/lib/libfido2${pkgs.stdenv.hostPlatform.extensions.sharedLibrary}";
            shellHook = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              . ${deps.mesaRuntime}
              export LD_LIBRARY_PATH="${deps.launcherLibPath}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
              export LIBVA_DRIVERS_PATH="''${LIBVA_DRIVERS_PATH:-${deps.vaDrivers}/lib/dri}"
              ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isx86_64 ''export ONEVPL_PRIORITY_PATH="''${ONEVPL_PRIORITY_PATH:-${pkgs.vpl-gpu-rt}/lib}"''}
              export GST_REGISTRY="''${GST_REGISTRY:-''${XDG_CACHE_HOME:-$HOME/.cache}/teleport/${builtins.baseNameOf (toString deps.vaDrivers)}-registry.bin}"
            '';
          };
        }
        # `nix develop .#windows`: cargo builds and lints x86_64-pc-windows-gnu.
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          windows =
            let
              windows = import ./nix/windows.nix { inherit pkgs; };
              inherit (windows) w;
            in
            w.mkShell (
              {
                depsBuildBuild = [ pkgs.stdenv.cc ];
                nativeBuildInputs = [
                  w.buildPackages.cargo
                  w.buildPackages.rustc
                  w.buildPackages.clippy
                  pkgs.rustfmt
                  w.buildPackages.pkg-config
                ];
                buildInputs = windows.libraries;
                # Build scripts run on Linux.
                CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER = "${pkgs.stdenv.cc}/bin/cc";
                CC_x86_64_unknown_linux_gnu = "${pkgs.stdenv.cc}/bin/cc";
              }
              // windows.setEnv
            );
        }
      );
    };
}
