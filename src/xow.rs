//! Optional macOS Xbox Wireless Adapter input. Read the xow-mac PadLink
//! protocol (https://github.com/aberguecio/xow-mac/blob/main/compat/padlink.h)
//! into process-local SDL controllers. No system-wide virtual HID device.
use anyhow::{Result, ensure};
use sdl2::sys;
use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

const SIZE: usize = 20;

/// xow-mac orders the shoulder and menu buttons differently from SDL.
const SDL_BUTTONS: [i32; 15] = [0, 1, 2, 3, 9, 10, 7, 8, 6, 4, 5, 11, 12, 13, 14];

fn axes(report: &[u8; SIZE]) -> [i16; 6] {
    std::array::from_fn(|i| {
        let offset = 4 + i * 2;
        let value = u16::from_le_bytes([report[offset], report[offset + 1]]);
        if i < 4 {
            value as i16
        } else {
            // Virtual joystick triggers span the entire signed range. SDL
            // normalizes these to 0..32767 at the GameController boundary.
            (i32::from(value.min(1023)) * 65535 / 1023 - 32768) as i16
        }
    })
}

struct Pad {
    controller: *mut sys::SDL_GameController,
    joystick: *mut sys::SDL_Joystick,
    instance: i32,
}

impl Pad {
    fn attach() -> Result<Self> {
        // SAFETY: all SDL calls run on the session thread with the joystick
        // subsystem active. SDL copies the descriptor. The name is static.
        unsafe {
            let mut desc: sys::SDL_VirtualJoystickDesc = std::mem::zeroed();
            desc.version = sys::SDL_VIRTUAL_JOYSTICK_DESC_VERSION as u16;
            desc.type_ = sys::SDL_JoystickType::SDL_JOYSTICK_TYPE_GAMECONTROLLER as u16;
            desc.name = c"Xbox Wireless Controller (xow-mac)".as_ptr();
            desc.naxes = 6;
            desc.nbuttons = 15;
            desc.axis_mask = 0x3f;
            desc.button_mask = 0x7fff;
            let index = sys::SDL_JoystickAttachVirtualEx(&desc);
            ensure!(index >= 0, "{}", sdl2::get_error());
            // Open the GameController before publishing the first report:
            // SDL initializes the trigger ranges when it loads the mapping.
            let controller = sys::SDL_GameControllerOpen(index);
            if controller.is_null() {
                sys::SDL_JoystickDetachVirtual(index);
                anyhow::bail!("{}", sdl2::get_error());
            }
            let joystick = sys::SDL_GameControllerGetJoystick(controller);
            Ok(Self {
                controller,
                joystick,
                instance: sys::SDL_JoystickInstanceID(joystick),
            })
        }
    }

    fn update(&self, report: &[u8; SIZE]) {
        let buttons = u16::from_le_bytes([report[2], report[3]]);
        // SAFETY: this object owns an open virtual joystick until Drop.
        unsafe {
            for (bit, index) in SDL_BUTTONS.iter().enumerate() {
                sys::SDL_JoystickSetVirtualButton(
                    self.joystick,
                    *index,
                    ((buttons >> bit) & 1) as u8,
                );
            }
            for (index, value) in axes(report).iter().enumerate() {
                sys::SDL_JoystickSetVirtualAxis(self.joystick, index as i32, *value);
            }
            // Publish every report so a press and release in one poll survive.
            sys::SDL_JoystickUpdate();
        }
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        // SAFETY: indices can change as other pads detach. Find our own by
        // stable instance ID, then release exactly the reference we opened.
        unsafe {
            if let Some(i) = (0..sys::SDL_NumJoysticks())
                .find(|&i| sys::SDL_JoystickGetDeviceInstanceID(i) == self.instance)
            {
                sys::SDL_JoystickDetachVirtual(i);
            }
            sys::SDL_GameControllerClose(self.controller);
        }
    }
}

pub(super) struct Bridge {
    listener: UnixListener,
    stream: Option<UnixStream>,
    path: PathBuf,
    _lock: File,
    pads: [Option<Pad>; 8],
    frame: [u8; SIZE],
    used: usize,
}

impl Bridge {
    pub fn installed() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("HOME")?).join(".local/share/teleport-xow");
        if !dir.is_dir() {
            return None;
        }
        Self::listen(&dir)
            .inspect_err(|error| tracing::warn!(%error,"Xbox receiver unavailable"))
            .ok()
    }

    fn listen(dir: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(dir)?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "Xbox receiver directory must be private"
        );
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("pad.lock"))?;
        lock.try_lock()?;
        let path = dir.join("pad.sock");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(meta.file_type().is_socket(), "not a receiver socket");
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            stream: None,
            path,
            _lock: lock,
            pads: Default::default(),
            frame: [0; SIZE],
            used: 0,
        })
    }

    pub fn poll(&mut self) {
        if let Err(error) = self.read_frames() {
            tracing::warn!(%error,"Xbox receiver stream ended");
            self.stream = None;
            self.pads = Default::default();
            self.used = 0;
        }
    }

    fn read_frames(&mut self) -> Result<()> {
        if self.stream.is_none() {
            match self.listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(true)?;
                    self.stream = Some(socket);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        let Some(socket) = &mut self.stream else {
            return Ok(());
        };
        // Bound the work per video iteration, even for a busy receiver.
        for _ in 0..64 {
            match socket.read(&mut self.frame[self.used..]) {
                Ok(0) => anyhow::bail!("receiver disconnected"),
                Ok(n) => self.used += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
            if self.used != SIZE {
                continue;
            }
            self.used = 0;
            let Some(slot) = self.pads.get_mut(self.frame[1] as usize) else {
                continue;
            };
            match self.frame[0] {
                // An already-paired controller may send input before create.
                1 | 3 => {
                    if slot.is_none() {
                        *slot = Some(Pad::attach()?);
                    }
                    if let Some(pad) = slot {
                        pad.update(&self.frame);
                    }
                }
                2 => *slot = None,
                _ => (),
            }
        }
        Ok(())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn stick_and_trigger_ranges() {
        let mut frame = [0; SIZE];
        for (i, value) in [-32768i16, -1, 0, 32767, 0, 1023].iter().enumerate() {
            frame[4 + i * 2..6 + i * 2].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(axes(&frame), [-32768, -1, 0, 32767, -32768, 32767]);
    }

    #[test]
    #[ignore = "uses the SDL virtual joystick backend"]
    fn padlink_to_sdl() -> Result<()> {
        use sdl2::controller::{Axis, Button};
        let _guard = crate::test_env::lock_sdl();
        let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
        let controllers = sdl.game_controller().map_err(anyhow::Error::msg)?;
        let mut pump = sdl.event_pump().map_err(anyhow::Error::msg)?;
        let _ = pump.poll_iter().count();
        let dir = tempfile::tempdir()?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let mut bridge = Bridge::listen(dir.path())?;
        assert!(Bridge::listen(dir.path()).is_err());
        let mut stream = UnixStream::connect(&bridge.path)?;
        let mut report = [0; SIZE];
        report[0] = 3;
        report[2] = 1;
        report[3] = 1 << 6;
        report[4..6].copy_from_slice(&15000i16.to_le_bytes());
        report[12..14].copy_from_slice(&1023u16.to_le_bytes());
        stream.write_all(&report[..7])?;
        bridge.poll();
        assert!(bridge.pads[0].is_none());
        stream.write_all(&report[7..])?;
        bridge.poll();
        let id = bridge.pads[0].as_ref().unwrap().instance;
        let index = (0..controllers.num_joysticks().unwrap())
            .find(|&i| unsafe { sys::SDL_JoystickGetDeviceInstanceID(i as i32) } == id)
            .unwrap();
        let pad = controllers.open(index)?;
        controllers.update();
        assert!(pad.button(Button::A));
        assert!(pad.button(Button::DPadRight));
        assert_eq!(pad.axis(Axis::LeftX), 15000);
        assert_eq!(pad.axis(Axis::TriggerLeft), 32767);
        assert_eq!(pad.axis(Axis::TriggerRight), 0);
        let events: Vec<_> = pump.poll_iter().collect();
        use sdl2::event::Event;
        assert!(events.iter().any(|event| matches!(event, Event::ControllerDeviceAdded { which, .. } if *which == index)), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, Event::ControllerButtonDown { which, button:Button::A,.. } if *which == id as u32)), "{events:?}");
        report[0] = 2;
        stream.write_all(&report)?;
        bridge.poll();
        assert!(!pad.attached());
        drop(stream);
        bridge.poll();
        assert!(bridge.stream.is_none());
        Ok(())
    }
}
