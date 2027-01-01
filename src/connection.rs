//! The session window's connection states (docs/reconnecting.md): what
//! the window says while it is not showing the desktop, which actions it
//! offers, and when it tries to connect again.
//!
//! Everything here is pure: the window feeds in what happened (a session
//! ended, an attempt failed, a signal arrived, the user clicked) and carries
//! out the returned [`Command`]. Attempts start on events, never on a clock,
//! except for the bounded [`Machine::fallback_at`] retry where no event can
//! tell that a host came back.
use crate::protocol::{EndReason, Refusal};
use std::time::{Duration, Instant};

/// Why a connection attempt failed, attached as `anyhow` context where the
/// failure is known (`error.context(Failure::Version)`) and read back with
/// [`failure`]. Unmarked errors count as [`Failure::Unreachable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Nothing answered (no network, no reply, the host or relay is
    /// offline), or the connection closed before the desktop began without
    /// a reason: a drop, tried again.
    Unreachable,
    /// The host said why it turned the connection away
    /// ([`crate::protocol::Refused`]).
    Refused(Refusal),
    /// This device has no usable sign-in for the desktop.
    NoSignIn,
    /// The host's address answered with another certificate than the one
    /// approved for it (reinstalled, or another computer there):
    /// `crate::direct_dial::IdentityChanged`. Never trusted on its own.
    IdentityChanged,
    /// The host runs an incompatible Teleport version.
    Version,
    /// The host cannot serve what this session asks for (codec, HDR, SSH
    /// agent forwarding, a shared stream this client cannot decode).
    Unsupported,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unreachable => "host unreachable",
            Self::Refused(refusal) => return write!(formatter, "{refusal}"),
            Self::NoSignIn => "no saved sign-in",
            Self::IdentityChanged => "the host's identity changed",
            Self::Version => "incompatible Teleport version",
            Self::Unsupported => "the host cannot serve this session as requested",
        })
    }
}

/// Marks errors that mean the session's connection was lost (as opposed to
/// a failure in this client), so the window reconnects.
#[derive(Debug, Clone, Copy)]
pub struct Lost;

impl std::fmt::Display for Lost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the connection was lost")
    }
}

/// The [`Failure`] an error was marked with, if any.
pub fn failure(error: &anyhow::Error) -> Option<Failure> {
    error.downcast_ref::<Failure>().copied()
}

/// How a running session stopped (the window stays open).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The connection dropped: network loss, host restart, relay gone.
    Dropped,
    /// The host removed this session on purpose (`Update::SessionEnded`).
    ByHost {
        reason: EndReason,
        text: Option<String>,
    },
    /// Something in this client stopped the session (decoder, display).
    Failed,
    /// The host did not serve the session as asked (it never applied the
    /// requested display and video settings).
    Unsupported,
    /// The toolbar's Reconnect.
    Requested,
    /// New stream settings that need a new connection; the status line.
    Settings(String),
}

/// Events that may mean a connection would now succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// A network interface, address or route changed (also after the
    /// computer wakes up and rejoins its network).
    NetworkChanged,
    /// The computer woke from sleep.
    SystemWake,
    /// The host's signed presence on the relay turned online.
    HostOnline,
    /// The window came back to the front.
    FocusGained,
    /// [`Machine::fallback_at`] passed.
    Fallback,
}

/// How far the current attempt got, as `connect` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// Looking for the host (direct, peer-to-peer, relay).
    Reaching,
    /// The host answered; it checks the sign-in (and may ask its owner to
    /// approve a guest).
    SigningIn,
    /// Signed in; negotiating and starting the video.
    Starting,
}

/// What the session is: fixed for the process, except that the user may
/// reconnect without SSH agent forwarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kind {
    /// Reconnect on its own (`--reconnect`).
    pub auto: bool,
    /// A single-use sign-in or ticket: it cannot connect a second time.
    pub single_use: bool,
    /// Shares the local SSH agent (`--forward-ssh-agent`).
    pub agent: bool,
}

/// What the window shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The first connection of this window.
    Connecting,
    /// Trying again after the session stopped, on its own.
    Reconnecting(Why),
    /// The connection dropped and this session does not retry on its own.
    Lost,
    /// Attempts fail without an answer.
    Unreachable,
    /// The host ended the session on purpose.
    HostEnded {
        reason: EndReason,
        text: Option<String>,
    },
    /// The host no longer accepts the saved sign-in.
    SignIn,
    /// The host's address answered with another identity than the approved
    /// one: pairing again approves the new one, knowingly.
    IdentityChanged,
    /// The host turned this device away for now: a guest not approved,
    /// no room, or a reason newer than this client.
    Declined(Refusal),
    /// A single-use sign-in was used up.
    SingleUseEnded,
    /// A session sharing the SSH agent stopped; reconnecting needs consent.
    AgentPaused,
    /// The host runs another Teleport version, or cannot serve these
    /// settings.
    Incompatible { version: bool },
    /// Something in this client stopped the session.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Dropped,
    Requested,
    Settings(String),
}

/// A button or key press on the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Connect now (Reconnect now, Try again, Reconnect).
    Retry,
    /// Reconnect and share the SSH agent again: the consent itself.
    ShareAgent,
    /// Reconnect without sharing the SSH agent.
    WithoutAgent,
    /// Send Wake-on-LAN through the saved desktop's wake info.
    Wake,
    /// Open Teleport's sign-in for this desktop.
    SignIn,
    /// Disconnect or Close: ends the window.
    Close,
    /// Back from the Disconnect confirmation.
    KeepTrying,
    /// Show or hide the technical details.
    Details,
    /// Copy the technical details.
    Copy,
}

/// What the window must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Nothing,
    /// Start a connection attempt (with SSH agent forwarding when
    /// [`Machine::agent`]).
    Attempt,
    /// Stop any attempt and close the window.
    Close,
    /// Stop any attempt, close and open the sign-in.
    SignIn,
    /// Send Wake-on-LAN; report back with [`Machine::woke`].
    Wake,
    /// Put [`Machine::detail`] on the clipboard.
    Copy,
    /// Only the view changed.
    Redraw,
}

/// The host's own words as a sentence: as written, with a full stop added
/// only if it does not end like one already.
fn sentence(text: &str) -> String {
    let text = text.trim_end();
    if text.ends_with(['.', '!', '?', '…']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}

/// Retry after the `failures`th failed attempt when no event arrives first.
///
/// Signals cover a network that changes, a computer that wakes and (with a
/// relay) a host that comes online. A host that restarts or powers on behind
/// an unchanged network sends nothing a client can observe without a relay,
/// so only this bounded back-off notices it: quickly after a blip, then at
/// most every 15 seconds.
pub fn fallback_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.saturating_sub(1).min(4)).min(Duration::from_secs(15))
}

#[derive(Debug, Clone)]
pub struct Machine {
    kind: Kind,
    state: State,
    /// Signals start attempts (otherwise only clicks do).
    auto: bool,
    /// The running attempt and how far it got.
    attempt: Option<Stage>,
    /// A signal arrived while an attempt ran: try again at once if it fails.
    pending: bool,
    /// The same, for a network change (see `network_spent`).
    pending_network: bool,
    /// A network change started the running or last attempt, and nothing
    /// else has started one since: further network changes wait for the
    /// back-off ([`Machine::fallback_at`]). Route changes come in bursts
    /// and some keep coming (VPN, container and peer-to-peer Wi-Fi
    /// interfaces), and an attempt without a network fails at once: each
    /// change starting one at once would be a stream of attempts. One
    /// change still skips the back-off, so a network that came back is
    /// used at once.
    network_spent: bool,
    /// Failed attempts in a row.
    failures: u32,
    fallback: Option<Instant>,
    confirming: bool,
    waking: bool,
    details: bool,
    detail: Option<String>,
}

impl Machine {
    /// A new window: connect at once.
    pub fn start(kind: Kind) -> (Self, Command) {
        let mut machine = Self {
            kind,
            state: State::Connecting,
            auto: kind.auto,
            attempt: None,
            pending: false,
            pending_network: false,
            network_spent: false,
            failures: 0,
            fallback: None,
            confirming: false,
            waking: false,
            details: false,
            detail: None,
        };
        let command = machine.attempt();
        (machine, command)
    }

    /// A window that cannot connect as configured (checks before
    /// connecting failed).
    pub fn blocked(kind: Kind, detail: String) -> Self {
        let mut machine = Self::start(kind).0;
        machine.state = State::Incompatible { version: false };
        machine.auto = false;
        machine.detail = Some(detail);
        machine
    }

    #[cfg(test)]
    pub fn state(&self) -> &State {
        &self.state
    }
    /// The host's identity changed: its Sign in is Pair again…
    pub fn identity_changed(&self) -> bool {
        self.state == State::IdentityChanged
    }
    /// Whether the next attempt shares the SSH agent.
    pub fn agent(&self) -> bool {
        self.kind.agent
    }
    #[cfg(test)]
    pub fn attempting(&self) -> Option<Stage> {
        self.attempt
    }
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
    #[cfg(test)]
    pub fn confirming(&self) -> bool {
        self.confirming
    }
    /// When to try again without a signal (see [`fallback_delay`]).
    pub fn fallback_at(&self) -> Option<Instant> {
        self.fallback
            .filter(|_| self.attempt.is_none() && self.auto)
    }

    fn attempt(&mut self) -> Command {
        self.attempt_by(false)
    }

    /// Start an attempt; `network`: a network change starts it.
    fn attempt_by(&mut self, network: bool) -> Command {
        if self.attempt.is_some() {
            return Command::Nothing;
        }
        self.attempt = Some(Stage::Reaching);
        self.pending = false;
        self.pending_network = false;
        self.network_spent = network;
        self.fallback = None;
        Command::Attempt
    }

    /// The running attempt got further.
    pub fn stage(&mut self, stage: Stage) -> Command {
        match self.attempt {
            Some(current) if current < stage => {
                self.attempt = Some(stage);
                Command::Redraw
            }
            _ => Command::Nothing,
        }
    }

    /// The attempt connected: the window shows the desktop again.
    pub fn connected(&mut self) {
        self.attempt = None;
        self.failures = 0;
        self.fallback = None;
        self.confirming = false;
        self.pending = false;
        self.pending_network = false;
        self.network_spent = false;
        self.details = false;
        self.detail = None;
    }

    /// The running session stopped; `detail` is the technical reason.
    pub fn ended(&mut self, ended: Ended, detail: Option<String>) -> Command {
        self.attempt = None;
        self.confirming = false;
        self.detail = detail;
        let why = match ended {
            Ended::ByHost { reason, text } => {
                self.auto = false;
                self.state = State::HostEnded { reason, text };
                return Command::Redraw;
            }
            Ended::Failed => {
                self.auto = false;
                self.state = State::Failed;
                return Command::Redraw;
            }
            Ended::Unsupported => {
                self.auto = false;
                self.state = State::Incompatible { version: false };
                return Command::Redraw;
            }
            Ended::Dropped => Why::Dropped,
            Ended::Requested => Why::Requested,
            Ended::Settings(status) => Why::Settings(status),
        };
        if self.kind.single_use {
            self.auto = false;
            self.state = State::SingleUseEnded;
            return Command::Redraw;
        }
        if self.kind.agent {
            // Sharing the agent again needs the user's word every time.
            self.auto = false;
            self.state = State::AgentPaused;
            return Command::Redraw;
        }
        self.auto = self.kind.auto;
        if why == Why::Dropped && !self.kind.auto {
            self.state = State::Lost;
            return Command::Redraw;
        }
        // The drop itself is the first signal: try at once.
        self.state = State::Reconnecting(why);
        self.attempt()
    }

    /// The running attempt failed.
    pub fn failed(&mut self, failure: Option<Failure>, detail: String, now: Instant) -> Command {
        self.attempt = None;
        self.detail = Some(detail);
        match failure.unwrap_or(Failure::Unreachable) {
            Failure::NoSignIn
            | Failure::Refused(
                Refusal::AuthRejected | Refusal::Expired | Refusal::SingleUseSpent,
            ) => {
                self.auto = false;
                self.state = if self.kind.single_use {
                    State::SingleUseEnded
                } else {
                    State::SignIn
                };
                Command::Redraw
            }
            Failure::IdentityChanged => {
                self.auto = false;
                self.state = State::IdentityChanged;
                Command::Redraw
            }
            Failure::Refused(
                refusal @ (Refusal::NotApproved
                | Refusal::Full
                | Refusal::PrivacyUnavailable
                | Refusal::HostPermission
                | Refusal::Other),
            ) => {
                self.auto = false;
                self.state = State::Declined(refusal);
                Command::Redraw
            }
            Failure::Version | Failure::Unsupported | Failure::Refused(Refusal::Unsupported) => {
                self.auto = false;
                self.state = State::Incompatible {
                    version: failure == Some(Failure::Version),
                };
                Command::Redraw
            }
            Failure::Unreachable => {
                self.failures = self.failures.saturating_add(1);
                self.state = State::Unreachable;
                if self.auto && (self.pending || (self.pending_network && !self.network_spent)) {
                    let network = !self.pending;
                    return self.attempt_by(network);
                }
                self.pending = false;
                self.pending_network = false;
                self.fallback = self.auto.then(|| now + fallback_delay(self.failures));
                Command::Redraw
            }
        }
    }

    /// Something happened that may let a connection succeed.
    pub fn signal(&mut self, signal: Signal, now: Instant) -> Command {
        if !self.auto || !self.retrying() {
            return Command::Nothing;
        }
        if signal == Signal::Fallback && self.fallback.is_none_or(|at| at > now) {
            return Command::Nothing;
        }
        let network = signal == Signal::NetworkChanged;
        if self.attempt.is_some() {
            // Not cancelled: a burst of route changes must not keep
            // restarting an attempt that may be about to succeed.
            if network {
                self.pending_network = true;
            } else {
                self.pending = true;
            }
            return Command::Nothing;
        }
        if network && self.network_spent {
            // The back-off's retry comes at `fallback_at`.
            return Command::Nothing;
        }
        self.attempt_by(network)
    }

    /// The Wake-on-LAN started by [`Command::Wake`] finished; `awake` when
    /// the host answered.
    pub fn woke(&mut self, awake: bool) -> Command {
        self.waking = false;
        if awake
            && self.attempt.is_none()
            && matches!(
                self.state,
                State::Unreachable | State::Lost | State::Reconnecting(_)
            )
        {
            // The user asked to wake it to connect: do so even without
            // automatic reconnects.
            return self.attempt();
        }
        Command::Redraw
    }

    /// Esc: back out of the confirmation, ask before giving up a session
    /// that could still resume, or close.
    pub fn escape(&mut self) -> Command {
        if self.confirming {
            self.confirming = false;
            return Command::Redraw;
        }
        if self.resumable() {
            self.confirming = true;
            return Command::Redraw;
        }
        Command::Close
    }

    pub fn act(&mut self, action: Action) -> Command {
        match action {
            Action::Retry | Action::ShareAgent | Action::WithoutAgent => {
                self.confirming = false;
                if action == Action::WithoutAgent {
                    self.kind.agent = false;
                }
                if !self.retrying() {
                    self.state = State::Reconnecting(Why::Requested);
                }
                self.auto = self.kind.auto;
                self.attempt()
            }
            Action::Wake => {
                if self.waking {
                    return Command::Nothing;
                }
                self.waking = true;
                Command::Wake
            }
            Action::SignIn => Command::SignIn,
            Action::Close => Command::Close,
            Action::KeepTrying => {
                self.confirming = false;
                Command::Redraw
            }
            Action::Details => {
                self.details = !self.details;
                Command::Redraw
            }
            Action::Copy => Command::Copy,
        }
    }

    /// States in which this window keeps trying.
    fn retrying(&self) -> bool {
        matches!(
            self.state,
            State::Connecting | State::Reconnecting(_) | State::Unreachable | State::Lost
        )
    }

    /// Closing would give up a session that may still come back.
    fn resumable(&self) -> bool {
        self.attempt.is_some() || (self.auto && self.retrying())
    }

    /// The card for the current state.
    pub fn view(&self, context: &Context) -> View {
        let name = context.name.as_str();
        if self.confirming {
            // The first connection has nothing to resume yet.
            let (title, body, stop) = if self.state == State::Connecting {
                (
                    format!("Stop connecting to {name}?"),
                    "Teleport is still connecting. Stopping closes this window.",
                    "Stop",
                )
            } else {
                (
                    format!("Disconnect from {name}?"),
                    "Teleport is still trying to reconnect. Disconnecting closes this window.",
                    "Disconnect",
                )
            };
            return View {
                tone: Tone::Attention,
                title,
                body: vec![body.into()],
                tips: Vec::new(),
                status: None,
                progress: None,
                buttons: vec![
                    Button::primary(Action::Close, stop),
                    Button::new(Action::KeepTrying, "Keep trying"),
                ],
                detail: None,
            };
        }
        let mut tone = Tone::Working;
        let mut tips = Vec::new();
        let mut buttons = Vec::new();
        let retry_label = if self.attempt.is_some() {
            None
        } else {
            Some("Try again")
        };
        let (title, body) = match &self.state {
            State::Connecting => (
                format!("Connecting to {name}…"),
                "Setting up a secure connection.".to_owned(),
            ),
            State::Reconnecting(why) => (
                format!("Reconnecting to {name}…"),
                match why {
                    Why::Dropped => format!(
                        "The connection dropped. Teleport reconnects as soon as the network and {name} are back, with the same settings."
                    ),
                    Why::Requested => "Starting a new connection, as you asked.".to_owned(),
                    Why::Settings(status) => status.clone(),
                },
            ),
            State::Lost => {
                tone = Tone::Attention;
                (
                    format!("Lost the connection to {name}"),
                    "The network or the host dropped the connection. Reconnect when you are ready; your settings are kept.".to_owned(),
                )
            }
            State::Unreachable => {
                tone = Tone::Attention;
                tips = vec![
                    format!("Is {name} turned on and awake?"),
                    "Are this device and the host connected to the internet or the same network?"
                        .to_owned(),
                ];
                if context.relay {
                    tips.push("Teleport also tries through your relay.".to_owned());
                } else {
                    tips.push(
                        "Is a firewall blocking UDP port 4443 on the host's network?".to_owned(),
                    );
                }
                (
                    format!("Can't reach {name}"),
                    if self.auto {
                        "Teleport keeps trying and reconnects as soon as it answers.".to_owned()
                    } else {
                        "Nothing answered at the desktop's address.".to_owned()
                    },
                )
            }
            State::HostEnded { reason, text } => {
                tone = Tone::Ended;
                let why = match (reason, text) {
                    (_, Some(text)) => sentence(text),
                    (EndReason::ByHost, None) => {
                        format!("Someone at {name} disconnected this session.")
                    }
                    (EndReason::Idle, None) => "The session was idle for too long.".to_owned(),
                    (EndReason::OwnerLeft, None) => {
                        "The host's owner left, so guests were disconnected.".to_owned()
                    }
                    (EndReason::HostStopping, None) => format!("{name} stopped sharing."),
                    (EndReason::AccountChanged, None) => format!(
                        "The Teleport account on {name} changed, so this device needs to sign in again."
                    ),
                    (EndReason::Revoked, None) => {
                        format!("This device's access to {name} was removed.")
                    }
                    (EndReason::PrivacyStopped, None) => format!(
                        "{name} requires privacy mode and its screen stopped being blanked, so it ended the session to keep it private."
                    ),
                    (EndReason::Unsupported | EndReason::Other, None) => {
                        "The host closed this session.".to_owned()
                    }
                };
                (
                    format!("{name} ended the session"),
                    format!("{why} Teleport won't reconnect on its own."),
                )
            }
            State::SignIn => {
                tone = Tone::Attention;
                (
                    format!("Sign in to {name} again"),
                    format!(
                        "{name} didn't accept the saved sign-in: it was removed, replaced or has expired on the host."
                    ),
                )
            }
            State::IdentityChanged => {
                tone = Tone::Attention;
                (
                    format!("{name}'s identity changed"),
                    format!(
                        "Something answered at {name}'s address, but not with the identity this device approved. If {name} was reinstalled or reset, pair again to approve its new identity. Until then Teleport doesn't connect, to keep this device safe."
                    ),
                )
            }
            State::Declined(Refusal::HostPermission) => {
                tone = Tone::Attention;
                (
                    format!("{name} can't be shared yet"),
                    format!(
                        "Screen Recording isn't allowed on {name}. Someone at {name} must allow it in Teleport → Settings → This Mac, then try again."
                    ),
                )
            }
            State::Declined(refusal) => {
                tone = Tone::Attention;
                (
                    format!("{name} didn't let this device in"),
                    match refusal {
                        Refusal::NotApproved => format!(
                            "Someone at {name} declined the request, or nobody answered it in time. Ask them, then try again."
                        ),
                        Refusal::Full => format!(
                            "{name} has no room for another session right now. Try again when someone leaves."
                        ),
                        Refusal::PrivacyUnavailable => format!(
                            "{name} only allows sessions while its screen is black (privacy mode), and it could not blank its screen. Someone at {name} can check its displays, or its owner can change the Privacy mode setting; then try again. Details says why."
                        ),
                        _ => format!("{name} turned the connection away. Details says why."),
                    },
                )
            }
            State::SingleUseEnded => {
                tone = Tone::Ended;
                (
                    "This one-time session has ended".to_owned(),
                    format!(
                        "A one-time sign-in works for a single connection, so Teleport can't resume it. Sign in again to start a new session with {name}."
                    ),
                )
            }
            State::AgentPaused => {
                tone = Tone::Attention;
                (
                    "SSH agent sharing paused".to_owned(),
                    format!(
                        "The session with {name} stopped. Teleport doesn't share your SSH agent with a new connection unless you say so."
                    ),
                )
            }
            State::Incompatible { version: true } => {
                tone = Tone::Attention;
                (
                    format!("Update Teleport to connect to {name}"),
                    format!(
                        "{name} runs a different version of Teleport. Update Teleport on this device and on {name}, then try again."
                    ),
                )
            }
            State::Incompatible { version: false } => {
                tone = Tone::Attention;
                (
                    format!("{name} can't stream with these settings"),
                    "Choose other stream settings (codec, HDR or SSH agent sharing) in Teleport, or update the host, then try again. Details says which setting.".to_owned(),
                )
            }
            State::Failed => {
                tone = Tone::Attention;
                (
                    "The session stopped".to_owned(),
                    "Something on this device stopped the session (video or display). Reconnecting usually fixes it.".to_owned(),
                )
            }
        };
        let retrying_view = matches!(
            self.state,
            State::Connecting | State::Reconnecting(_) | State::Unreachable | State::Lost
        );
        match &self.state {
            State::Connecting => buttons.push(Button::new(Action::Close, "Cancel")),
            State::Reconnecting(_) | State::Unreachable | State::Lost => {
                if self.attempt.is_none() {
                    buttons.push(Button::primary(
                        Action::Retry,
                        if self.state == State::Unreachable {
                            "Try again"
                        } else {
                            "Reconnect now"
                        },
                    ));
                }
                if context.wake {
                    buttons.push(Button::new(Action::Wake, &format!("Wake {}", short(name))));
                }
                buttons.push(Button::new(Action::Close, "Disconnect"));
            }
            State::HostEnded {
                reason: EndReason::AccountChanged | EndReason::Revoked,
                ..
            } => {
                buttons.push(Button::primary(Action::SignIn, "Sign in…"));
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::HostEnded { .. } | State::Failed => {
                buttons.push(Button::primary(Action::Retry, "Reconnect"));
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::Declined(_) => {
                if let Some(label) = retry_label {
                    buttons.push(Button::primary(Action::Retry, label));
                }
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::SignIn => {
                buttons.push(Button::primary(Action::SignIn, "Sign in…"));
                if let Some(label) = retry_label {
                    buttons.push(Button::new(Action::Retry, label));
                }
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::IdentityChanged => {
                buttons.push(Button::primary(Action::SignIn, "Pair again…"));
                if let Some(label) = retry_label {
                    buttons.push(Button::new(Action::Retry, label));
                }
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::SingleUseEnded => {
                buttons.push(Button::primary(Action::SignIn, "Sign in again…"));
                buttons.push(Button::new(Action::Close, "Close"));
            }
            State::AgentPaused => {
                buttons.push(Button::primary(
                    Action::ShareAgent,
                    "Reconnect and share agent",
                ));
                buttons.push(Button::new(Action::WithoutAgent, "Reconnect without it"));
                buttons.push(Button::new(Action::Close, "Disconnect"));
            }
            State::Incompatible { .. } => {
                if let Some(label) = retry_label {
                    buttons.push(Button::primary(Action::Retry, label));
                }
                buttons.push(Button::new(Action::Close, "Close"));
            }
        }
        if self.attempt.is_some() {
            buttons.retain(|button| {
                !matches!(
                    button.action,
                    Action::Retry | Action::ShareAgent | Action::WithoutAgent | Action::SignIn
                )
            });
        }
        // While an attempt runs only the way out is left; Enter does not
        // press it.
        if !buttons.iter().any(|button| button.primary)
            && let Some(first) = buttons.first_mut()
            && first.action != Action::Close
        {
            first.primary = true;
        }
        let status = if self.waking {
            Some(format!("Waking {name}… Teleport connects when it answers."))
        } else if self.attempt.is_some() {
            None
        } else if retrying_view && self.auto {
            Some(if context.relay {
                format!("Waiting for the network or for {name} to come online.")
            } else {
                format!("Waiting for the network or for {name} to answer.")
            })
        } else {
            None
        };
        View {
            tone,
            title,
            body: vec![body],
            tips,
            status,
            progress: self.attempt,
            buttons,
            detail: self
                .detail
                .as_ref()
                .map(|detail| (detail.clone(), self.details)),
        }
    }
}

/// A long desktop name, shortened for a button.
fn short(name: &str) -> String {
    if name.chars().count() <= 18 {
        name.to_owned()
    } else {
        format!("{}…", name.chars().take(17).collect::<String>())
    }
}

/// What the card needs to know about the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The desktop's name (`--title`) or address.
    pub name: String,
    /// The saved desktop has wake information.
    pub wake: bool,
    /// The session may go through a relay.
    pub relay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Connecting or reconnecting on its own.
    Working,
    /// Needs the user.
    Attention,
    /// Over; the user may start again.
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Button {
    pub action: Action,
    pub label: String,
    pub primary: bool,
}

impl Button {
    fn new(action: Action, label: &str) -> Self {
        Self {
            action,
            label: label.to_owned(),
            primary: false,
        }
    }
    fn primary(action: Action, label: &str) -> Self {
        Self {
            primary: true,
            ..Self::new(action, label)
        }
    }
}

/// The card's content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct View {
    pub tone: Tone,
    pub title: String,
    pub body: Vec<String>,
    /// What to check, as a short list.
    pub tips: Vec<String>,
    /// What Teleport is waiting for.
    pub status: Option<String>,
    /// The running attempt's progress.
    pub progress: Option<Stage>,
    /// Buttons in order of importance; exactly one is primary.
    pub buttons: Vec<Button>,
    /// The technical reason, and whether it is shown.
    pub detail: Option<(String, bool)>,
}

impl View {
    /// The button Enter presses.
    pub fn primary(&self) -> Option<Action> {
        self.buttons
            .iter()
            .find(|button| button.primary)
            .map(|button| button.action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTO: Kind = Kind {
        auto: true,
        single_use: false,
        agent: false,
    };

    fn context() -> Context {
        Context {
            name: "Studio".into(),
            wake: false,
            relay: false,
        }
    }

    fn connected(kind: Kind) -> Machine {
        let (mut machine, command) = Machine::start(kind);
        assert_eq!(command, Command::Attempt);
        machine.connected();
        machine
    }

    #[test]
    fn a_drop_reconnects_at_once_and_keeps_the_window() {
        let mut machine = connected(AUTO);
        assert_eq!(machine.ended(Ended::Dropped, None), Command::Attempt);
        assert_eq!(machine.state(), &State::Reconnecting(Why::Dropped));
        let view = machine.view(&context());
        assert_eq!(view.title, "Reconnecting to Studio…");
        assert_eq!(view.progress, Some(Stage::Reaching));
        // While it tries, Disconnect is the only way out, and asks first.
        assert_eq!(view.primary(), None);
        assert_eq!(machine.escape(), Command::Redraw);
        assert!(machine.confirming());
        assert_eq!(machine.view(&context()).primary(), Some(Action::Close));
        assert_eq!(machine.escape(), Command::Redraw);
        assert!(!machine.confirming());
        assert_eq!(machine.act(Action::Close), Command::Close);
    }

    #[test]
    fn signals_start_attempts_and_bursts_do_not_restart_them() {
        let now = Instant::now();
        let mut machine = connected(AUTO);
        machine.ended(Ended::Dropped, None);
        // A route change during the attempt is remembered, not acted on.
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            Command::Nothing
        );
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            Command::Nothing
        );
        // ...and retried as soon as that attempt fails.
        assert_eq!(
            machine.failed(Some(Failure::Unreachable), "no answer".into(), now),
            Command::Attempt
        );
        assert_eq!(
            machine.failed(None, "no answer".into(), now),
            Command::Redraw
        );
        assert_eq!(machine.state(), &State::Unreachable);
        for signal in [Signal::SystemWake, Signal::HostOnline, Signal::FocusGained] {
            assert_eq!(machine.signal(signal, now), Command::Attempt, "{signal:?}");
            machine.failed(None, "no answer".into(), now);
        }
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            Command::Attempt
        );
    }

    /// Routes that keep changing (a VPN, containers, peer-to-peer Wi-Fi)
    /// while attempts fail at once: one change skips the back-off, the
    /// rest wait for it, so the churn yields a bounded number of attempts
    /// instead of one per change.
    #[test]
    fn route_churn_does_not_become_a_stream_of_attempts() {
        let now = Instant::now();
        let mut machine = connected(AUTO);
        machine.ended(Ended::Dropped, None);
        machine.failed(None, "no route".into(), now);
        let mut attempts = 0;
        for _ in 0..100 {
            if machine.signal(Signal::NetworkChanged, now) == Command::Attempt {
                attempts += 1;
                // A change during the failing attempt, as churn does.
                machine.signal(Signal::NetworkChanged, now);
                machine.failed(None, "no route".into(), now);
            }
        }
        assert_eq!(attempts, 1);
        // The back-off's retry still comes, and after it one change again
        // goes at once.
        let due = machine.fallback_at().expect("backing off");
        assert_eq!(machine.signal(Signal::Fallback, due), Command::Attempt);
        machine.failed(None, "no route".into(), due);
        assert_eq!(
            machine.signal(Signal::NetworkChanged, due),
            Command::Attempt
        );
        machine.failed(None, "no route".into(), due);
        assert_eq!(
            machine.signal(Signal::NetworkChanged, due),
            Command::Nothing
        );
        // Other signals are not held back by it.
        assert_eq!(machine.signal(Signal::HostOnline, due), Command::Attempt);
    }

    #[test]
    fn the_fallback_only_fires_when_due_and_backs_off() {
        let now = Instant::now();
        let mut machine = connected(AUTO);
        machine.ended(Ended::Dropped, None);
        machine.failed(None, "x".into(), now);
        let due = machine.fallback_at().unwrap();
        assert_eq!(due, now + Duration::from_secs(1));
        assert_eq!(machine.signal(Signal::Fallback, now), Command::Nothing);
        assert_eq!(machine.signal(Signal::Fallback, due), Command::Attempt);
        assert_eq!(machine.fallback_at(), None, "no timer while attempting");
        let delays: Vec<u64> = (1..=7).map(|n| fallback_delay(n).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 15, 15, 15]);
    }

    #[test]
    fn without_reconnect_only_the_user_starts_attempts() {
        let now = Instant::now();
        let manual = Kind {
            auto: false,
            ..AUTO
        };
        let mut machine = connected(manual);
        assert_eq!(machine.ended(Ended::Dropped, None), Command::Redraw);
        assert_eq!(machine.state(), &State::Lost);
        assert_eq!(
            machine.signal(Signal::NetworkChanged, now),
            Command::Nothing
        );
        assert_eq!(machine.fallback_at(), None);
        // Nothing would resume: Esc closes without asking.
        assert_eq!(machine.clone().escape(), Command::Close);
        let view = machine.view(&context());
        assert_eq!(view.primary(), Some(Action::Retry));
        assert_eq!(machine.act(Action::Retry), Command::Attempt);
        machine.failed(None, "x".into(), now);
        assert_eq!(machine.fallback_at(), None);
        assert_eq!(machine.signal(Signal::HostOnline, now), Command::Nothing);
        // Waking the host on request connects once it answers.
        assert_eq!(machine.act(Action::Wake), Command::Wake);
        assert_eq!(machine.act(Action::Wake), Command::Nothing);
        assert_eq!(machine.woke(true), Command::Attempt);
    }

    #[test]
    fn the_host_ending_the_session_is_respected() {
        let now = Instant::now();
        let mut machine = connected(AUTO);
        let command = machine.ended(
            Ended::ByHost {
                reason: EndReason::Idle,
                text: Some("Disconnected after 30 minutes without input".into()),
            },
            None,
        );
        assert_eq!(command, Command::Redraw);
        for signal in [Signal::NetworkChanged, Signal::HostOnline, Signal::Fallback] {
            assert_eq!(machine.signal(signal, now), Command::Nothing);
        }
        let view = machine.view(&context());
        assert_eq!(view.title, "Studio ended the session");
        assert_eq!(
            view.body[0],
            "Disconnected after 30 minutes without input. Teleport won't reconnect on its own."
        );
        assert_eq!(machine.escape(), Command::Close);
        assert_eq!(machine.act(Action::Retry), Command::Attempt);
        assert_eq!(machine.state(), &State::Reconnecting(Why::Requested));
    }

    /// The host's words are shown as written: a full stop only where one
    /// is missing, nothing inside them changed.
    #[test]
    fn the_hosts_words_are_kept_as_written() {
        for (text, shown) in [
            ("Back at 10", "Back at 10."),
            ("Updating to v1..2.", "Updating to v1..2."),
            ("Back soon...", "Back soon..."),
            ("Maintenance!", "Maintenance!"),
        ] {
            let mut machine = connected(AUTO);
            machine.ended(
                Ended::ByHost {
                    reason: EndReason::ByHost,
                    text: Some(text.into()),
                },
                None,
            );
            assert_eq!(
                machine.view(&context()).body[0],
                format!("{shown} Teleport won't reconnect on its own.")
            );
        }
    }

    /// Esc while the very first connection is being made: there is
    /// nothing to reconnect yet, and the card does not say so.
    #[test]
    fn stopping_the_first_connection_does_not_mention_reconnecting() {
        let (mut machine, _) = Machine::start(AUTO);
        assert_eq!(machine.escape(), Command::Redraw);
        let view = machine.view(&context());
        assert_eq!(view.title, "Stop connecting to Studio?");
        assert!(!view.body[0].contains("reconnect"), "{}", view.body[0]);
        assert_eq!(view.buttons[0].label, "Stop");
        let mut machine = connected(AUTO);
        machine.ended(Ended::Dropped, None);
        machine.escape();
        assert_eq!(machine.view(&context()).title, "Disconnect from Studio?");
    }

    /// A host that never applied the requested settings: the card says the
    /// host can't stream them, not that this device failed.
    #[test]
    fn settings_the_host_never_applied_are_the_hosts_not_this_device() {
        let mut machine = connected(AUTO);
        assert_eq!(
            machine.ended(Ended::Unsupported, Some("not applied".into())),
            Command::Redraw
        );
        assert_eq!(machine.state(), &State::Incompatible { version: false });
        let view = machine.view(&context());
        assert!(!view.body[0].contains("this device"), "{}", view.body[0]);
        assert_eq!(view.primary(), Some(Action::Retry));
    }

    #[test]
    fn every_host_end_reason_stops_reconnects_with_a_way_back() {
        let now = Instant::now();
        for (reason, primary, says) in [
            (
                EndReason::ByHost,
                Action::Retry,
                "Someone at Studio disconnected",
            ),
            (EndReason::Idle, Action::Retry, "idle for too long"),
            (EndReason::OwnerLeft, Action::Retry, "owner left"),
            (
                EndReason::HostStopping,
                Action::Retry,
                "Studio stopped sharing.",
            ),
            (
                EndReason::AccountChanged,
                Action::SignIn,
                "needs to sign in again",
            ),
            (
                EndReason::Revoked,
                Action::SignIn,
                "access to Studio was removed",
            ),
            (
                EndReason::PrivacyStopped,
                Action::Retry,
                "stopped being blanked",
            ),
            (EndReason::Unsupported, Action::Retry, "closed this session"),
            (EndReason::Other, Action::Retry, "closed this session"),
        ] {
            let mut machine = connected(AUTO);
            machine.ended(Ended::ByHost { reason, text: None }, None);
            assert_eq!(machine.state(), &State::HostEnded { reason, text: None });
            for signal in [
                Signal::NetworkChanged,
                Signal::SystemWake,
                Signal::HostOnline,
                Signal::FocusGained,
                Signal::Fallback,
            ] {
                assert_eq!(machine.signal(signal, now), Command::Nothing, "{reason:?}");
            }
            let view = machine.view(&context());
            assert!(view.body[0].contains(says), "{reason:?}: {}", view.body[0]);
            assert_eq!(view.primary(), Some(primary), "{reason:?}");
        }
    }

    #[test]
    fn failures_map_to_states() {
        let now = Instant::now();
        let cases = [
            // Only a typed refusal asks for a sign-in.
            (
                Some(Failure::Refused(Refusal::AuthRejected)),
                AUTO,
                State::SignIn,
            ),
            (
                Some(Failure::Refused(Refusal::Expired)),
                AUTO,
                State::SignIn,
            ),
            (
                Some(Failure::Refused(Refusal::SingleUseSpent)),
                AUTO,
                State::SignIn,
            ),
            (Some(Failure::NoSignIn), AUTO, State::SignIn),
            (
                Some(Failure::Refused(Refusal::SingleUseSpent)),
                Kind {
                    single_use: true,
                    ..AUTO
                },
                State::SingleUseEnded,
            ),
            (
                Some(Failure::Refused(Refusal::AuthRejected)),
                Kind {
                    single_use: true,
                    ..AUTO
                },
                State::SingleUseEnded,
            ),
            (
                Some(Failure::Refused(Refusal::NotApproved)),
                AUTO,
                State::Declined(Refusal::NotApproved),
            ),
            (
                Some(Failure::Refused(Refusal::Full)),
                AUTO,
                State::Declined(Refusal::Full),
            ),
            (
                Some(Failure::Refused(Refusal::PrivacyUnavailable)),
                AUTO,
                State::Declined(Refusal::PrivacyUnavailable),
            ),
            (
                Some(Failure::Refused(Refusal::HostPermission)),
                AUTO,
                State::Declined(Refusal::HostPermission),
            ),
            (
                Some(Failure::Refused(Refusal::Other)),
                AUTO,
                State::Declined(Refusal::Other),
            ),
            (
                Some(Failure::Refused(Refusal::Unsupported)),
                AUTO,
                State::Incompatible { version: false },
            ),
            (
                Some(Failure::Version),
                AUTO,
                State::Incompatible { version: true },
            ),
            (
                Some(Failure::Unsupported),
                AUTO,
                State::Incompatible { version: false },
            ),
            (Some(Failure::Unreachable), AUTO, State::Unreachable),
            (None, AUTO, State::Unreachable),
        ];
        for (failure, kind, state) in cases {
            let (mut machine, _) = Machine::start(kind);
            machine.failed(failure, "detail".into(), now);
            assert_eq!(machine.state(), &state, "{failure:?}");
            let view = machine.view(&context());
            assert_eq!(view.detail, Some(("detail".into(), false)));
            assert_eq!(
                view.buttons.iter().filter(|button| button.primary).count(),
                1,
                "{state:?}"
            );
            if state != State::Unreachable {
                assert_eq!(
                    machine.signal(Signal::NetworkChanged, now),
                    Command::Nothing
                );
            }
        }
    }

    #[test]
    fn errors_carry_their_failure_through_context() {
        let error = anyhow::anyhow!("expired")
            .context(Failure::Refused(Refusal::Expired))
            .context("the host refused this session");
        assert_eq!(failure(&error), Some(Failure::Refused(Refusal::Expired)));
        assert_eq!(failure(&anyhow::anyhow!("other")), None);
    }

    #[test]
    fn single_use_and_agent_sessions_are_not_resumed_on_their_own() {
        let mut ticket = connected(Kind {
            single_use: true,
            ..AUTO
        });
        assert_eq!(ticket.ended(Ended::Dropped, None), Command::Redraw);
        assert_eq!(ticket.state(), &State::SingleUseEnded);
        assert_eq!(ticket.view(&context()).primary(), Some(Action::SignIn));

        let mut agent = connected(Kind {
            agent: true,
            ..AUTO
        });
        assert_eq!(agent.ended(Ended::Requested, None), Command::Redraw);
        assert_eq!(agent.state(), &State::AgentPaused);
        assert_eq!(
            agent.signal(Signal::NetworkChanged, Instant::now()),
            Command::Nothing
        );
        let view = agent.view(&context());
        assert_eq!(view.primary(), Some(Action::ShareAgent));
        // Clicking it is the consent; the other button drops the agent.
        let mut consent = agent.clone();
        assert_eq!(consent.act(Action::ShareAgent), Command::Attempt);
        assert!(consent.agent());
        assert_eq!(agent.act(Action::WithoutAgent), Command::Attempt);
        assert!(!agent.agent());
    }

    #[test]
    fn settings_and_requested_reconnects_say_why() {
        let mut machine = connected(Kind {
            auto: false,
            ..AUTO
        });
        assert_eq!(
            machine.ended(Ended::Settings("Applying H.265".into()), None),
            Command::Attempt
        );
        let view = machine.view(&context());
        assert_eq!(view.body[0], "Applying H.265");
        machine.connected();
        assert_eq!(
            machine.ended(Ended::Failed, Some("decoder".into())),
            Command::Redraw
        );
        assert_eq!(machine.view(&context()).primary(), Some(Action::Retry));
    }

    #[test]
    fn progress_only_moves_forward() {
        let (mut machine, _) = Machine::start(AUTO);
        assert_eq!(machine.stage(Stage::SigningIn), Command::Redraw);
        assert_eq!(machine.stage(Stage::Reaching), Command::Nothing);
        assert_eq!(machine.stage(Stage::Starting), Command::Redraw);
        assert_eq!(machine.attempting(), Some(Stage::Starting));
        machine.connected();
        assert_eq!(machine.stage(Stage::Starting), Command::Nothing);
    }

    #[test]
    fn wake_is_offered_only_with_wake_information() {
        let mut machine = connected(AUTO);
        machine.ended(Ended::Dropped, None);
        machine.failed(None, "x".into(), Instant::now());
        let with_wake = Context {
            wake: true,
            ..context()
        };
        let labels = |view: View| -> Vec<String> {
            view.buttons
                .into_iter()
                .map(|button| button.label)
                .collect()
        };
        assert_eq!(
            labels(machine.view(&with_wake)),
            ["Try again", "Wake Studio", "Disconnect"]
        );
        assert_eq!(
            labels(machine.view(&context())),
            ["Try again", "Disconnect"]
        );
    }
}
