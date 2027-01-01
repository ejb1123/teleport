//! Linux: polkit decides, the host has its own admin socket, and systemd
//! provides the directories.
use super::{Action, Key, Kind};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

pub use crate::host_admin::Request;

pub const RUNTIME_DIR: &str = "/run/teleport";
pub const STATE_DIR: &str = "/var/lib/teleport";
pub const CONFIG: &str = "/etc/teleport/host.json";
/// Whether admin requests carry an authorization token (macOS).
pub const SENDS_TOKEN: bool = false;

/// The host options a local administrator may change, in display order.
pub const KEYS: &[Key] = &[
    Key {
        name: "listen",
        flag: "--listen",
        label: "Listen address",
        kind: Kind::Address,
    },
    Key {
        name: "audio_source",
        flag: "--audio-source",
        label: "Desktop audio source",
        kind: Kind::Text,
    },
    Key {
        name: "clipboard",
        flag: "--clipboard",
        label: "Allow clipboard sharing",
        kind: Kind::Flag,
    },
    Key {
        name: "microphone",
        flag: "--microphone",
        label: "Offer a virtual microphone",
        kind: Kind::Flag,
    },
    Key {
        name: "max_sessions",
        flag: "--max-sessions",
        label: "Sessions at once",
        kind: Kind::Number { min: 1, max: 8 },
    },
    Key {
        name: "guest_approval_timeout",
        flag: "--guest-approval-timeout",
        label: "Guest approval timeout (s)",
        kind: Kind::Number { min: 5, max: 600 },
    },
    Key {
        name: "guest_idle_minutes",
        flag: "--guest-idle-minutes",
        label: "Disconnect idle guests after (min)",
        kind: Kind::Number { min: 0, max: 1440 },
    },
    Key {
        name: "bandwidth_cap",
        flag: "--bandwidth-cap",
        label: "Total video bitrate cap (kbit/s)",
        kind: Kind::Number {
            min: 0,
            max: 1_000_000,
        },
    },
    Key {
        name: "virtual_display",
        flag: "--virtual-display",
        label: "Virtual display",
        kind: Kind::Choice(&["never", "fallback", "always"]),
    },
    Key {
        name: "privacy_mode",
        flag: "--privacy-mode",
        label: "Privacy mode",
        kind: Kind::Choice(&["off", "request", "always"]),
    },
    Key {
        name: "prometheus",
        flag: "--prometheus",
        label: "Prometheus metrics (this computer only)",
        kind: Kind::Metrics,
    },
];

/// The authorization a host request needs. `owner`: the caller is the user
/// whose desktop the host shares.
pub fn host_action(request: &Request, owner: bool) -> Action {
    match request {
        Request::Status | Request::Sessions | Request::WaitChange { .. } => Action::Status,
        Request::OpenPairing
        | Request::SetPassword { .. }
        | Request::DisablePassword
        | Request::RequireU2f { .. }
        | Request::DisableU2f
        | Request::RevokeDevice { .. }
        | Request::RevokeAllDevices => Action::Accounts,
        Request::OpenSupport
        | Request::OpenSupportWith { .. }
        | Request::ClosePairing
        | Request::CreateInvite { .. }
        | Request::RevokeInvite { .. }
        | Request::AnswerGuest { .. }
        | Request::Kick { .. }
        | Request::SetGuest { .. }
        | Request::TakeControl
        | Request::ReleaseControl => {
            if owner {
                Action::Sessions
            } else {
                Action::SessionsOther
            }
        }
    }
}

pub fn clear_password(request: &mut Request) {
    request.clear_password();
}

/// Pass a request to the host that the agent runs.
pub fn host_call(identity: &Path, request: &Request) -> Result<serde_json::Value> {
    // Through the service a wait for a change is a plain status: the agent
    // does not hold requests open (the host's own user follows its socket).
    let request = match request {
        Request::WaitChange { .. } => &Request::Status,
        request => request,
    };
    Ok(serde_json::to_value(crate::host_admin::call(
        identity, request,
    )?)?)
}

pub fn default_identity() -> Result<PathBuf> {
    crate::host_admin::default_directory()
}

/// `teleport` arguments that start the host with the daemon's options.
pub fn host_arguments(args: &[String], identity: &Path) -> Vec<OsString> {
    let mut command: Vec<OsString> = vec!["host".into()];
    command.extend(args.iter().map(OsString::from));
    command.extend([
        "--identity-dir".into(),
        identity.into(),
        "--restore-token".into(),
        identity.join("portal-restore.json").into(),
    ]);
    command
}

/// Why the host cannot start yet, if it cannot. The Linux host needs no
/// setup: it starts with its pairing code and adds the account later.
pub fn needs_setup(_identity: &Path) -> Option<&'static str> {
    None
}

/// What a failed start waits for besides a change: the part of the desktop
/// session the host said was missing (at login), for a host started with
/// `arguments` in this agent's environment with `environment` over it.
/// Other failures: nothing.
pub fn released(
    _identity: &Path,
    missing: Option<super::Missing>,
    arguments: &[String],
    environment: &[(String, String)],
) -> Option<tokio::task::JoinHandle<()>> {
    let missing = missing?;
    Some(tokio::spawn(super::dependency::available(
        missing,
        super::dependency::Session::from_lookup(|name| {
            environment
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .or_else(|| std::env::var(name).ok())
        }),
        arguments.to_vec(),
    )))
}

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// The desktop session's environment as the systemd user manager holds it:
/// what the session imported after this agent started (`systemctl --user
/// import-environment`, `dbus-update-activation-environment --systemd`:
/// `WAYLAND_DISPLAY`, `DISPLAY`, … at login). The agent started with what
/// the manager had then; each host start takes the manager's now.
pub struct SessionEnvironment {
    connection: Option<zbus::Connection>,
    /// Counts the manager's signals: its job and unit changes, and property
    /// changes. A session that imports its environment then starts units
    /// (`graphical-session.target`), which these report. A task reads them
    /// as they come (an unread stream would stall the connection).
    signals: Option<tokio::sync::watch::Receiver<u64>>,
}

impl SessionEnvironment {
    pub async fn new() -> Self {
        match Self::connect().await {
            Ok(environment) => environment,
            Err(error) => {
                tracing::warn!(
                    "cannot follow the session's environment (systemd user manager): {error:#}"
                );
                Self {
                    connection: None,
                    signals: None,
                }
            }
        }
    }

    async fn connect() -> Result<Self> {
        let connection = zbus::Connection::session()
            .await
            .context("connect to the session bus")?;
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(SYSTEMD)?
            .path(SYSTEMD_PATH)?
            .build();
        // Subscribed before the first read: no change after it is missed.
        let mut stream = zbus::MessageStream::for_match_rule(rule, &connection, None).await?;
        let (count, signals) = tokio::sync::watch::channel(0u64);
        tokio::spawn(async move {
            use futures_util::StreamExt;
            while stream.next().await.is_some() {
                count.send_modify(|seen| *seen = seen.wrapping_add(1));
            }
            // Dropping `count` tells `changed` the signals ended.
        });
        // systemd sends its job and unit signals only to subscribers.
        connection
            .call_method(Some(SYSTEMD), SYSTEMD_PATH, Some(MANAGER), "Subscribe", &())
            .await
            .context("subscribe to the systemd user manager")?;
        Ok(Self {
            connection: Some(connection),
            signals: Some(signals),
        })
    }

    /// The manager's environment now (empty when it cannot be read: the
    /// agent's own then applies).
    pub async fn current(&mut self) -> Vec<(String, String)> {
        let Some(connection) = &self.connection else {
            return Vec::new();
        };
        manager_environment(connection)
            .await
            .unwrap_or_else(|error| {
                tracing::debug!("cannot read the session's environment: {error:#}");
                Vec::new()
            })
    }

    /// Returns once the manager's environment differs from `since`, as
    /// told by the manager's signals. Never returns when they cannot be
    /// followed.
    pub async fn changed(&mut self, since: &[(String, String)]) {
        loop {
            let (Some(connection), Some(signals)) = (&self.connection, self.signals.as_mut())
            else {
                return std::future::pending().await;
            };
            if signals.changed().await.is_err() {
                tracing::warn!("the session bus closed; not following its environment");
                self.signals = None;
                continue;
            }
            if let Ok(now) = manager_environment(connection).await
                && now != since
            {
                return;
            }
        }
    }
}

/// The systemd user manager's `Environment`, as name and value.
async fn manager_environment(connection: &zbus::Connection) -> Result<Vec<(String, String)>> {
    let reply = connection
        .call_method(
            Some(SYSTEMD),
            SYSTEMD_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(MANAGER, "Environment"),
        )
        .await?;
    let value: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    let entries = Vec::<String>::try_from(value)?;
    Ok(parse_environment(&entries))
}

/// `NAME=value` entries as pairs; others are left out.
fn parse_environment(entries: &[String]) -> Vec<(String, String)> {
    entries
        .iter()
        .filter_map(|entry| {
            let (name, value) = entry.split_once('=')?;
            (!name.is_empty()).then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// The agent's wake-up for `needs_setup`, which never holds on Linux.
pub struct SetupWatch;
impl SetupWatch {
    pub fn new(_identity: &Path) -> Self {
        Self
    }
    pub async fn changed(&mut self) {
        std::future::pending().await
    }
}

/// Whether this user runs a session host of their own, reachable without
/// the daemon (the user unit of installs older than the daemon).
pub fn own_host() -> bool {
    default_identity()
        .is_ok_and(|own| std::os::unix::net::UnixStream::connect(own.join("admin.sock")).is_ok())
}

pub fn client_token() -> Vec<u8> {
    Vec::new()
}

/// Whether the process behind an admin connection may do `action`.
pub async fn authorize(
    pid: Option<i32>,
    uid: u32,
    _token: Vec<u8>,
    action: Action,
) -> Result<bool> {
    polkit(pid.context("caller has no process id")? as u32, uid, action).await
}

/// Ask polkit whether the process behind an admin connection may do `action`.
/// polkit shows that user's authentication dialog when a password is needed.
async fn polkit(pid: u32, uid: u32, action: Action) -> Result<bool> {
    use zbus::zvariant::Value as Variant;
    // The start time ties the PID to this very process, as pkcheck does.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).context("caller is gone")?;
    let start: u64 = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .and_then(|field| field.parse().ok())
        .context("cannot read the caller's start time")?;
    let connection = zbus::Connection::system()
        .await
        .context("connect to the system bus")?;
    let mut details: HashMap<&str, Variant> = HashMap::new();
    details.insert("pid", Variant::U32(pid));
    details.insert("start-time", Variant::U64(start));
    details.insert("uid", Variant::I32(uid as i32));
    let nothing: HashMap<&str, &str> = HashMap::new();
    const ALLOW_USER_INTERACTION: u32 = 1;
    let reply = connection
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &(
                ("unix-process", details),
                action.id(),
                nothing,
                ALLOW_USER_INTERACTION,
                "",
            ),
        )
        .await
        .context("ask polkit")?;
    let (authorized, _challenge, _details): (bool, bool, HashMap<String, String>) =
        reply.body().deserialize()?;
    Ok(authorized)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_managers_environment_is_read_as_pairs() {
        let entries = ["WAYLAND_DISPLAY=wayland-0", "EMPTY=", "=x", "junk"].map(String::from);
        assert_eq!(
            super::parse_environment(&entries),
            [
                ("WAYLAND_DISPLAY".to_owned(), "wayland-0".to_owned()),
                ("EMPTY".to_owned(), String::new())
            ]
        );
    }
}
