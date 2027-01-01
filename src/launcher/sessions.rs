//! The launcher's running desktop sessions: one `teleport client` process per
//! saved desktop, keyed by the desktop's address.
use anyhow::{Context, Result};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    process::Child,
    sync::mpsc::Receiver,
};

/// One running `teleport client` process.
pub(super) struct Session {
    process: Child,
    progress: Receiver<String>,
    /// The single-use sign-in kept for this session only. It is deleted when
    /// the session ends, and the session ends when the launcher closes.
    ephemeral: Option<tempfile::TempDir>,
    label: String,
    status: String,
    connected: bool,
}

/// A session that ended, by itself or through [`Sessions::stop`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ended {
    pub address: String,
    pub label: String,
    pub success: bool,
    /// The session used a single-use sign-in (now deleted).
    pub single_use: bool,
    /// The session window asked to sign in to the desktop again
    /// (`crate::client::SIGN_IN_EXIT`).
    pub sign_in: bool,
    /// ...because the desktop's identity changed: Pair again…
    /// (`crate::client::PAIR_AGAIN_EXIT`).
    pub pair_again: bool,
}

/// A status line from one session's client output.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Progress {
    pub address: String,
    pub label: String,
    pub message: String,
}

fn progress_message(line: &str) -> Option<&'static str> {
    if !line.contains("desktop connected") {
        return None;
    }
    Some(
        if line.contains("path=relay") || line.contains("path=\"relay\"") {
            "Connected through the relay (end-to-end encrypted). Your native desktop is ready."
        } else {
            "Connected. Your native desktop is ready."
        },
    )
}

#[derive(Default)]
pub(super) struct Sessions(BTreeMap<String, Session>);

impl Sessions {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn contains(&self, address: &str) -> bool {
        self.0.contains_key(address)
    }
    /// `Some(true)` once the desktop's session reported a connection,
    /// `Some(false)` while it is still connecting, `None` without a session.
    pub fn connected(&self, address: &str) -> Option<bool> {
        self.0.get(address).map(|session| session.connected)
    }
    /// The latest status of the desktop's session.
    pub fn status(&self, address: &str) -> Option<&str> {
        self.0.get(address).map(|session| session.status.as_str())
    }
    /// Track a freshly spawned client (its stdout piped) for `address`.
    /// A desktop has at most one session: a second one is refused and killed.
    pub fn start(
        &mut self,
        address: &str,
        label: &str,
        mut process: Child,
        ephemeral: Option<tempfile::TempDir>,
    ) -> Result<()> {
        if self.contains(address) {
            let _ = process.kill();
            let _ = process.wait();
            anyhow::bail!("{label} already has a session");
        }
        let output = match process.stdout.take().context("missing client output") {
            Ok(output) => output,
            Err(error) => {
                let _ = process.kill();
                let _ = process.wait();
                return Err(error);
            }
        };
        let (sender, progress) = std::sync::mpsc::sync_channel(16);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                println!("{line}");
                if let Some(message) = progress_message(&line) {
                    let _ = sender.try_send(message.to_owned());
                }
            }
        });
        self.0.insert(
            address.to_owned(),
            Session {
                process,
                progress,
                ephemeral,
                label: label.to_owned(),
                status: "Connecting with the saved host identity...".into(),
                connected: false,
            },
        );
        Ok(())
    }
    /// Collect new status lines and the sessions that ended since last poll.
    pub fn poll(&mut self) -> Result<(Vec<Progress>, Vec<Ended>)> {
        let mut progress = Vec::new();
        let mut exited = Vec::new();
        for (address, session) in &mut self.0 {
            while let Ok(message) = session.progress.try_recv() {
                session.connected = true;
                session.status.clone_from(&message);
                progress.push(Progress {
                    address: address.clone(),
                    label: session.label.clone(),
                    message,
                });
            }
            if let Some(exit) = session.process.try_wait()? {
                exited.push((address.clone(), exit.success(), exit.code()));
            }
        }
        let ended = exited
            .into_iter()
            .filter_map(|(address, success, code)| {
                let session = self.0.remove(&address)?;
                Some(Ended {
                    label: session.label,
                    single_use: session.ephemeral.is_some(),
                    address,
                    success,
                    sign_in: code == Some(crate::client::SIGN_IN_EXIT),
                    pair_again: code == Some(crate::client::PAIR_AGAIN_EXIT),
                })
            })
            .collect();
        Ok((progress, ended))
    }
    /// End the desktop's session, if it has one.
    pub fn stop(&mut self, address: &str) -> Option<Ended> {
        let mut session = self.0.remove(address)?;
        let _ = session.process.kill();
        let status = session.process.wait();
        Some(Ended {
            address: address.to_owned(),
            label: session.label,
            success: status.is_ok_and(|status| status.success()),
            single_use: session.ephemeral.is_some(),
            sign_in: false,
            pair_again: false,
        })
    }
    /// End every session that depends on a single-use sign-in the launcher
    /// holds; remembered desktops keep running.
    pub fn stop_single_use(&mut self) {
        let single_use: Vec<String> = self
            .0
            .iter()
            .filter(|(_, session)| session.ephemeral.is_some())
            .map(|(address, _)| address.clone())
            .collect();
        for address in single_use {
            self.stop(&address);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn client(script: &str) -> Child {
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn wait_for(sessions: &mut Sessions, mut done: impl FnMut(&[Progress], &[Ended]) -> bool) {
        let start = std::time::Instant::now();
        loop {
            let (progress, ended) = sessions.poll().unwrap();
            if done(&progress, &ended) {
                return;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn progress_lines_name_the_path() {
        assert_eq!(progress_message("starting"), None);
        assert_eq!(
            progress_message("INFO desktop connected path=direct"),
            Some("Connected. Your native desktop is ready.")
        );
        assert!(
            progress_message("INFO desktop connected path=\"relay\"")
                .unwrap()
                .contains("relay")
        );
    }

    #[test]
    fn desktops_run_side_by_side_with_their_own_status() {
        let mut sessions = Sessions::default();
        sessions
            .start(
                "a:4443",
                "A",
                client("echo 'desktop connected path=relay'; sleep 30"),
                None,
            )
            .unwrap();
        sessions
            .start("b:4443", "B", client("sleep 30"), None)
            .unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.connected("b:4443"), Some(false));
        assert_eq!(sessions.connected("c:4443"), None);
        let mut seen = Vec::new();
        wait_for(&mut sessions, |progress, ended| {
            assert!(ended.is_empty());
            seen.extend(progress.iter().map(|p| p.address.clone()));
            !seen.is_empty()
        });
        assert_eq!(seen, ["a:4443"]);
        assert_eq!(sessions.connected("a:4443"), Some(true));
        assert!(sessions.status("a:4443").unwrap().contains("relay"));
        assert_eq!(sessions.connected("b:4443"), Some(false));
        assert!(sessions.status("b:4443").unwrap().starts_with("Connecting"));

        // Stopping one leaves the other running.
        let ended = sessions.stop("a:4443").unwrap();
        assert_eq!(ended.address, "a:4443");
        assert!(!ended.single_use);
        assert!(sessions.stop("a:4443").is_none());
        assert!(sessions.contains("b:4443") && !sessions.contains("a:4443"));
        sessions.stop("b:4443");
        assert!(sessions.is_empty());
    }

    #[test]
    fn a_desktop_has_at_most_one_session() {
        let mut sessions = Sessions::default();
        sessions
            .start("a:4443", "A", client("sleep 30"), None)
            .unwrap();
        // The refused client is killed rather than left running unseen.
        assert!(
            sessions
                .start("a:4443", "A", client("sleep 30"), None)
                .is_err()
        );
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions.connected("a:4443"), Some(false));
        sessions.stop("a:4443");
    }

    #[test]
    fn exits_are_reported_once_with_their_outcome() {
        let mut sessions = Sessions::default();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        sessions
            .start("ok:4443", "Ok", client("exit 0"), None)
            .unwrap();
        sessions
            .start("bad:4443", "Bad", client("exit 3"), Some(directory))
            .unwrap();
        let mut all = Vec::new();
        wait_for(&mut sessions, |_, ended| {
            all.extend(
                ended
                    .iter()
                    .map(|e| (e.address.clone(), e.success, e.single_use)),
            );
            all.len() == 2
        });
        all.sort();
        assert_eq!(
            all,
            [
                ("bad:4443".to_owned(), false, true),
                ("ok:4443".to_owned(), true, false)
            ]
        );
        assert!(sessions.is_empty());
        // The single-use sign-in is deleted with its session.
        assert!(!path.exists());
    }

    #[test]
    fn closing_ends_only_single_use_sessions() {
        let mut sessions = Sessions::default();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        sessions
            .start("saved:4443", "Saved", client("sleep 30"), None)
            .unwrap();
        sessions
            .start("once:4443", "Once", client("sleep 30"), Some(directory))
            .unwrap();
        sessions.stop_single_use();
        assert!(sessions.contains("saved:4443"));
        assert!(!sessions.contains("once:4443"));
        assert!(!path.exists());
        sessions.stop("saved:4443");
    }
}
