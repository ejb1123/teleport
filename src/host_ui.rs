//! Local host settings logic, shown in the launcher's Settings window
//! (Host section). Passwords never enter process arguments or logs.
use crate::access::SupportPermissions;
use crate::host_admin::{self, Request, Response};
use anyhow::{Context, Result};
use std::{path::PathBuf, sync::mpsc, time::Duration};
use zeroize::Zeroize;

/// Host controls. `confirmation` keys its warnings on these.
pub(crate) mod control {
    pub const START_SERVICE: usize = 0;
    pub const STOP_SERVICE: usize = 1;
    pub const SAVE_ACCOUNT: usize = 2;
    pub const DISABLE_LOGIN: usize = 3;
    pub const CREATE_CODE: usize = 4;
    pub const CLOSE_CODE: usize = 5;
    pub const REVOKE: usize = 6;
    pub const REVOKE_ALL: usize = 7;
    pub const ALLOW: usize = 8;
    pub const DENY: usize = 9;
    pub const KICK: usize = 10;
    pub const TAKE_CONTROL: usize = 11;
    pub const RELEASE_CONTROL: usize = 12;
    pub const INVITE: usize = 13;
    pub const GAMEPAD: usize = 14;
    pub const KEYBOARD_MOUSE: usize = 15;
    pub const CLIPBOARD: usize = 16;
    pub const TRUSTED: usize = 17;
    pub const MICROPHONE: usize = 18;
    pub const REQUIRE_KEY: usize = 22;
    pub const REMOVE_KEY: usize = 23;
}

pub(crate) enum Action {
    Admin(Request),
    /// "start", "stop", or "restart" (after a failed start: the same
    /// start again, which the desktop's own user may do without a
    /// password through the system service).
    Service(&'static str),
    ImportKey {
        path: String,
        fingerprint: String,
    },
    /// Change (or with `None`, reset) one host setting. System service only.
    Setting {
        key: String,
        value: Option<serde_json::Value>,
    },
}

/// What the sessions column has selected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chosen {
    Approval(u64),
    Session(u64),
}

pub(crate) const SUPPORT_LIFETIME: Duration = Duration::from_secs(300);

/// The settings window itself may be in the stream. Hide links and codes
/// before approving a guest, and fail closed when status is unavailable or
/// not `current` (the host reported a change not yet shown, or its change
/// stream is not connected).
pub(crate) fn private_screen(status: Option<&Response>, current: bool) -> bool {
    current
        && status.is_some_and(|s| {
            s.approvals.is_empty()
                && !s
                    .sessions
                    .iter()
                    .any(|session| session.role == crate::protocol::Role::Guest)
        })
}

pub(crate) fn support_request(permissions: SupportPermissions, status: &Response) -> Request {
    Request::OpenSupportWith {
        keyboard_mouse: permissions.keyboard_mouse && status.input_available,
        clipboard: permissions.clipboard && status.clipboard_available,
        audio: permissions.audio && status.audio_available,
    }
}

pub(crate) fn account_request(values: &mut [String; 3]) -> Result<Request> {
    crate::access::validate_username(&values[0])?;
    crate::access::validate_password(&values[1])?;
    anyhow::ensure!(values[1] == values[2], "Passwords do not match.");
    values[2].zeroize();
    Ok(Request::SetPassword {
        username: values[0].clone(),
        password: std::mem::take(&mut values[1]),
    })
}

pub(crate) fn confirmation(index: usize, status: Option<&Response>) -> Option<&'static str> {
    Some(match index {
        1 => "Stop the host service and end sessions? Click again to confirm.",
        2 if status.is_some_and(|s| s.username.is_some()) => {
            "Changing the account revokes password-enrolled devices. Click again to confirm."
        }
        3 => "Disable login and revoke password-enrolled devices? Click again to confirm.",
        6 => "Revoke this device and disconnect its sessions? Click again to confirm.",
        7 => "Revoke all managed devices and guest invites? Click again to confirm.",
        15 => "Keyboard and mouse let this guest run programs as you. Click again to confirm.",
        17 => "Change whether this guest needs approval? Click again to confirm.",
        18 => "Voice apps on this computer may hear the guest as you. Click again to confirm.",
        22 => {
            "Keep local or SSH recovery access. Click again to require this key for new sign-ins."
        }
        23 => "New devices will need only the account password. Click again to remove MFA.",
        _ => return None,
    })
}

pub(crate) fn answer_guest(
    status: Option<&Response>,
    chosen: Option<Chosen>,
    allow: bool,
) -> Option<Request> {
    let Some(Chosen::Approval(id)) = chosen else {
        return None;
    };
    status?
        .approvals
        .iter()
        .any(|a| a.id == id && a.remaining_s > 0)
        .then_some(Request::AnswerGuest { id, allow })
}

/// Rows of the sessions column: guests waiting for approval first.
pub(crate) fn session_rows(status: &Response) -> Vec<(Chosen, String)> {
    let mut rows: Vec<(Chosen, String)> = status
        .approvals
        .iter()
        .map(|request| {
            (
                Chosen::Approval(request.id),
                format!("WAITING {} s  {}", request.remaining_s, request.name),
            )
        })
        .collect();
    rows.extend(status.sessions.iter().map(|session| {
        (
            Chosen::Session(session.id),
            format!(
                "{}{} {}  {}",
                if session.control { "⌨ " } else { "" },
                session.role.label(),
                session.name,
                session.transport
            ),
        )
    }));
    rows
}

/// A guest's permissions toggled in the sessions column.
pub(crate) fn toggled(
    status: &Response,
    chosen: Option<Chosen>,
    change: impl FnOnce(&mut crate::protocol::Permissions, &mut bool),
) -> Option<Request> {
    let Some(Chosen::Session(id)) = chosen else {
        return None;
    };
    let session = status.sessions.iter().find(|s| s.id == id)?;
    let device = session.device.clone()?;
    let grant = status
        .devices
        .iter()
        .find(|d| d.id == device)
        .and_then(|d| d.guest)?;
    let (mut permissions, mut trusted) = (grant.permissions, grant.trusted);
    change(&mut permissions, &mut trusted);
    Some(Request::SetGuest {
        id: device,
        permissions: Some(permissions),
        trusted: Some(trusted),
    })
}
/// A finished host request.
pub(crate) struct Reply {
    /// The host's new status.
    pub status: Result<Response>,
    /// "active", "inactive"…, when it was checked.
    pub service: Option<String>,
    /// A background refresh, not something the user did.
    pub background: bool,
    /// The system service's state, when one serves this computer.
    pub daemon: Option<crate::daemon::State>,
    /// The user cancelled or failed the administrator prompt.
    pub denied: bool,
}

/// Run one host request (or a status refresh) off the UI thread.
/// `wake` runs once the reply is there.
pub(crate) fn spawn(
    directory: PathBuf,
    action: Option<Action>,
    check_service: bool,
    wake: impl FnOnce() + Send + 'static,
) -> mpsc::Receiver<Reply> {
    let background = action.is_none();
    let action = action.unwrap_or(Action::Admin(Request::Status));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let reply = match crate::daemon::serving() {
            Some(daemon) => through_daemon(&daemon, action, background),
            None => direct(&directory, action, check_service, background),
        };
        let _ = sender.send(reply);
        wake();
    });
    receiver
}

/// Without a system service: this user's own host and user unit.
fn direct(
    directory: &std::path::Path,
    action: Action,
    check_service: bool,
    background: bool,
) -> Reply {
    let status = (|| {
        let mut request = match action {
            Action::Admin(request) => request,
            Action::ImportKey { path, fingerprint } => Request::RequireU2f {
                credential: crate::security_key::read_u2f_credential(
                    std::path::Path::new(&path),
                    &fingerprint,
                )?,
            },
            Action::Service(verb) => {
                let output = std::process::Command::new("systemctl")
                    .args(["--user", verb, "teleport-desktop.service"])
                    .output()
                    .context("run user service control")?;
                anyhow::ensure!(
                    output.status.success(),
                    "service operation failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Request::Status
            }
            Action::Setting { .. } => {
                anyhow::bail!("Host settings need the Teleport system service.")
            }
        };
        let result = host_admin::call(directory, &request);
        request.clear_password();
        result
    })();
    let service = check_service.then(|| {
        std::process::Command::new("systemctl")
            .args(["--user", "is-active", "teleport-desktop.service"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_else(|_| "unavailable".into())
    });
    Reply {
        status,
        service,
        background,
        daemon: None,
        denied: false,
    }
}

/// With a system service: it authorizes the request (asking for an
/// administrator's password where needed) and passes it to the host.
fn through_daemon(daemon: &std::path::Path, action: Action, background: bool) -> Reply {
    use crate::daemon::{Call, call};
    let state = std::cell::RefCell::new(None::<crate::daemon::State>);
    let denied = std::cell::Cell::new(false);
    let send = |request: &Call| -> Result<crate::daemon::Reply> {
        let reply = call(daemon, request);
        match &reply {
            Ok(reply) => {
                if reply.state.is_some() {
                    *state.borrow_mut() = reply.state.clone();
                }
            }
            Err(error) => {
                if error.to_string().starts_with("Not authorized") {
                    denied.set(true);
                }
            }
        }
        reply
    };
    let status = (|| {
        let mut first = match action {
            Action::Admin(request) => Call::Host(request),
            Action::ImportKey { path, fingerprint } => Call::Host(Request::RequireU2f {
                credential: crate::security_key::read_u2f_credential(
                    std::path::Path::new(&path),
                    &fingerprint,
                )?,
            }),
            Action::Service("restart") => Call::Restart,
            Action::Service(verb) => Call::SetAccepting(verb == "start"),
            Action::Setting { key, value } => Call::SetConfig { key, value },
        };
        let reply = match send(&first) {
            // A service from before Restart closes the connection
            // unanswered: a plain start then (with the password).
            Err(error)
                if matches!(first, Call::Restart)
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                send(&Call::SetAccepting(true))
            }
            reply => reply,
        };
        if let Call::Host(request) = &mut first {
            request.clear_password();
        }
        let reply = reply?;
        // Service and setting changes answer with the daemon's state; the
        // host's own status follows (it may be restarting).
        let host = match reply.host {
            Some(host) => host,
            None => send(&Call::Host(Request::Status))?
                .host
                .context("the host did not answer")?,
        };
        Ok(serde_json::from_value(host)?)
    })();
    if state.borrow().is_none() {
        // The host may be stopped; the daemon still knows its own state.
        let _ = send(&Call::State);
    }
    let state = state.into_inner();
    let service = state.as_ref().map(|state| {
        if state.host_running {
            "active"
        } else if state.accepting {
            "waiting"
        } else {
            "inactive"
        }
        .to_owned()
    });
    Reply {
        status,
        service,
        background,
        daemon: state,
        denied: denied.get(),
    }
}

/// `teleport host-manager`: the launcher's Settings window, opened at Host.
pub fn run() -> Result<()> {
    crate::launcher::run_host_settings()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guests::{ApprovalSummary, SessionSummary};
    use crate::protocol::{Permissions, Role};

    fn waiting(id: u64) -> ApprovalSummary {
        ApprovalSummary {
            support: Some(SupportPermissions::default()),
            id,
            name: "Helper".into(),
            device: None,
            remaining_s: 30,
        }
    }

    #[test]
    fn support_defaults_to_input_only_and_intersects_host_capabilities() {
        let all = Response {
            input_available: true,
            audio_available: true,
            clipboard_available: true,
            ..Default::default()
        };
        let defaults = SupportPermissions::default();
        assert!(matches!(
            support_request(defaults, &all),
            Request::OpenSupportWith {
                keyboard_mouse: true,
                clipboard: false,
                audio: false,
            }
        ));
        let custom = SupportPermissions {
            keyboard_mouse: false,
            audio: true,
            clipboard: true,
        };
        assert!(matches!(
            support_request(custom, &all),
            Request::OpenSupportWith {
                keyboard_mouse: false,
                clipboard: true,
                audio: true,
            }
        ));
        assert!(matches!(
            support_request(custom, &Response::default()),
            Request::OpenSupportWith {
                keyboard_mouse: false,
                clipboard: false,
                audio: false,
            }
        ));
        assert_eq!(defaults.label(), "Screen + input");
        assert_eq!(custom.label(), "Screen + clipboard + audio");
    }

    #[test]
    fn changing_account_and_mfa_requires_explicit_confirmation() {
        let status = Response {
            username: Some("owner".into()),
            ..Default::default()
        };
        for index in [2, 3, 6, 7, 22, 23] {
            assert!(confirmation(index, Some(&status)).is_some());
        }
        assert!(confirmation(2, Some(&Response::default())).is_none());
        let mut values = ["owner".into(), "publictestpassword".into(), "other".into()];
        assert!(account_request(&mut values).is_err());
        values[2] = values[1].clone();
        let mut request = account_request(&mut values).unwrap();
        assert!(matches!(request, Request::SetPassword { .. }));
        assert!(values[1].is_empty() && values[2].is_empty());
        request.clear_password();
    }

    #[test]
    fn approval_requires_a_live_explicit_selection() {
        let mut status = Response {
            approvals: vec![waiting(42), waiting(17)],
            ..Response::default()
        };
        assert!(answer_guest(Some(&status), None, true).is_none());
        assert!(answer_guest(Some(&status), Some(Chosen::Session(42)), true).is_none());
        let selected = Some(Chosen::Approval(17));
        assert!(matches!(
            answer_guest(Some(&status), selected, true),
            Some(Request::AnswerGuest {
                id: 17,
                allow: true
            })
        ));
        assert!(matches!(
            answer_guest(Some(&status), selected, false),
            Some(Request::AnswerGuest {
                id: 17,
                allow: false
            })
        ));
        status.approvals[1].remaining_s = 0;
        assert!(answer_guest(Some(&status), selected, true).is_none());
        status.approvals.pop();
        assert!(answer_guest(Some(&status), selected, true).is_none());
        assert!(answer_guest(None, selected, true).is_none());
    }

    #[test]
    fn secrets_require_fresh_status_without_waiting_or_connected_guests() {
        let mut status = Response::default();
        assert!(!private_screen(None, true));
        assert!(!private_screen(Some(&status), false));
        assert!(private_screen(Some(&status), true));
        status.approvals.push(waiting(42));
        assert!(!private_screen(Some(&status), true));
        status.approvals.clear();
        status.sessions.push(SessionSummary {
            support: None,
            id: 42,
            name: "Helper".into(),
            device: None,
            role: Role::Guest,
            permissions: Permissions::GUEST_DEFAULT,
            control: false,
            transport: "direct".into(),
            connected_s: 0,
            idle_s: 0,
        });
        assert!(!private_screen(Some(&status), true));
    }
}
