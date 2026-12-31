#![cfg(target_os = "linux")]

use std::{
    io::BufRead,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, ConnectionExt},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn teleport(display: &str) -> Command {
    let binary = std::env::var_os("TELEPORT_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into());
    let mut command = Command::new(binary);
    if std::env::var_os("TELEPORT_TEST_BINARY").is_some() {
        for key in [
            "GST_PLUGIN_PATH",
            "GST_PLUGIN_PATH_1_0",
            "GST_PLUGIN_SYSTEM_PATH",
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "GST_PLUGIN_SCANNER",
            "GST_PLUGIN_SCANNER_1_0",
        ] {
            command.env_remove(key);
        }
    }
    command
        .env("TELEPORT_THEME", "light")
        // Never the machine's own system service.
        .env("TELEPORT_DAEMON_DIR", "/nonexistent/teleport-daemon")
        .env_remove("WAYLAND_DISPLAY")
        .env("SDL_VIDEODRIVER", "x11")
        .env("DISPLAY", display)
        .stdout(Stdio::null());
    command
}

fn desktop_window(
    connection: &RustConnection,
    root: u32,
    process: &mut Process,
    title_fragment: &str,
    old: Option<u32>,
) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut observed = std::collections::BTreeSet::new();
    let name = connection
        .intern_atom(false, b"_NET_WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    loop {
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "native process exited before expected window: {title_fragment}"
        );
        for window in connection
            .query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children
        {
            if old == Some(window) {
                continue;
            }
            for atom in [name, xproto::AtomEnum::WM_NAME.into()] {
                if let Ok(property) = connection
                    .get_property(false, window, atom, xproto::AtomEnum::ANY, 0, 1024)
                    .unwrap()
                    .reply()
                {
                    let title = String::from_utf8_lossy(&property.value);
                    if title.contains(title_fragment) {
                        // Stable titles appear before SDL's first paint (and
                        // before a failed accelerated window is recreated).
                        if title_fragment == "Teleport - Remote Desktop"
                            && !toolbar_visible(connection, window, 1280)
                        {
                            continue;
                        }
                        return window;
                    }
                    if !title.is_empty() {
                        observed.insert(title.into_owned());
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for native window: {title_fragment}; observed titles: {observed:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn click(connection: &RustConnection, root: u32, window: u32, x: i16, y: i16) {
    // Xvfb has no window manager to focus a clicked window. egui needs
    // keyboard focus to paint the active field, including after a restart.
    connection
        .set_input_focus(xproto::InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let position = connection
        .translate_coordinates(window, root, x, y)
        .unwrap()
        .reply()
        .unwrap();
    connection
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            0,
            root,
            position.dst_x,
            position.dst_y,
            0,
        )
        .unwrap()
        .check()
        .unwrap();
    connection
        .xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    connection
        .xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    connection.flush().unwrap();
}

fn wait_exit(process: &mut Process) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            assert!(status.success(), "native UI failed: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "native UI did not close");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn type_ascii(connection: &RustConnection, root: u32, window: u32, text: &str) {
    connection
        .set_input_focus(xproto::InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let setup = connection.setup();
    let mapping = connection
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .unwrap()
        .reply()
        .unwrap();
    let keys: Vec<&[u32]> = mapping
        .keysyms
        .chunks(usize::from(mapping.keysyms_per_keycode))
        .collect();
    let shift = setup.min_keycode
        + keys
            .iter()
            .position(|symbols| symbols[0] == 0xffe1)
            .unwrap() as u8;
    let key_event = |kind, code| {
        connection
            .xtest_fake_input(kind, code, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    };
    for byte in text.bytes() {
        assert!(byte.is_ascii());
        let (index, shifted) = keys
            .iter()
            .enumerate()
            .find_map(|(index, symbols)| {
                symbols
                    .iter()
                    .take(2)
                    .position(|symbol| *symbol == u32::from(byte))
                    .map(|column| (index, column == 1))
            })
            .expect("test character is absent from Xvfb keymap");
        let code = setup.min_keycode + index as u8;
        if shifted {
            key_event(xproto::KEY_PRESS_EVENT, shift);
        }
        key_event(xproto::KEY_PRESS_EVENT, code);
        key_event(xproto::KEY_RELEASE_EVENT, code);
        if shifted {
            key_event(xproto::KEY_RELEASE_EVENT, shift);
        }
        // SDL's text-input events are generated while pumping X events. Pace
        // input like a user, rather than flooding multiple fields in one frame.
        std::thread::sleep(Duration::from_millis(30));
    }
    connection.flush().unwrap();
}

fn rendered_rgb(connection: &RustConnection, window: u32, x: i16, y: i16) -> Option<u32> {
    let Ok(cookie) =
        connection.get_image(xproto::ImageFormat::Z_PIXMAP, window, x, y, 1, 1, u32::MAX)
    else {
        return None;
    };
    let Ok(image) = cookie.reply() else {
        return None;
    };
    let Ok(bytes) = <[u8; 4]>::try_from(image.data.as_slice()) else {
        return None;
    };
    let pixel = if connection.setup().image_byte_order == xproto::ImageOrder::LSB_FIRST {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    };
    Some(pixel & 0xffffff)
}

fn rendered_pixel(connection: &RustConnection, window: u32, x: i16, y: i16, rgb: u32) -> bool {
    rendered_rgb(connection, window, x, y) == Some(rgb)
}

// Sample the connection LED against the launcher palette, away from
// changing video, text, button states, and rounded corners.
fn toolbar_visible(connection: &RustConnection, window: u32, width: i16) -> bool {
    let left = width / 2 - 320;
    matches!(
        (
            rendered_rgb(connection, window, left + 18, 40),
            rendered_rgb(connection, window, left + 60, 20)
        ),
        (Some(0x007e57), Some(0xffffff)) | (Some(0x47d3a2), Some(0x1f2024))
    )
}

fn wait_field_focus(connection: &RustConnection, window: u32, y: i16) {
    wait_blue(connection, window, 24, y, "focused field");
}

fn wait_blue(connection: &RustConnection, window: u32, x: i16, y: i16, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(connection, window, x, y, 0x2463e8) {
        if Instant::now() >= deadline {
            dump_window(connection, window);
        }
        assert!(
            Instant::now() < deadline,
            "launcher never rendered {expected} at ({x}, {y})"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn dump_window(connection: &RustConnection, window: u32) {
    use std::io::Write;
    let geometry = connection.get_geometry(window).unwrap().reply().unwrap();
    let image = connection
        .get_image(
            xproto::ImageFormat::Z_PIXMAP,
            window,
            0,
            0,
            geometry.width,
            geometry.height,
            u32::MAX,
        )
        .unwrap()
        .reply()
        .unwrap();
    let mut file = tempfile::Builder::new()
        .prefix("teleport-ui-failure-")
        .suffix(".ppm")
        .tempfile_in("/tmp")
        .unwrap();
    writeln!(file, "P6\n{} {}\n255", geometry.width, geometry.height).unwrap();
    for bytes in image.data.chunks_exact(4) {
        let pixel = if connection.setup().image_byte_order == xproto::ImageOrder::LSB_FIRST {
            u32::from_le_bytes(bytes.try_into().unwrap())
        } else {
            u32::from_be_bytes(bytes.try_into().unwrap())
        };
        file.write_all(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8])
            .unwrap();
    }
    let (_, path) = file.keep().unwrap();
    eprintln!("UI failure screenshot: {}", path.display());
}

fn add_desktop(connection: &RustConnection, root: u32, window: u32, name: &str, address: &str) {
    click(connection, root, window, 550, 28);
    wait_field_focus(connection, window, 120);
    type_ascii(connection, root, window, name);
    click(connection, root, window, 200, 200);
    wait_field_focus(connection, window, 200);
    type_ascii(connection, root, window, address);
    click(connection, root, window, 200, 262);
}

fn wait_host_approval(connection: &RustConnection, window: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !rendered_pixel(connection, window, 55, 375, 0x2463e8) {
        if Instant::now() >= deadline {
            dump_window(connection, window);
        }
        assert!(
            Instant::now() < deadline,
            "first-contact fingerprint approval did not appear"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn wait_authentication_form(connection: &RustConnection, window: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(rendered_pixel(connection, window, 24, 175, 0x2463e8)
        && rendered_pixel(connection, window, 55, 310, 0x2463e8))
    {
        if Instant::now() >= deadline {
            dump_window(connection, window);
        }
        assert!(
            Instant::now() < deadline,
            "authentication form did not appear"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// A one-session account sign-in must leave no reusable device on either end.
#[test]
#[ignore = "requires Xvfb, TCP/UDP and GStreamer runtime plugins"]
fn native_launcher_unchecked_remember_device_signs_in_once() {
    launcher_authentication(LauncherAuthentication::Once);
}

#[test]
#[ignore = "requires Xvfb, TCP/UDP and GStreamer runtime plugins"]
fn native_launcher_password_login_and_saved_identity_alias() {
    launcher_authentication(LauncherAuthentication::Password);
}

#[test]
#[ignore = "requires Xvfb, TCP/UDP and GStreamer runtime plugins"]
fn native_launcher_quick_support_requires_approval_and_leaves_no_credentials() {
    launcher_authentication(LauncherAuthentication::Support { view_only: false });
}

#[test]
#[ignore = "requires Xvfb, TCP/UDP and GStreamer runtime plugins"]
fn native_launcher_quick_support_respects_view_only() {
    launcher_authentication(LauncherAuthentication::Support { view_only: true });
}

enum LauncherAuthentication {
    Once,
    Password,
    Support { view_only: bool },
}

/// No user SDL flags: a Wayland session with XWayland must have a CPU-only
/// local UI path even when the Nix application cannot load the host GPU stack.
#[test]
#[ignore = "requires Xvfb and GStreamer runtime plugins"]
fn local_windows_start_without_gpu_or_sdl_workarounds() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let (_display, display_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    for (command, title) in [
        ("launcher", "Teleport"),
        ("host-manager", "Teleport Host Settings"),
    ] {
        let mut process = Process(
            teleport(&display_name)
                .arg(command)
                .env("XDG_CONFIG_HOME", temp.path().join("config"))
                .env("XDG_STATE_HOME", temp.path().join("state"))
                .env("WAYLAND_DISPLAY", "wayland-unavailable-test")
                .env_remove("SDL_VIDEODRIVER")
                .env_remove("SDL_VIDEO_DRIVER")
                .env_remove("SDL_RENDER_DRIVER")
                .env_remove("SDL_FRAMEBUFFER_ACCELERATION")
                .env("SDL_OPENGL_LIBRARY", "/nonexistent/libGL.so")
                .env("SDL_VIDEO_EGL_DRIVER", "/nonexistent/libEGL.so")
                .env("SDL_VULKAN_LIBRARY", "/nonexistent/libvulkan.so")
                .spawn()
                .unwrap(),
        );
        let window = desktop_window(&connection, root, &mut process, title, None);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                process.0.try_wait().unwrap().is_none(),
                "UI exited after window creation"
            );
            // Check the shared light theme away from controls.
            if rendered_pixel(&connection, window, 410, 5, 0xffffff) {
                break;
            }
            assert!(Instant::now() < deadline, "UI never painted its background");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn launcher_authentication(mode: LauncherAuthentication) {
    use std::os::unix::fs::PermissionsExt;
    let remember = matches!(mode, LauncherAuthentication::Password);
    let support_mode = matches!(mode, LauncherAuthentication::Support { .. });
    let view_only = matches!(mode, LauncherAuthentication::Support { view_only: true });
    // A pathname Unix socket must fit sockaddr_un even inside a deeply nested
    // Nix development shell's TMPDIR.
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let config = temp.path().join("config");
    let identity = temp.path().join("identity");
    let (_display, display_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let mut host = Process(
        teleport(&display_name)
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--listen",
                &address,
                "--identity-dir",
            ])
            .arg(&identity)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !identity.join("admin.sock").exists() {
        assert!(host.0.try_wait().unwrap().is_none(), "test host exited");
        assert!(Instant::now() < deadline, "host admin socket unavailable");
        std::thread::sleep(Duration::from_millis(30));
    }
    const PASSWORD: &str = "Work test passphrase 2468";
    let admin = |request: serde_json::Value| {
        use std::io::{Read, Write};
        let mut admin =
            std::os::unix::net::UnixStream::connect(identity.join("admin.sock")).unwrap();
        admin
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let request = serde_json::to_vec(&request).unwrap();
        admin
            .write_all(&(request.len() as u32).to_be_bytes())
            .unwrap();
        admin.write_all(&request).unwrap();
        let mut length = [0; 4];
        admin.read_exact(&mut length).unwrap();
        let length = u32::from_be_bytes(length) as usize;
        assert!(length <= 65536);
        let mut response = vec![0; length];
        admin.read_exact(&mut response).unwrap();
        let response: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert!(response["error"].is_null(), "host admin request failed");
        response
    };
    if !support_mode {
        admin(serde_json::json!({"SetPassword": {"username": "work", "password": PASSWORD}}));
    }
    let sessions = || admin(serde_json::json!("Sessions"));
    let code = if support_mode {
        let request = if view_only {
            serde_json::json!({"OpenSupportWith": {"keyboard_mouse": false, "clipboard": false, "audio": false}})
        } else {
            serde_json::json!("OpenSupport")
        };
        admin(request)["code"].as_str().unwrap().to_owned()
    } else {
        String::new()
    };
    let mut launcher = Process(
        teleport(&display_name)
            .arg("launcher")
            .env("XDG_CONFIG_HOME", &config)
            .env("SDL_RENDER_DRIVER", "software")
            .env("SDL_IM_MODULE", "none")
            .env("XMODIFIERS", "@im=none")
            .spawn()
            .unwrap(),
    );
    // WM_NAME appears before SDL has initialized its renderer/text input.
    // Wait for a real UI frame; SDL may replace the early X window.
    let deadline = Instant::now() + Duration::from_secs(15);
    let window = loop {
        let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
        if rendered_pixel(&connection, window, 410, 5, 0xffffff) {
            break window;
        }
        assert!(
            Instant::now() < deadline,
            "launcher did not draw its first frame"
        );
        std::thread::sleep(Duration::from_millis(30));
    };
    add_desktop(&connection, root, window, "Work desktop", &address);
    let index = config.join("teleport/profiles.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !index.exists() {
        assert!(Instant::now() < deadline, "desktop draft was not saved");
        std::thread::sleep(Duration::from_millis(30));
    }
    let draft: serde_json::Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    assert_eq!(draft[0]["name"], "Work desktop");
    assert!(draft[0]["pairing_file"].is_null());
    assert!(draft[0]["fingerprint"].is_null());
    // Drafts survive an actual application restart without requiring auth.
    launcher.0.kill().unwrap();
    launcher.0.wait().unwrap();
    launcher = Process(
        teleport(&display_name)
            .arg("launcher")
            .env("XDG_CONFIG_HOME", &config)
            .env("TMPDIR", temp.path())
            .env("SDL_RENDER_DRIVER", "software")
            .env("SDL_IM_MODULE", "none")
            .env("XMODIFIERS", "@im=none")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // The launcher and the client it starts log to this pipe.
    let (log_sender, log) = std::sync::mpsc::channel::<String>();
    let output = launcher.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(output)
            .lines()
            .map_while(Result::ok)
        {
            println!("{line}");
            let _ = log_sender.send(line);
        }
    });
    let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
    wait_blue(&connection, window, 485, 95, "saved desktop Connect button");
    click(&connection, root, window, 520, 97);
    wait_authentication_form(&connection, window);
    let select_mode = |x| {
        click(&connection, root, window, x, 98);
        wait_blue(&connection, window, x, 86, "selected sign-in mode");
    };
    let sign_in = || {
        if support_mode {
            select_mode(320);
        } else {
            select_mode(110);
            wait_field_focus(&connection, window, 175);
            type_ascii(&connection, root, window, "work");
            click(&connection, root, window, 300, 250);
        }
        wait_field_focus(&connection, window, 250);
        type_ascii(
            &connection,
            root,
            window,
            if support_mode { &code } else { PASSWORD },
        );
        if !support_mode && !remember {
            click(&connection, root, window, 500, 216);
            // Let egui process the checkbox click before moving the pointer
            // to Continue. The password field loses its blue focus border.
            let deadline = Instant::now() + Duration::from_secs(10);
            while rendered_pixel(&connection, window, 24, 250, 0x2463e8) {
                assert!(
                    Instant::now() < deadline,
                    "checkbox click did not take focus"
                );
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        click(&connection, root, window, 220, 315);
    };
    sign_in();
    wait_host_approval(&connection, window);
    // A queued/repeated click at the previous Continue position cannot approve
    // a certificate, even if authentication completes between click edges.
    click(&connection, root, window, 220, 315);
    click(&connection, root, window, 220, 315);
    std::thread::sleep(Duration::from_millis(100));
    let before_approval: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    assert!(before_approval[0]["pairing_file"].is_null());
    assert!(before_approval[0]["fingerprint"].is_null());
    if support_mode {
        let status = sessions();
        assert_eq!(status["sessions"], serde_json::json!([]));
        assert_eq!(status["approvals"], serde_json::json!([]));
        assert_eq!(status["pairing_open"], false);
    }
    if remember {
        // Rejecting first contact never writes a pin or returned credential.
        click(&connection, root, window, 550, 375);
        std::thread::sleep(Duration::from_millis(100));
        let rejected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        assert!(rejected[0]["pairing_file"].is_null());
        assert!(rejected[0]["fingerprint"].is_null());
        // Username is retained, but the password was cleared on cancellation.
        click(&connection, root, window, 300, 250);
        wait_field_focus(&connection, window, 250);
        type_ascii(&connection, root, window, PASSWORD);
        click(&connection, root, window, 220, 315);
        wait_host_approval(&connection, window);
    }
    click(&connection, root, window, 220, 375);
    let deadline = Instant::now() + Duration::from_secs(15);
    let saved_pairing = if support_mode {
        // Approving the host's fingerprint cannot admit a guest by itself.
        let approval = loop {
            let status = sessions();
            assert_eq!(status["sessions"], serde_json::json!([]));
            assert_eq!(status["devices"], serde_json::json!([]));
            let approvals = status["approvals"].as_array().unwrap();
            if !approvals.is_empty() {
                assert_eq!(approvals.len(), 1);
                assert_eq!(approvals[0]["name"], "Quick Support");
                assert_eq!(approvals[0]["support"]["keyboard_mouse"], !view_only);
                break approvals[0]["id"].as_u64().unwrap();
            }
            assert!(Instant::now() < deadline, "no guest approval request");
            std::thread::sleep(Duration::from_millis(30));
        };
        admin(serde_json::json!({"AnswerGuest": {"id": approval, "allow": true}}));
        serde_json::Value::Null
    } else if !remember {
        serde_json::Value::Null
    } else {
        let profiles: serde_json::Value = loop {
            let profiles: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
            if profiles[0]["pairing_file"].is_string() {
                break profiles;
            }
            assert!(
                launcher.0.try_wait().unwrap().is_none(),
                "launcher exited during pairing"
            );
            assert!(
                Instant::now() < deadline,
                "approved host access was not saved"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(profiles[0]["address"], address);
        let saved = profiles[0]["pairing_file"].as_str().unwrap();
        for file in [index.as_path(), std::path::Path::new(saved)] {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let saved_pairing: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
        let status = sessions();
        assert_eq!(saved_pairing["fingerprint"], status["fingerprint"]);
        assert!(!identity.join("pairing.json").exists());
        assert!(!status["devices"].as_array().unwrap().is_empty());
        saved_pairing
    };
    let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
    let desktop = desktop_window(
        &connection,
        root,
        &mut launcher,
        "Teleport - Remote Desktop",
        None,
    );
    assert_ne!(desktop, window);
    // New profiles match the client: the launcher asks for it, and the host
    // answers the negotiation with a configuration.
    let deadline = Instant::now() + Duration::from_secs(15);
    let (mut requested, mut acknowledged) = (false, false);
    while !(requested && acknowledged) {
        let line = log
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("launcher did not start a matching, negotiated session");
        requested |= line.contains(
            "starting session with stream settings --width match --fps match --bitrate auto",
        );
        acknowledged |= line.contains("host acknowledged video configuration");
    }
    let session_tickets = || {
        std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path().join("session.json"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>()
    };
    let check_session_profile = |status: &serde_json::Value| {
        let profiles: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        assert_eq!(profiles[0]["fingerprint"], status["fingerprint"]);
        assert!(profiles[0]["pairing_file"].is_null());
        assert_eq!(status["devices"], serde_json::json!([]));
        assert_eq!(status["approvals"], serde_json::json!([]));
    };
    if !remember {
        let status = sessions();
        check_session_profile(&status);
        let tickets = session_tickets();
        assert_eq!(tickets.len(), 1);
        assert_eq!(
            std::fs::metadata(&tickets[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let active = status["sessions"].as_array().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(
            active[0]["role"],
            if support_mode { "guest" } else { "owner" }
        );
        assert_eq!(active[0]["permissions"]["keyboard_mouse"], !view_only);
        if support_mode {
            assert!(active[0]["device"].as_str().unwrap().starts_with("ticket:"));
            for permission in ["gamepad", "clipboard", "microphone"] {
                assert_eq!(active[0]["permissions"][permission], false);
            }
        } else {
            assert!(active[0]["device"].is_null());
            assert_eq!(active[0]["name"], "Teleport account login");
        }
    }
    // The launcher's disconnect control owns and reaps the streaming child.
    connection
        .configure_window(
            window,
            &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )
        .unwrap()
        .check()
        .unwrap();
    click(&connection, root, window, 520, 97);
    let deadline = Instant::now() + Duration::from_secs(10);
    while connection
        .query_tree(root)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .contains(&desktop)
    {
        assert!(
            Instant::now() < deadline,
            "launcher did not disconnect streaming child"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    if !remember {
        loop {
            let status = sessions();
            if status["sessions"].as_array().unwrap().is_empty() {
                check_session_profile(&status);
                break;
            }
            assert!(Instant::now() < deadline, "session remained connected");
            std::thread::sleep(Duration::from_millis(30));
        }
        // The saved identity pin alone cannot reconnect a session.
        wait_blue(
            &connection,
            window,
            485,
            95,
            "Connect after a one-time session",
        );
        assert!(
            session_tickets().is_empty(),
            "one-time ticket was left on disk"
        );
        click(&connection, root, window, 520, 97);
        wait_authentication_form(&connection, window);
    }
    if remember {
        // The child window can disappear before the launcher reaps it
        // and makes Add desktop available again.
        wait_blue(
            &connection,
            window,
            485,
            95,
            "Connect button after disconnect",
        );
        // An alias requires first-contact approval and its own device credential.
        let alias = format!("127.0.0.1:0{}", address.rsplit(':').next().unwrap());
        add_desktop(&connection, root, window, "Work alias", &alias);
        wait_blue(&connection, window, 485, 177, "alias Connect button");
        click(&connection, root, window, 520, 179);
        wait_authentication_form(&connection, window);
        sign_in();
        wait_host_approval(&connection, window);
        click(&connection, root, window, 220, 375);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let profiles: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
            if profiles.as_array().unwrap().len() == 2 && profiles[1]["pairing_file"].is_string() {
                assert_eq!(profiles[1]["address"], alias);
                let aliased: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(profiles[1]["pairing_file"].as_str().unwrap()).unwrap(),
                )
                .unwrap();
                assert_eq!(aliased["fingerprint"], saved_pairing["fingerprint"]);
                assert_ne!(aliased["token"], saved_pairing["token"]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "approved identity alias was not saved"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        let desktop = desktop_window(
            &connection,
            root,
            &mut launcher,
            "Teleport - Remote Desktop",
            None,
        );
        assert_ne!(desktop, window);
        connection
            .configure_window(
                window,
                &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
            )
            .unwrap()
            .check()
            .unwrap();
        click(&connection, root, window, 520, 179);
    }
}

/// Click actual SDL toolbar controls on an isolated X server. No real desktop input.
#[test]
#[ignore = "requires Xvfb, UDP and GStreamer runtime plugins"]
fn native_toolbar_monitor_reconnect_disconnect_and_launcher() {
    let temp = tempfile::tempdir().unwrap();
    let (_display, display_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let pairing = temp.path().join("pairing.json");
    let mut host = Process(
        teleport(&display_name)
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--listen",
                &address,
                "--pairing-file",
            ])
            .arg(&pairing)
            .spawn()
            .unwrap(),
    );
    wait_files(temp.path(), "host never published pairing", || {
        assert!(host.0.try_wait().unwrap().is_none(), "host exited");
        std::fs::read(&pairing)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    });
    let mut client = Process(
        teleport(&display_name)
            .args(["client", &address, "--software-decoder", "--pairing-file"])
            .arg(&pairing)
            // Force accelerated creation to fail. The connecting UI must
            // ignore this hint; the stream must retry software presentation.
            .env("SDL_RENDER_DRIVER", "opengl")
            .env("TELEPORT_THEME", "dark")
            .env("SDL_OPENGL_LIBRARY", "/nonexistent/libGL.so")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Each "desktop connected" line the client prints (the launcher reads
    // the same lines): a reconnect is observed, not waited for.
    let (connected_sender, connected) = std::sync::mpsc::channel();
    let output = client.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(output)
            .lines()
            .map_while(Result::ok)
        {
            if line.contains("desktop connected") {
                let _ = connected_sender.send(());
            }
        }
    });
    connected
        .recv_timeout(Duration::from_secs(30))
        .expect("first session never connected");
    let first = desktop_window(
        &connection,
        root,
        &mut client,
        "Teleport - Remote Desktop",
        None,
    );
    assert!(rendered_pixel(&connection, first, 380, 20, 0x1f2024));
    // The 640x360 stream should cover the 1280x720 window by default.
    // In 1:1 mode its first physical column must land at x=320, with no
    // rescaling. Probe across the exact left edge, below any notices.
    let wait_actual_pixels = |actual: bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let outside = rendered_rgb(&connection, first, 319, 360);
            let inside = rendered_rgb(&connection, first, 320, 360);
            if outside.is_some_and(|rgb| (rgb == 0x0c0f14) == actual)
                && inside.is_some_and(|rgb| rgb != 0x0c0f14)
            {
                break;
            }
            if Instant::now() >= deadline {
                dump_window(&connection, first);
                panic!("expected 1:1 = {actual}, edge pixels {outside:?} and {inside:?}");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    wait_actual_pixels(false);
    click(&connection, root, first, 494, 40);
    wait_actual_pixels(true);
    click(&connection, root, first, 494, 40);
    wait_actual_pixels(false);
    // A windowed session can hide the bar independently of fullscreen.
    click(&connection, root, first, 932, 40);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(&connection, first, 640, 1, 0x2d69e0) {
        assert!(Instant::now() < deadline, "windowed toolbar did not hide");
        std::thread::sleep(Duration::from_millis(30));
    }
    click(&connection, root, first, 640, 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !toolbar_visible(&connection, first, 1280) {
        assert!(Instant::now() < deadline, "windowed toolbar did not reopen");
        std::thread::sleep(Duration::from_millis(30));
    }
    // Keyboard capture still owns a real X11 grab while enabled.
    connection
        .set_input_focus(xproto::InputFocus::PARENT, first, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    click(&connection, root, first, 702, 40);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(&connection, first, 693, 28, 0x2b2c31) {
        assert!(
            Instant::now() < deadline,
            "keyboard binding did not activate"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    let grab = connection
        .grab_keyboard(
            false,
            first,
            x11rb::CURRENT_TIME,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        grab.status,
        xproto::GrabStatus::ALREADY_GRABBED,
        "client must own an actual X11 keyboard grab"
    );
    click(&connection, root, first, 702, 40);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(&connection, first, 693, 28, 0x373941) {
        assert!(
            Instant::now() < deadline,
            "keyboard binding did not release"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    let grab = connection
        .grab_keyboard(
            false,
            first,
            x11rb::CURRENT_TIME,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(grab.status, xproto::GrabStatus::SUCCESS);
    connection
        .ungrab_keyboard(x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    // Stats: toolbar x 318 + 22/2 in a 640 px bar centred in 1280 (x 320);
    // src/client_toolbar.rs `BUTTONS`.
    click(&connection, root, first, 649, 40);
    let stats_deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(&connection, first, 750, 140, 0x101721) {
        assert!(
            Instant::now() < stats_deadline,
            "stats overlay did not render"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    click(&connection, root, first, 649, 40);
    // Fullscreen fills the local display. Chrome overlays the video and hides
    // after the pointer leaves it; returning to the top reveals local controls.
    let original = connection.get_geometry(first).unwrap().reply().unwrap();
    click(&connection, root, first, 830, 40);
    let deadline = Instant::now() + Duration::from_secs(10);
    let fullscreen_width = loop {
        let geometry = connection.get_geometry(first).unwrap().reply().unwrap();
        if geometry.width == 1600 && geometry.height == 1000 {
            break geometry.width;
        }
        assert!(
            Instant::now() < deadline,
            "fullscreen did not cover the display"
        );
        std::thread::sleep(Duration::from_millis(30));
    };
    let move_pointer = |x, y| {
        let position = connection
            .translate_coordinates(first, root, x, y)
            .unwrap()
            .reply()
            .unwrap();
        connection
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                root,
                position.dst_x,
                position.dst_y,
                0,
            )
            .unwrap()
            .check()
            .unwrap();
        connection.flush().unwrap();
    };
    move_pointer(500, 500);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rendered_pixel(&connection, first, fullscreen_width as i16 / 2, 1, 0x2d69e0) {
        assert!(
            Instant::now() < deadline,
            "fullscreen toolbar did not collapse"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    move_pointer(800, 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !toolbar_visible(&connection, first, fullscreen_width as i16) {
        assert!(Instant::now() < deadline, "top edge did not reveal toolbar");
        std::thread::sleep(Duration::from_millis(30));
    }
    click(
        &connection,
        root,
        first,
        fullscreen_width as i16 / 2 + 190,
        40,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let geometry = connection.get_geometry(first).unwrap().reply().unwrap();
        if geometry.width == original.width && geometry.height == original.height {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fullscreen did not restore window size"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    click(&connection, root, first, 568, 40);
    // Monitor 1 is a grayscale ball; monitor 2 is SMPTE color bars. Validate
    // actual switched video, not a changing window title. The center top bar
    // is green; tolerate codec/color-conversion rounding rather than exact RGB.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let switched = rendered_rgb(&connection, first, 640, 200).is_some_and(|rgb| {
            ((rgb >> 8) & 255) > 128 && ((rgb >> 16) & 255) < 96 && (rgb & 255) < 96
        });
        if switched {
            break;
        }
        assert!(
            client.0.try_wait().unwrap().is_none(),
            "client exited during monitor switch"
        );
        assert!(
            Instant::now() < deadline,
            "monitor switch did not present SMPTE green video"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        desktop_window(
            &connection,
            root,
            &mut client,
            "Teleport - Remote Desktop",
            None
        ),
        first
    );
    connection
        .change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(xproto::EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap()
        .check()
        .unwrap();
    click(&connection, root, first, 868, 40);
    // Reconnecting keeps the session window: the connection card shows in
    // it and the new session takes it over.
    connected
        .recv_timeout(Duration::from_secs(30))
        .expect("reconnect never connected again");
    connection.flush().unwrap();
    while let Some(event) = connection.poll_for_event().unwrap() {
        if let x11rb::protocol::Event::DestroyNotify(event) = event {
            assert_ne!(
                event.window, first,
                "reconnect destroyed the session window"
            );
        }
    }
    assert_eq!(
        desktop_window(
            &connection,
            root,
            &mut client,
            "Teleport - Remote Desktop",
            None,
        ),
        first
    );
    click(&connection, root, first, 900, 40);
    wait_exit(&mut client);

    let mut launcher = Process(
        teleport(&display_name)
            .arg("launcher")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .spawn()
            .unwrap(),
    );
    let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
    let protocols = connection
        .intern_atom(false, b"WM_PROTOCOLS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let delete = connection
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let event = xproto::ClientMessageEvent::new(32, window, protocols, [delete, 0, 0, 0, 0]);
    connection
        .send_event(false, window, xproto::EventMask::NO_EVENT, event)
        .unwrap()
        .check()
        .unwrap();
    wait_exit(&mut launcher);
}

/// Press one key by keysym (e.g. Tab 0xff09, Return 0xff0d).
fn press_keysym(connection: &RustConnection, root: u32, keysym: u32) {
    let setup = connection.setup();
    let mapping = connection
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .unwrap()
        .reply()
        .unwrap();
    let code = setup.min_keycode
        + mapping
            .keysyms
            .chunks(usize::from(mapping.keysyms_per_keycode))
            .position(|symbols| symbols[0] == keysym)
            .expect("keysym is absent from Xvfb keymap") as u8;
    for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
        connection
            .xtest_fake_input(kind, code, 0, root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
    connection.flush().unwrap();
    std::thread::sleep(Duration::from_millis(60));
}

#[track_caller]
fn wait_profiles(
    index: &std::path::Path,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    wait_files(
        index.parent().unwrap(),
        "profiles were not saved as expected",
        || {
            std::fs::read(index)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .filter(|value| ready(value))
        },
    )
}

/// Wait until `check` answers, checking again on every file system event
/// (inotify) in `directory` (watched once it exists) and its parent: every
/// write, rename or removal, not a clock.
fn wait_files<T>(
    directory: &std::path::Path,
    failure: &str,
    mut check: impl FnMut() -> Option<T>,
) -> T {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let events = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    assert!(events >= 0, "inotify unavailable");
    let events = unsafe { OwnedFd::from_raw_fd(events) };
    let watch = |path: &std::path::Path| {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mask = libc::IN_CREATE
            | libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_DELETE
            | libc::IN_ATTRIB;
        // Fails while the directory does not exist yet; tried again after
        // every event.
        unsafe { libc::inotify_add_watch(events.as_raw_fd(), path.as_ptr(), mask) };
    };
    if let Some(parent) = directory.parent() {
        watch(parent);
    }
    // Only for something that never happens: the test fails instead of
    // hanging. Nothing signals "never".
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // Watched before checking, so no change after the check is missed.
        watch(directory);
        if let Some(value) = check() {
            return value;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "{failure}");
        let mut poll = libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut poll, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        let mut buffer = [0u8; 4096];
        while unsafe { libc::read(events.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) }
            > 0
        {}
    }
}

/// Relay settings are edited per desktop with the mouse and the keyboard,
/// saved without the key in profiles.json, and the key kept in a private file.
#[test]
#[ignore = "requires Xvfb"]
fn native_launcher_edits_relay_settings() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let config = temp.path().join("config");
    let (_display, display_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let mut launcher = Process(
        teleport(&display_name)
            .arg("launcher")
            .env("XDG_CONFIG_HOME", &config)
            .env("SDL_RENDER_DRIVER", "software")
            .env("SDL_IM_MODULE", "none")
            .env("XMODIFIERS", "@im=none")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let window = loop {
        let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
        if rendered_pixel(&connection, window, 410, 5, 0xffffff) {
            break window;
        }
        assert!(
            Instant::now() < deadline,
            "launcher did not draw its first frame"
        );
        std::thread::sleep(Duration::from_millis(30));
    };
    add_desktop(&connection, root, window, "Away", "away.example:4443");
    let index = config.join("teleport/profiles.json");
    wait_profiles(&index, |value| value[0]["name"] == "Away");

    // The second item in the row menu opens relay settings.
    let open_relay = || {
        // The profile write can finish before the launcher returns to its
        // home view. Wait for that view before clicking the row menu.
        wait_blue(&connection, window, 485, 95, "saved desktop Connect button");
        click(&connection, root, window, 600, 97);
        std::thread::sleep(Duration::from_millis(200));
        click(&connection, root, window, 510, 170);
    };
    open_relay();
    wait_field_focus(&connection, window, 120);
    type_ascii(&connection, root, window, "moqt://relay.example:4444");
    click(&connection, root, window, 300, 200);
    wait_field_focus(&connection, window, 200);
    let pin = "AB".repeat(32);
    type_ascii(&connection, root, window, &pin);
    click(&connection, root, window, 300, 275);
    wait_field_focus(&connection, window, 275);
    type_ascii(&connection, root, window, "first-relay-key");
    // "Relay only", then save.
    click(&connection, root, window, 525, 340);
    wait_blue(&connection, window, 535, 329, "Relay only route");
    click(&connection, root, window, 220, 410);
    let saved = wait_profiles(&index, |value| !value[0]["relay"].is_null());
    let relay = &saved[0]["relay"];
    assert_eq!(relay["url"], "moqt://relay.example:4444");
    assert_eq!(relay["fingerprint"], "ab".repeat(32));
    assert_eq!(relay["route"], "relay");
    let raw = std::fs::read_to_string(&index).unwrap();
    assert!(!raw.contains("first-relay-key"), "key leaked: {raw}");
    let first_key = std::path::PathBuf::from(relay["key_file"].as_str().unwrap());
    assert!(first_key.starts_with(config.join("teleport")));
    assert_eq!(
        std::fs::read_to_string(&first_key).unwrap(),
        "first-relay-key"
    );
    assert_eq!(
        std::fs::metadata(&first_key).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Keyboard editing: reopen, Tab twice to the key, type, Enter saves.
    open_relay();
    wait_field_focus(&connection, window, 120);
    press_keysym(&connection, root, 0xff09);
    wait_field_focus(&connection, window, 200);
    press_keysym(&connection, root, 0xff09);
    wait_field_focus(&connection, window, 275);
    type_ascii(&connection, root, window, "second-relay-key");
    press_keysym(&connection, root, 0xff0d);
    // The launcher saves the profile, then removes the replaced key: wait
    // for both.
    let saved = wait_profiles(&index, |value| {
        value[0]["relay"]["key_file"].as_str() != first_key.to_str() && !first_key.exists()
    });
    let relay = &saved[0]["relay"];
    assert_eq!(relay["url"], "moqt://relay.example:4444");
    assert_eq!(relay["route"], "relay");
    let second_key = std::path::PathBuf::from(relay["key_file"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(&second_key).unwrap(),
        "second-relay-key"
    );
    assert!(!first_key.exists(), "replaced key file was left behind");

    // Clearing the URL removes the relay and its key.
    open_relay();
    wait_field_focus(&connection, window, 120);
    for _ in 0.."moqt://relay.example:4444".len() {
        press_keysym(&connection, root, 0xff08);
    }
    click(&connection, root, window, 220, 410);
    // As above: the key goes after the profile is saved.
    wait_profiles(&index, |value| {
        value[0].get("relay").is_none() && !second_key.exists()
    });
    drop(launcher);
}

fn private_file(path: &std::path::Path, contents: &[u8]) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(contents)
        .unwrap();
}

/// A saved desktop with relay settings shows the host's signed presence:
/// online while the host is on the relay, offline once it stops.
#[test]
#[ignore = "requires Xvfb, local UDP sockets and GStreamer runtime plugins"]
fn native_launcher_shows_relay_presence() {
    use std::os::unix::fs::PermissionsExt;
    const KEY: &str = "ui-presence-relay-key";
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let config = temp.path().join("config/teleport");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let identity = temp.path().join("identity");
    let (_display, display_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let free_udp = || {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().to_string()
    };
    let relay_address = free_udp();
    let mut relay = Process(
        teleport(&display_name)
            .args(["relay", "--listen", &relay_address, "--key", KEY])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = std::io::BufReader::new(relay.0.stdout.take().unwrap()).lines();
    let relay_fingerprint = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("RELAY FINGERPRINT ").map(str::to_owned))
        .expect("relay did not print its fingerprint");
    std::thread::spawn(move || for _ in lines.map_while(Result::ok) {});
    let relay_url = format!("moqt://{relay_address}");
    let log = temp.path().join("host.log");
    let mut host = Process(
        teleport(&display_name)
            .args(["host", "--source", "test", "--encoder", "software"])
            .args(["--listen", &free_udp(), "--width", "640"])
            .arg("--export-legacy-pairing")
            .arg("--identity-dir")
            .arg(&identity)
            .args([
                "--relay",
                &relay_url,
                "--relay-fingerprint",
                &relay_fingerprint,
            ])
            .args(["--relay-key", KEY])
            .stdout(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("connected to relay")
    {
        assert!(Instant::now() < deadline, "host did not connect to relay");
        std::thread::sleep(Duration::from_millis(50));
    }
    let pairing = std::fs::read(identity.join("pairing.json")).unwrap();
    let fingerprint = serde_json::from_slice::<serde_json::Value>(&pairing).unwrap()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    private_file(&config.join("pairing-ui.json"), &pairing);
    private_file(&config.join("relay-key-ui"), KEY.as_bytes());
    private_file(
        &config.join("profiles.json"),
        &serde_json::to_vec(&serde_json::json!([{
            "name": "Away desktop",
            // Unreachable directly: presence comes only through the relay.
            "address": "127.0.0.1:9",
            "pairing_file": config.join("pairing-ui.json"),
            "fingerprint": fingerprint,
            "relay": {
                "url": relay_url,
                "fingerprint": relay_fingerprint,
                "key_file": config.join("relay-key-ui"),
                "route": "auto",
            },
        }]))
        .unwrap(),
    );
    let mut launcher = Process(
        teleport(&display_name)
            .arg("launcher")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("SDL_RENDER_DRIVER", "software")
            .spawn()
            .unwrap(),
    );
    let window = desktop_window(&connection, root, &mut launcher, "Teleport", None);
    // The presence dot of the first saved desktop.
    let wait_dot = |rgb: u32, what: &str, limit: Duration| {
        let deadline = Instant::now() + limit;
        while !rendered_pixel(&connection, window, 379, 97, rgb) {
            if Instant::now() >= deadline {
                dump_window(&connection, window);
            }
            assert!(Instant::now() < deadline, "launcher never showed {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_dot(0x20b170, "the desktop online", Duration::from_secs(20));
    host.0.kill().unwrap();
    host.0.wait().unwrap();
    wait_dot(0x8d8d8d, "the desktop offline", Duration::from_secs(40));
    drop(launcher);
}

/// Windowed render loop timing (H9): decoder-ready → present latency and the
/// loop's own CPU while video streams (60 FPS, or `TELEPORT_TEST_FPS`).
/// Prints the client's summary so runs can be compared; only asserts that
/// frames were presented.
#[test]
#[ignore = "requires Xvfb, UDP and GStreamer runtime plugins; prints timings"]
fn windowed_presentation_latency() {
    let temp = tempfile::tempdir().unwrap();
    let (_display, display_name) = xvfb("1600x1000x24");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let pairing = temp.path().join("pairing.json");
    let fps = std::env::var("TELEPORT_TEST_FPS").unwrap_or_else(|_| "60".into());
    let frames = (fps.parse::<u32>().unwrap() * 10).to_string();
    let mut host = Process(
        teleport(&display_name)
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "1280",
                "--fps",
                &fps,
                "--listen",
                &address,
                "--pairing-file",
            ])
            .arg(&pairing)
            .spawn()
            .unwrap(),
    );
    wait_files(temp.path(), "host never published pairing", || {
        assert!(host.0.try_wait().unwrap().is_none(), "host exited");
        std::fs::read(&pairing)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    });
    let output = teleport(&display_name)
        .args([
            "client",
            &address,
            "--software-decoder",
            "--exit-after-frames",
            &frames,
            // G4: `smooth` to time the jitter buffer windowed.
            "--pacing",
            &std::env::var("TELEPORT_TEST_PACING").unwrap_or_else(|_| "latency".into()),
            "--pairing-file",
        ])
        .arg(&pairing)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    // The error a failed client prints goes to stderr: keep it in the log.
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = log
        .lines()
        .find(|line| line.contains("video presentation summary"))
        .unwrap_or_else(|| panic!("no presentation summary ({}):\n{log}", output.status));
    println!("{summary}");
    assert!(output.status.success(), "client failed:\n{log}");
    assert!(!summary.contains(" frames=0 "), "no frames presented");
    // G3: capture→present from host stamps and the clock estimate.
    let end_to_end = log
        .lines()
        .find(|line| line.contains("end-to-end latency summary"))
        .unwrap_or_else(|| panic!("no end-to-end summary:\n{log}"));
    println!("{end_to_end}");
    if let Some(pacing) = log
        .lines()
        .find(|line| line.contains("frame pacing summary"))
    {
        println!("{pacing}");
    }
    drop(host);
}

/// An Xvfb server for one test, stopped with SIGTERM so it removes its
/// lock file and socket (SIGKILL leaves both behind).
struct Xvfb(Child);
impl Drop for Xvfb {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

/// Start an Xvfb server; returns it and its display name, once it accepts
/// connections (`-displayfd`).
///
/// Each server gets a display number no other server of this test run has
/// had, chosen here rather than by Xvfb. Left to pick (`-displayfd` alone),
/// a starting server could take the number of one still shutting down, or
/// take over a stale lock another was taking over too; the loser's cleanup
/// then removed the winner's lock and socket, and later clients of the
/// live server failed ("x11 not available", "XIO: fatal IO error 11").
fn xvfb(size: &str) -> (Xvfb, String) {
    start_xvfb(&XVFB_DISPLAYS, size)
}

/// Display numbers for this binary's servers (tests/smoke.rs uses 300…).
static XVFB_DISPLAYS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(200);

fn start_xvfb(next: &std::sync::atomic::AtomicU32, size: &str) -> (Xvfb, String) {
    // Never a number with a lock file: a live server's, or a stale one
    // (SIGKILL) that taking over would race.
    let number = loop {
        let number = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !std::path::Path::new(&format!("/tmp/.X{number}-lock")).exists()
            && !std::path::Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
        {
            break number;
        }
    };
    let name = format!(":{number}");
    let mut display = Xvfb(
        Command::new("Xvfb")
            .arg(&name)
            .args(["-displayfd", "1", "-screen", "0", size, "-nolisten", "tcp"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Written once it accepts connections; nothing if it fails to start.
    let mut ready = String::new();
    std::io::BufReader::new(display.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(
        ready.trim(),
        number.to_string(),
        "Xvfb did not start on {name}"
    );
    (display, name)
}

/// Whether some client holds the pointer grab on this display (SDL's
/// relative mode grabs it).
fn pointer_grabbed(connection: &RustConnection, root: u32) -> bool {
    let reply = connection
        .grab_pointer(
            false,
            root,
            xproto::EventMask::NO_EVENT,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    if reply.status == xproto::GrabStatus::SUCCESS {
        connection
            .ungrab_pointer(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        return false;
    }
    reply.status == xproto::GrabStatus::ALREADY_GRABBED
}

/// G11b: a host app hiding its pointer locks the client's mouse (SDL
/// relative mode), and showing it again releases it. The host is an X11
/// host on one Xvfb (its own window sets a blank cursor, as games do), the
/// windowed client on another.
#[test]
#[ignore = "requires Xvfb, UDP and GStreamer runtime plugins"]
fn hidden_host_pointer_locks_the_client_mouse() {
    let temp = tempfile::tempdir().unwrap();
    let (_host_display, host_name) = xvfb("800x600x24");
    let (host_x, host_screen) = x11rb::connect(Some(&host_name)).unwrap();
    let host_root = host_x.setup().roots[host_screen].root;
    let game = host_x.generate_id().unwrap();
    host_x
        .create_window(
            0,
            game,
            host_root,
            0,
            0,
            800,
            600,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
    host_x.map_window(game).unwrap().check().unwrap();
    host_x
        .warp_pointer(x11rb::NONE, host_root, 0, 0, 0, 0, 400, 300)
        .unwrap()
        .check()
        .unwrap();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let pairing = temp.path().join("pairing.json");
    let mut host = Process(
        teleport(&host_name)
            .env("XDG_SESSION_TYPE", "x11")
            .args([
                "host",
                "--source",
                "x11",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--listen",
                &address,
                "--pairing-file",
            ])
            .arg(&pairing)
            .spawn()
            .unwrap(),
    );
    wait_files(temp.path(), "host never published pairing", || {
        assert!(host.0.try_wait().unwrap().is_none(), "host exited");
        std::fs::read(&pairing)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    });
    let (_client_display, client_name) = xvfb("1600x1000x24");
    let (connection, screen) = x11rb::connect(Some(&client_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    let mut client = Process(
        teleport(&client_name)
            .args(["client", &address, "--software-decoder", "--pairing-file"])
            .arg(&pairing)
            .spawn()
            .unwrap(),
    );
    let window = desktop_window(
        &connection,
        root,
        &mut client,
        "Teleport - Remote Desktop",
        None,
    );
    connection
        .set_input_focus(xproto::InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let geometry = connection.get_geometry(window).unwrap().reply().unwrap();
    let over_video = |connection: &RustConnection| {
        let position = connection
            .translate_coordinates(
                window,
                root,
                geometry.width as i16 / 2,
                geometry.height as i16 / 2 + 40,
            )
            .unwrap()
            .reply()
            .unwrap();
        connection
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                root,
                position.dst_x,
                position.dst_y,
                0,
            )
            .unwrap()
            .check()
            .unwrap();
    };
    over_video(&connection);
    // Visible host pointer: no lock.
    std::thread::sleep(Duration::from_secs(3));
    assert!(!pointer_grabbed(&connection, root), "locked too early");

    // The "game" hides its pointer.
    let pixmap = host_x.generate_id().unwrap();
    host_x
        .create_pixmap(1, pixmap, host_root, 1, 1)
        .unwrap()
        .check()
        .unwrap();
    let gc = host_x.generate_id().unwrap();
    host_x
        .create_gc(gc, pixmap, &xproto::CreateGCAux::new().foreground(0))
        .unwrap()
        .check()
        .unwrap();
    host_x
        .poly_fill_rectangle(
            pixmap,
            gc,
            &[xproto::Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
    let blank = host_x.generate_id().unwrap();
    host_x
        .create_cursor(blank, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    host_x
        .change_window_attributes(
            game,
            &xproto::ChangeWindowAttributesAux::new().cursor(blank),
        )
        .unwrap()
        .check()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !pointer_grabbed(&connection, root) {
        assert!(client.0.try_wait().unwrap().is_none(), "client exited");
        assert!(
            Instant::now() < deadline,
            "client did not lock the mouse for a hidden host pointer"
        );
        over_video(&connection);
        std::thread::sleep(Duration::from_millis(100));
    }

    // A menu shows the pointer again: released.
    let font = host_x.generate_id().unwrap();
    host_x.open_font(font, b"cursor").unwrap().check().unwrap();
    let arrow = host_x.generate_id().unwrap();
    host_x
        .create_glyph_cursor(arrow, font, font, 68, 69, 0, 0, 0, 0xffff, 0xffff, 0xffff)
        .unwrap()
        .check()
        .unwrap();
    host_x
        .change_window_attributes(
            game,
            &xproto::ChangeWindowAttributesAux::new().cursor(arrow),
        )
        .unwrap()
        .check()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while pointer_grabbed(&connection, root) {
        assert!(
            Instant::now() < deadline,
            "client kept the mouse locked after the host pointer returned"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether `rgb` appears anywhere in the window's current contents.
fn window_shows(connection: &RustConnection, window: u32, rgb: u32) -> bool {
    let geometry = connection.get_geometry(window).unwrap().reply().unwrap();
    let Ok(image) = connection
        .get_image(
            xproto::ImageFormat::Z_PIXMAP,
            window,
            0,
            0,
            geometry.width,
            geometry.height,
            u32::MAX,
        )
        .unwrap()
        .reply()
    else {
        return false;
    };
    let little = connection.setup().image_byte_order == xproto::ImageOrder::LSB_FIRST;
    image.data.chunks_exact(4).any(|bytes| {
        let bytes = <[u8; 4]>::try_from(bytes).unwrap();
        let pixel = if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        };
        pixel & 0xffffff == rgb
    })
}

/// G22: with F8 open the graph is drawn, and the software-encoding test
/// host raises an on-screen warning, unless `--no-warnings`.
#[test]
#[ignore = "requires Xvfb, UDP and GStreamer runtime plugins"]
fn stats_graph_and_warnings_are_drawn() {
    // Graph background and warning box fill (src/client.rs).
    const GRAPH: u32 = 0x1c2634;
    const WARNING: u32 = 0x301a12;
    let temp = tempfile::tempdir().unwrap();
    let (_display, display_name) = xvfb("1600x1000x24");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let pairing = temp.path().join("pairing.json");
    let mut host = Process(
        teleport(&display_name)
            .args([
                "host",
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "640",
                "--fps",
                "30",
                "--listen",
                &address,
                "--pairing-file",
            ])
            .arg(&pairing)
            .spawn()
            .unwrap(),
    );
    wait_files(temp.path(), "host never published pairing", || {
        assert!(host.0.try_wait().unwrap().is_none(), "host exited");
        std::fs::read(&pairing)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    });
    let (connection, screen) = x11rb::connect(Some(&display_name)).unwrap();
    let root = connection.setup().roots[screen].root;
    for warnings in [true, false] {
        let mut client = Process(
            teleport(&display_name)
                .args(["client", &address, "--software-decoder", "--stats"])
                .args((!warnings).then_some("--no-warnings"))
                .arg("--pairing-file")
                .arg(&pairing)
                .spawn()
                .unwrap(),
        );
        let window = desktop_window(
            &connection,
            root,
            &mut client,
            "Teleport - Remote Desktop",
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while !window_shows(&connection, window, GRAPH) {
            assert!(Instant::now() < deadline, "F8 graph never drawn");
            std::thread::sleep(Duration::from_millis(200));
        }
        // The warning comes with the host's first telemetry (about a second).
        let mut seen = false;
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && !seen {
            seen = window_shows(&connection, window, WARNING);
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(seen, warnings, "warning shown: {seen}, enabled: {warnings}");
        drop(client);
        std::thread::sleep(Duration::from_millis(500));
    }
}
