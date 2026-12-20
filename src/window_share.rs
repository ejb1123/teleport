//! One locally selected window for the whole host. No RemoteDesktop session.
use crate::protocol::Event;
use anyhow::{Context, Result, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    screencast::{CursorMode, Screencast, SourceType},
};
use std::os::fd::OwnedFd;

pub struct WindowShare {
    pub session: Session<'static, Screencast<'static>>,
    pub node: u32,
    pub fd: OwnedFd,
}

fn validate(
    count: usize,
    kind: Option<SourceType>,
    size: Option<(i32, i32)>,
) -> Result<(u32, u32)> {
    ensure!(
        count == 1 && kind == Some(SourceType::Window),
        "portal did not confirm exactly one window"
    );
    let (width, height) = size.context("portal omitted window dimensions")?;
    let size = (u32::try_from(width)?, u32::try_from(height)?);
    crate::protocol::validate_video_size(size.0, size.1)?;
    Ok(size)
}

impl WindowShare {
    pub async fn open() -> Result<(Self, (u32, u32))> {
        let proxy = Screencast::new().await?;
        ensure!(
            proxy
                .available_source_types()
                .await?
                .contains(SourceType::Window),
            "desktop portal does not support sharing a window"
        );
        let session = proxy.create_session().await?;
        let selection: Result<_> = async {
            proxy
                .select_sources(
                    &session,
                    CursorMode::Embedded,
                    SourceType::Window.into(),
                    false,
                    None,
                    PersistMode::DoNot,
                )
                .await?
                .response()?;
            let response = proxy.start(&session, None).await?.response()?;
            let streams = response.streams();
            let stream = streams.first().context("no window selected")?;
            let size = validate(streams.len(), stream.source_type(), stream.size())?;
            let fd = proxy.open_pipe_wire_remote(&session).await?;
            Ok((stream.pipe_wire_node_id(), fd, size))
        }
        .await;
        match selection {
            Ok((node, fd, size)) => Ok((Self { session, node, fd }, size)),
            Err(error) => {
                let _ = session.close().await;
                Err(error)
            }
        }
    }

    pub async fn refresh(&mut self) -> Result<()> {
        self.fd = Screencast::new()
            .await?
            .open_pipe_wire_remote(&self.session)
            .await?;
        Ok(())
    }
}

/// Apply before ordinary role checks, including for owners. Explicitly
/// enumerate the wire events so new features start disabled here.
pub fn permits(event: &Event) -> bool {
    matches!(
        event,
        Event::Ping
            | Event::Probe { .. }
            | Event::Feedback { .. }
            | Event::NetworkFeedback { .. }
            | Event::MonitorFeedback { .. }
            | Event::RequestKeyframe { .. }
            | Event::ClientFeatures { .. }
            | Event::ReleaseAll
            | Event::ConfigureVideo { .. }
            | Event::SelectCodec { .. }
            | Event::ClientDisplay(_)
            | Event::ApproveGuest { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_other_display_sources_before_contacting_the_portal() {
        use crate::{capture::Capture, virtual_display::VirtualDisplay};
        for (token, monitor, mode) in [
            (
                Some(std::path::Path::new("saved-session")),
                0,
                VirtualDisplay::Never,
            ),
            (None, 1, VirtualDisplay::Fallback),
            (None, 0, VirtualDisplay::Always),
        ] {
            let result = Capture::open_host("window", token, monitor, false, mode).await;
            assert!(result.is_err_and(|error| error.to_string().contains("fresh selection")));
        }
    }

    #[test]
    fn requires_positive_confirmation_of_one_window() {
        let size = Some((1280, 720));
        let window = Some(SourceType::Window);
        assert_eq!(validate(1, window, size).unwrap(), (1280, 720));
        for kind in [None, Some(SourceType::Monitor), Some(SourceType::Virtual)] {
            assert!(validate(1, kind, size).is_err());
        }
        assert!(validate(2, window, size).is_err());
        assert!(validate(1, window, None).is_err());
        assert!(validate(1, window, Some((-1, 720))).is_err());
    }

    #[test]
    fn even_owners_can_only_watch_and_manage_admission() {
        assert!(permits(&Event::Ping));
        assert!(!permits(&Event::ClipboardRequest));
        assert!(!permits(&Event::TakeControl { take: true }));
        assert!(!permits(&Event::SecureAttention));
        assert!(!permits(&Event::Motion { x: 0.5, y: 0.5 }));
        assert!(!permits(&Event::Key {
            code: 30,
            down: true
        }));
        assert!(!permits(&Event::SelectMonitor { index: 0 }));
        assert!(!permits(&Event::MonitorStream {
            index: 0,
            enabled: true
        }));
    }
}
