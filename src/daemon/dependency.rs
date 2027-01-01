//! Why a host start failed, when the cause is part of the desktop session
//! that is still starting (at login), and the signal that says it is there.
//!
//! The host says which part was missing through the agent's ready pipe (one
//! byte instead of the ready byte); the agent waits for that part, then
//! starts the host. Other failures wait for a change, as before.
//!
//! macOS hosts never report one; the module is there for its tests.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A part of the desktop session the host needs that was not there yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missing {
    /// The desktop portal (`org.freedesktop.portal.Desktop` on the session bus).
    Portal,
    /// PipeWire's socket (`$XDG_RUNTIME_DIR/pipewire-0`).
    #[serde(rename = "pipewire")]
    PipeWire,
    /// The Wayland or X11 display socket.
    Display,
}

impl Missing {
    /// Its byte on the ready pipe (the ready byte is `r`).
    pub fn byte(self) -> u8 {
        match self {
            Self::Portal => b'p',
            Self::PipeWire => b'w',
            Self::Display => b'd',
        }
    }
    pub fn from_byte(byte: u8) -> Option<Self> {
        [Self::Portal, Self::PipeWire, Self::Display]
            .into_iter()
            .find(|missing| missing.byte() == byte)
    }
    /// For the settings window: "Waiting for …".
    pub fn label(self) -> &'static str {
        match self {
            Self::Portal => "the desktop portal",
            Self::PipeWire => "PipeWire",
            Self::Display => "the display",
        }
    }
}

/// The desktop session's sockets, as the host's environment names them.
#[derive(Clone, Debug, Default)]
pub struct Session {
    /// `$XDG_RUNTIME_DIR`.
    pub runtime: Option<PathBuf>,
    /// `$WAYLAND_DISPLAY`.
    pub wayland: Option<String>,
    /// `$DISPLAY`.
    pub x11: Option<String>,
    /// `$XDG_SESSION_TYPE`.
    pub session_type: Option<String>,
    /// `$PIPEWIRE_REMOTE`: PipeWire somewhere else, not checked.
    pub pipewire_remote: bool,
    /// Where X11 sockets are (`/tmp/.X11-unix`).
    pub x11_sockets: PathBuf,
}

impl Session {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// The session as `lookup` names its variables (the agent's own
    /// environment with the session's over it).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let text = |name: &str| lookup(name).filter(|value| !value.is_empty());
        Self {
            runtime: lookup("XDG_RUNTIME_DIR").map(PathBuf::from),
            wayland: text("WAYLAND_DISPLAY"),
            x11: text("DISPLAY"),
            session_type: text("XDG_SESSION_TYPE"),
            pipewire_remote: lookup("PIPEWIRE_REMOTE").is_some(),
            x11_sockets: PathBuf::from("/tmp/.X11-unix"),
        }
    }

    /// Whether capture `source` goes through the portal (as `Capture` picks).
    pub fn uses_portal(&self, source: &str) -> bool {
        match source {
            "portal" | "window" => true,
            "auto" => self.session_type.as_deref() == Some("wayland") || self.wayland.is_some(),
            _ => false,
        }
    }

    /// The display socket `source` connects to, when it is a local one.
    fn display(&self, source: &str) -> Option<PathBuf> {
        if matches!(source, "test" | "kms") {
            return None;
        }
        if self.uses_portal(source) || self.x11.is_none() {
            let name = self.wayland.as_deref()?;
            return match Path::new(name).is_absolute() {
                true => Some(PathBuf::from(name)),
                false => Some(self.runtime.as_ref()?.join(name)),
            };
        }
        // `:0`, `:0.0`, `unix:0`: local; `host:0` is a network display.
        let display = self.x11.as_deref()?;
        let number = display
            .strip_prefix(':')
            .or_else(|| display.strip_prefix("unix:"))?;
        let number = number.split('.').next()?;
        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .then(|| self.x11_sockets.join(format!("X{number}")))
    }

    fn pipewire(&self) -> Option<PathBuf> {
        if self.pipewire_remote {
            return None;
        }
        Some(self.runtime.as_ref()?.join("pipewire-0"))
    }

    /// The socket a missing part would appear as.
    pub fn socket(&self, missing: Missing, source: &str) -> Option<PathBuf> {
        match missing {
            Missing::Display => self.display(source),
            Missing::PipeWire => self.pipewire(),
            Missing::Portal => None,
        }
    }

    /// After capture failed to open: a socket it needs that is not there.
    pub fn missing_socket(&self, source: &str) -> Option<Missing> {
        if self.display(source).is_some_and(|path| !path.exists()) {
            return Some(Missing::Display);
        }
        if self.uses_portal(source) && self.pipewire().is_some_and(|path| !path.exists()) {
            return Some(Missing::PipeWire);
        }
        None
    }
}

/// The portal's bus name.
pub const PORTAL: &str = "org.freedesktop.portal.Desktop";

/// Wait for a bus name to have an owner: `owned` now (asked after
/// subscribing, so no change in between is lost), then each
/// `NameOwnerChanged` for it (whether it has a new owner).
pub async fn owner_appears(
    owned: bool,
    changes: impl futures_util::Stream<Item = bool>,
) -> Result<()> {
    use futures_util::StreamExt;
    if owned {
        return Ok(());
    }
    let mut changes = std::pin::pin!(changes);
    while let Some(has_owner) = changes.next().await {
        if has_owner {
            return Ok(());
        }
    }
    anyhow::bail!("the session bus closed")
}

/// Whether the portal has an owner on the session bus now.
#[cfg(target_os = "linux")]
pub async fn portal_owned() -> Result<bool> {
    let connection = zbus::Connection::session().await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    Ok(bus.name_has_owner(PORTAL.try_into()?).await?)
}

/// Wait for the portal to appear on the session bus (`NameOwnerChanged`).
#[cfg(target_os = "linux")]
pub async fn portal_appears() -> Result<()> {
    use futures_util::StreamExt;
    let connection = zbus::Connection::session().await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    let changes = bus
        .receive_name_owner_changed_with_args(&[(0, PORTAL)])
        .await?
        .map(|signal| signal.args().is_ok_and(|args| args.new_owner().is_some()));
    let owned = bus.name_has_owner(PORTAL.try_into()?).await?;
    owner_appears(owned, changes).await
}

/// In the host, after capture failed to open: the part of the session that
/// was missing, if one was.
#[cfg(target_os = "linux")]
pub async fn missing(source: &str) -> Option<Missing> {
    let session = Session::from_env();
    if let Some(missing) = session.missing_socket(source) {
        return Some(missing);
    }
    (session.uses_portal(source) && !portal_owned().await.unwrap_or(true))
        .then_some(Missing::Portal)
}

/// In the agent: wait for `missing` (for a host with `arguments`) to be
/// there. Pending forever when there is nothing to wait on (a change, Start
/// or Recheck still starts the host).
pub async fn available(missing: Missing, session: Session, arguments: Vec<String>) {
    let source = arguments
        .iter()
        .position(|argument| argument == "--source")
        .and_then(|index| arguments.get(index + 1))
        .map_or("auto", String::as_str);
    let result = match session.socket(missing, source) {
        Some(socket) => crate::path_watch::appears(&socket).await,
        #[cfg(target_os = "linux")]
        None if missing == Missing::Portal => portal_appears().await,
        None => Err(anyhow::anyhow!("nothing to watch")),
    };
    match result {
        Ok(()) => tracing::info!("{} is there now; starting the host", missing.label()),
        Err(error) => {
            tracing::warn!(
                "cannot wait for {}: {error:#}; the host starts again on a change or service start",
                missing.label()
            );
            std::future::pending::<()>().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn session(root: &Path) -> Session {
        Session {
            runtime: Some(root.join("run")),
            wayland: Some("wayland-0".into()),
            x11: Some(":0".into()),
            session_type: Some("wayland".into()),
            pipewire_remote: false,
            x11_sockets: root.join("x11"),
        }
    }

    #[test]
    fn the_reason_travels_as_one_byte() {
        for missing in [Missing::Portal, Missing::PipeWire, Missing::Display] {
            assert_eq!(Missing::from_byte(missing.byte()), Some(missing));
        }
        assert_eq!(Missing::from_byte(b'r'), None);
        assert_eq!(
            serde_json::to_string(&Missing::PipeWire).unwrap(),
            r#""pipewire""#
        );
    }

    #[test]
    fn a_missing_socket_is_named_by_what_capture_uses() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(root.path().join("x11")).unwrap();
        let mut wayland = session(root.path());
        assert_eq!(wayland.missing_socket("auto"), Some(Missing::Display));
        std::fs::write(run.join("wayland-0"), b"").unwrap();
        assert_eq!(wayland.missing_socket("auto"), Some(Missing::PipeWire));
        std::fs::write(run.join("pipewire-0"), b"").unwrap();
        assert_eq!(wayland.missing_socket("auto"), None);
        // Not checked: test capture, PipeWire elsewhere.
        assert_eq!(wayland.missing_socket("test"), None);
        std::fs::remove_file(run.join("pipewire-0")).unwrap();
        wayland.pipewire_remote = true;
        assert_eq!(wayland.missing_socket("portal"), None);

        // X11: its socket, and no PipeWire.
        let x11 = Session {
            wayland: None,
            session_type: Some("x11".into()),
            ..session(root.path())
        };
        assert_eq!(x11.missing_socket("auto"), Some(Missing::Display));
        std::fs::write(root.path().join("x11/X0"), b"").unwrap();
        assert_eq!(x11.missing_socket("auto"), None);
        let remote = Session {
            x11: Some("server:0".into()),
            ..x11.clone()
        };
        assert_eq!(remote.socket(Missing::Display, "x11"), None);
        let screen = Session {
            x11: Some(":1.0".into()),
            ..x11
        };
        assert_eq!(
            screen.socket(Missing::Display, "x11"),
            Some(root.path().join("x11/X1"))
        );
        // No display named at all: nothing to wait for.
        assert_eq!(Session::default().missing_socket("auto"), None);
    }

    #[tokio::test]
    async fn the_agent_waits_for_the_socket_it_was_told_about() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let session = session(root.path());
        let waiting = available(Missing::PipeWire, session.clone(), vec![]);
        let mut waiting = std::pin::pin!(waiting);
        assert!((&mut waiting).now_or_never().is_none());
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("wayland-0"), b"").unwrap();
        assert!((&mut waiting).now_or_never().is_none());
        std::fs::write(run.join("pipewire-0"), b"").unwrap();
        waiting.await;
        // The display, for the source the host was started with.
        let arguments = vec!["--source".into(), "x11".into()];
        let waiting = available(Missing::Display, session, arguments);
        let mut waiting = std::pin::pin!(waiting);
        assert!((&mut waiting).now_or_never().is_none());
        std::fs::create_dir_all(root.path().join("x11")).unwrap();
        std::fs::write(root.path().join("x11/X0"), b"").unwrap();
        waiting.await;
    }

    #[tokio::test]
    async fn the_portal_is_there_when_its_name_gets_an_owner() {
        use futures_util::stream;
        owner_appears(true, stream::pending()).await.unwrap();
        let changes = |receiver| {
            stream::unfold(
                receiver,
                |mut receiver: tokio::sync::mpsc::UnboundedReceiver<bool>| async {
                    receiver.recv().await.map(|change| (change, receiver))
                },
            )
        };
        let (send, receiver) = tokio::sync::mpsc::unbounded_channel();
        let changes = changes(receiver);
        let waiting = owner_appears(false, changes);
        let mut waiting = std::pin::pin!(waiting);
        assert!((&mut waiting).now_or_never().is_none());
        // It lost an owner (or had none): still waiting.
        send.send(false).unwrap();
        assert!((&mut waiting).now_or_never().is_none());
        send.send(true).unwrap();
        assert!((&mut waiting).now_or_never().unwrap().is_ok());
        // The bus went away: an error, not a start.
        let (send, receiver) = tokio::sync::mpsc::unbounded_channel::<bool>();
        drop(send);
        let closed = stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|change| (change, receiver))
        });
        assert!(owner_appears(false, closed).await.is_err());
    }
}
