#![cfg(target_os = "linux")]
use std::{
    io::{BufRead, Write},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, ConnectionExt},
        xtest::ConnectionExt as _,
    },
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[track_caller]
fn until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !predicate() {
        assert!(Instant::now() < deadline, "host manager test timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
}
#[test]
#[ignore = "requires Xvfb and GStreamer runtime plugins"]
fn host_settings_configure_account_support_devices_and_mfa() {
    let binary = std::env::var_os("TELEPORT_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_teleport").into());
    let mut screen = Process(
        Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1280x900x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut number = String::new();
    std::io::BufReader::new(screen.0.stdout.take().unwrap())
        .read_line(&mut number)
        .unwrap();
    let display = format!(":{}", number.trim());
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let directory = home.path().join(".local/state/teleport/host");
    let reservation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap().to_string();
    drop(reservation);
    let mut host = Process(
        Command::new(&binary)
            .args([
                "host",
                "--listen",
                &address,
                "--source",
                "test",
                "--encoder",
                "software",
                "--width",
                "320",
                "--fps",
                "30",
                "--clipboard",
                "--identity-dir",
            ])
            .arg(&directory)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until(|| {
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "synthetic host exited"
        );
        directory.join("admin.sock").exists()
    });
    let mut manager = Process(
        Command::new(std::fs::canonicalize(&binary).unwrap())
            .arg("host-manager")
            .current_dir(home.path())
            .env("TELEPORT_THEME", "light")
            // Never the machine's own system service.
            .env("TELEPORT_DAEMON_DIR", home.path().join("no-daemon"))
            .env("HOME", home.path())
            .env("DISPLAY", &display)
            .env("SDL_VIDEODRIVER", "x11")
            .env_remove("WAYLAND_DISPLAY")
            .spawn()
            .unwrap(),
    );
    let (connection, screen_number) = x11rb::connect(Some(&display)).unwrap();
    let root = connection.setup().roots[screen_number].root;
    let mut window = 0;
    until(|| {
        assert!(
            manager.0.try_wait().unwrap().is_none(),
            "host manager exited"
        );
        for candidate in connection
            .query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children
        {
            if let Ok(property) = connection
                .get_property(
                    false,
                    candidate,
                    xproto::AtomEnum::WM_NAME,
                    xproto::AtomEnum::ANY,
                    0,
                    1024,
                )
                .unwrap()
                .reply()
                && String::from_utf8_lossy(&property.value).contains("Teleport Host Settings")
                && painted_background(&connection, candidate)
            {
                window = candidate;
                return true;
            }
        }
        false
    });
    let mut click = |x, y| {
        until(|| {
            assert!(
                manager.0.try_wait().unwrap().is_none(),
                "host manager exited before click at {x},{y}"
            );
            painted_pixel(&connection, window, 5, 600, SIDEBAR)
        });
        let position = connection
            .translate_coordinates(window, root, x, y)
            .unwrap()
            .reply()
            .unwrap();
        for (kind, detail, px, py) in [
            (
                xproto::MOTION_NOTIFY_EVENT,
                0,
                position.dst_x,
                position.dst_y,
            ),
            (xproto::BUTTON_PRESS_EVENT, 1, 0, 0),
            (xproto::BUTTON_RELEASE_EVENT, 1, 0, 0),
        ] {
            connection
                .xtest_fake_input(kind, detail, 0, root, px, py, 0)
                .unwrap()
                .check()
                .unwrap();
        }
        connection.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
    };
    let setup = connection.setup();
    let mapping = connection
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .unwrap()
        .reply()
        .unwrap();
    let key = |symbol: u32| {
        let index = mapping
            .keysyms
            .chunks(usize::from(mapping.keysyms_per_keycode))
            .position(|symbols| symbols[0] == symbol)
            .expect("test key missing");
        for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
            connection
                .xtest_fake_input(kind, setup.min_keycode + index as u8, 0, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        }
        connection.flush().unwrap();
        std::thread::sleep(Duration::from_millis(30));
    };
    connection
        .set_input_focus(xproto::InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    // Settings opens at Host → Account. Coordinates are in the 880×640
    // Settings window: sidebar on the left, the section to its right.
    let section = |click: &mut dyn FnMut(i16, i16), y: i16| {
        click(100, y);
        until(|| painted_pixel(&connection, window, 15, y, SELECTED));
    };
    until(|| painted_pixel(&connection, window, 15, ACCOUNT, SELECTED));
    click(500, 244);
    for byte in b"testuser" {
        key(u32::from(*byte));
    }
    click(380, 312);
    for byte in b"publictestpassword123" {
        key(u32::from(*byte));
    }
    click(700, 312);
    for byte in b"publictestpassword123" {
        key(u32::from(*byte));
    }
    click(300, 363);
    let status = || {
        let output = Command::new(&binary)
            .args(["host-admin", "--identity-dir"])
            .arg(&directory)
            .arg("status")
            .output()
            .unwrap();
        assert!(output.status.success(), "local admin status failed");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    until(|| status()["username"] == "testuser");
    // Exercise revocation with an actual device enrolled by the isolated host.
    // The login prompt reads from a terminal. Keep the test password off argv.
    let mut login = Process(
        Command::new("script")
            .args(["-qe", "-E", "never", "-c"])
            .arg(r#"exec "$TELEPORT_BIN" login "$ADDRESS" --username testuser"#)
            .arg("/dev/null")
            .env("TELEPORT_BIN", &binary)
            .env("ADDRESS", &address)
            .env("XDG_CONFIG_HOME", home.path().join("client"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    writeln!(login.0.stdin.take().unwrap(), "publictestpassword123").unwrap();
    until(|| {
        login.0.try_wait().unwrap().is_some_and(|s| {
            assert!(s.success(), "account sign-in failed");
            true
        })
    });
    until(|| status()["devices"].as_array().unwrap().len() == 1);
    section(&mut click, DEVICES);
    // Select the device row, then revoke (two clicks: confirmation).
    until(|| !painted_pixel(&connection, window, 560, 233, SELECTED));
    // The window polls the host: the row may appear a moment after the
    // device does, so click until it is there to take the click.
    until(|| {
        click(300, 233);
        painted_pixel(&connection, window, 560, 233, SELECTED)
    });
    // With one device, the buttons sit right under its row.
    click(300, 290);
    assert_eq!(
        status()["devices"].as_array().unwrap().len(),
        1,
        "revocation requires confirmation"
    );
    click(300, 290);
    until(|| status()["devices"].as_array().unwrap().is_empty());
    assert_eq!(status()["username"], "testuser");
    section(&mut click, SECURITY);
    click(300, 435); // Missing key file must never turn on MFA.
    assert_eq!(status()["u2f_required"], false);
    // Exercise the public credential import and the local recovery control.
    // Hardware touch is covered by security_key tests, not this UI fixture.
    let fingerprint = status()["fingerprint"].as_str().unwrap().to_owned();
    let rng = ring::rand::SystemRandom::new();
    let algorithm = &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING;
    let document = ring::signature::EcdsaKeyPair::generate_pkcs8(algorithm, &rng).unwrap();
    let pair =
        ring::signature::EcdsaKeyPair::from_pkcs8(algorithm, document.as_ref(), &rng).unwrap();
    let public_key = &ring::signature::KeyPair::public_key(&pair).as_ref()[1..];
    let public = serde_json::json!({
        "version": 2, "mode": "U2f", "fingerprint": fingerprint,
        "rp": format!("f-{}.{}.teleport.invalid", &fingerprint[..32], &fingerprint[32..]),
        "algorithm": -7, "uv_required": false, "id": [7,9,11], "public_key": public_key
    });
    std::fs::write(
        home.path().join("key.json"),
        serde_json::to_vec(&public).unwrap(),
    )
    .unwrap();
    click(500, 388);
    for byte in b"key.json" {
        key(u32::from(*byte));
    }
    click(300, 435);
    assert_eq!(status()["u2f_required"], false, "MFA requires confirmation");
    click(300, 435);
    until(|| status()["u2f_required"] == true);
    // "Remove requirement" sits beside "Replace security key".
    click(500, 435);
    assert_eq!(
        status()["u2f_required"],
        true,
        "removing MFA requires confirmation"
    );
    click(500, 435);
    until(|| status()["u2f_required"] == false);
    section(&mut click, SUPPORT);
    click(300, 402);
    until(|| status()["pairing_open"] == true);
    // The same place now closes the code.
    click(300, 402);
    until(|| status()["pairing_open"] == false);
    section(&mut click, ACCOUNT);
    // Disable login (beside "Update account") needs confirmation.
    click(433, 363);
    assert_eq!(
        status()["username"],
        "testuser",
        "disable needs confirmation"
    );
    click(433, 363);
    until(|| status()["username"].is_null());
}

/// Settings sidebar rows (centre y) and colours, light theme.
const ACCOUNT: i16 = 297;
const DEVICES: i16 = 333;
const SUPPORT: i16 = 369;
const SECURITY: i16 = 441;
const SIDEBAR: u32 = 0xf7f8fa;
const SELECTED: u32 = 0xdbe6fd;

// Discover the rendered window, not merely the first transient matching title.
fn painted_background(connection: &x11rb::rust_connection::RustConnection, window: u32) -> bool {
    painted_pixel(connection, window, 600, 600, 0xffffff)
}
fn painted_pixel(
    connection: &x11rb::rust_connection::RustConnection,
    window: u32,
    x: i16,
    y: i16,
    color: u32,
) -> bool {
    let Ok(cookie) =
        connection.get_image(xproto::ImageFormat::Z_PIXMAP, window, x, y, 1, 1, u32::MAX)
    else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let Ok(bytes) = <[u8; 4]>::try_from(reply.data.as_slice()) else {
        return false;
    };
    let pixel = if connection.setup().image_byte_order == xproto::ImageOrder::LSB_FIRST {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    };
    pixel & 0xffffff == color
}
