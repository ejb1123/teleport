//! Why the host stopped, in a form the app can act on, and what macOS lets
//! it do. The host says so over the agent's ready pipe; the agent passes it
//! on to the daemon, whose state carries it (`State::host_error`,
//! `State::permissions`) to the app, which shows plain words and the one
//! action that fixes it.
use serde::{Deserialize, Serialize};

/// What went wrong, as far as the host could tell.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Problem {
    /// The listen port is taken by another program. `port`: the one that
    /// was asked for (the agent fills it in from `--listen`).
    PortInUse {
        #[serde(default)]
        port: Option<u16>,
    },
    /// The account database (`access.json`) cannot be read or is damaged.
    AccountDamaged,
    /// Another host (started by hand) holds this computer's account.
    AccountBusy,
    /// macOS does not let Teleport record the screen.
    ScreenRecording,
    /// The desktop refused or cancelled screen sharing (Linux portal).
    ScreenSharingRefused,
    /// The host crashed again and again right after it started.
    CrashLoop,
    /// Anything else; `HostError::detail` says what. Also what a newer
    /// agent's kinds read as here.
    #[default]
    #[serde(other)]
    Other,
}

/// The host's last error: its kind, and the text for "Details".
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct HostError {
    #[serde(default)]
    pub problem: Problem,
    /// The error as the host logged it, for the details.
    #[serde(default)]
    pub detail: String,
}

/// The longest detail passed on (the daemon's frames are small).
const MAX_DETAIL: usize = 2000;

impl HostError {
    /// Classify an error the host stopped with. Typed where the error
    /// carries a type (an `io::Error` in the chain), by its words where
    /// only those survive.
    pub fn from_error(error: &anyhow::Error) -> Self {
        let mut detail = format!("{error:#}");
        if detail.len() > MAX_DETAIL {
            let mut end = MAX_DETAIL;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
        }
        let io = |kind| {
            error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                .any(|cause| cause.kind() == kind)
        };
        let text = detail.to_lowercase();
        let problem =
            if io(std::io::ErrorKind::AddrInUse) || text.contains("address already in use") {
                Problem::PortInUse { port: None }
            } else if text.contains("another direct host is using this identity") {
                Problem::AccountBusy
            } else if text.contains("access database") || text.contains("access.json") {
                Problem::AccountDamaged
            } else if text.contains("screen recording") || text.contains("record its screen") {
                Problem::ScreenRecording
            } else if text.contains("portal")
                && (text.contains("cancel") || text.contains("denied") || text.contains("refused"))
            {
                Problem::ScreenSharingRefused
            } else {
                Problem::Other
            };
        Self { problem, detail }
    }

    /// The port `--listen ADDRESS` in `arguments` names, for
    /// [`Problem::PortInUse`].
    pub fn with_port_from(mut self, arguments: &[String]) -> Self {
        if let Problem::PortInUse { port: None } = self.problem {
            let port = listen_port(arguments).or(Some(DEFAULT_PORT));
            self.problem = Problem::PortInUse { port };
        }
        self
    }
}

/// The host's port unless `--listen` says otherwise.
pub const DEFAULT_PORT: u16 = 4443;

/// The port of `--listen ADDRESS` (or `--listen=ADDRESS`).
pub fn listen_port(arguments: &[String]) -> Option<u16> {
    let address = arguments.iter().enumerate().find_map(|(index, argument)| {
        if argument == "--listen" {
            arguments.get(index + 1).map(String::as_str)
        } else {
            argument.strip_prefix("--listen=")
        }
    })?;
    address
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|a| a.port())
}

/// What macOS lets the host do (Privacy & Security), as the host itself
/// sees it: the service's host is what macOS asks about, which need not be
/// the same program as the app showing it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    /// Screen Recording.
    pub screen_recording: bool,
    /// Accessibility (posting keyboard and mouse events).
    pub control: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sorted_into_what_the_app_can_fix() {
        let in_use = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::AddrInUse))
            .context("bind the QUIC socket");
        assert_eq!(
            HostError::from_error(&in_use).problem,
            Problem::PortInUse { port: None }
        );
        let words = anyhow::anyhow!("failed to bind: Address already in use (os error 48)");
        let listen: Vec<String> = ["--listen", "0.0.0.0:5000"].map(String::from).to_vec();
        assert_eq!(
            HostError::from_error(&words)
                .with_port_from(&listen)
                .problem,
            Problem::PortInUse { port: Some(5000) }
        );
        assert_eq!(
            HostError::from_error(&words).with_port_from(&[]).problem,
            Problem::PortInUse { port: Some(4443) }
        );
        let damaged = anyhow::anyhow!("expected value at line 1 column 1")
            .context("invalid access database /x/access.json");
        assert_eq!(
            HostError::from_error(&damaged).problem,
            Problem::AccountDamaged
        );
        assert!(HostError::from_error(&damaged).detail.contains("line 1"));
        let busy = anyhow::anyhow!("another direct host is using this identity");
        assert_eq!(HostError::from_error(&busy).problem, Problem::AccountBusy);
        let other = anyhow::anyhow!("something else");
        assert_eq!(HostError::from_error(&other).problem, Problem::Other);
        let long = anyhow::anyhow!("é".repeat(MAX_DETAIL));
        assert!(HostError::from_error(&long).detail.len() <= MAX_DETAIL);
    }

    #[test]
    fn kinds_from_a_newer_agent_read_as_other() {
        let error: HostError =
            serde_json::from_str(r#"{"problem":{"kind":"from_the_future"},"detail":"x"}"#).unwrap();
        assert_eq!(error.problem, Problem::Other);
        let error: HostError = serde_json::from_str("{}").unwrap();
        assert_eq!(error, HostError::default());
        let port = serde_json::to_string(&Problem::PortInUse { port: Some(1) }).unwrap();
        assert_eq!(port, r#"{"kind":"port_in_use","port":1}"#);
    }

    #[test]
    fn the_listen_port_is_read_from_the_arguments() {
        let arguments = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            listen_port(&arguments(&["--input", "--listen", "127.0.0.1:4500"])),
            Some(4500)
        );
        assert_eq!(listen_port(&arguments(&["--listen=[::]:4600"])), Some(4600));
        assert_eq!(listen_port(&arguments(&["--listen"])), None);
    }
}
