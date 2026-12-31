//! Events that may let a dropped session reconnect: the network changed
//! (macOS: a `PF_ROUTE` socket; Linux: rtnetlink link, address and route
//! groups) and the computer woke from sleep (macOS:
//! `NSWorkspaceDidWakeNotification`; Linux: logind's `PrepareForSleep`).
//! Each event is sent on the channel, then `wake` interrupts the session
//! window's wait. Nothing here polls.
use crate::connection::Signal;
use std::sync::mpsc::Sender;

/// Start the watchers for the rest of the process. Watchers that cannot
/// start log why; the window then relies on its other signals.
pub fn start(sender: Sender<Signal>, wake: fn(), runtime: &tokio::runtime::Runtime) {
    let _ = runtime;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let network = sender.clone();
        let started = std::thread::Builder::new()
            .name("teleport-net-watch".into())
            .spawn(move || {
                if let Err(error) = routes::watch(|| {
                    let _ = network.send(Signal::NetworkChanged);
                    wake();
                }) {
                    tracing::info!(%error, "network changes are not watched");
                }
            });
        if let Err(error) = started {
            tracing::info!(%error, "network changes are not watched");
        }
    }
    #[cfg(target_os = "macos")]
    mac_wake::observe(sender, wake);
    #[cfg(target_os = "linux")]
    runtime.spawn(async move {
        if let Err(error) = linux_wake::watch(&sender, wake).await {
            tracing::info!(error = format!("{error:#}"), "system wake is not watched");
        }
    });
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (sender, wake);
}

/// Whether a routing message says the network a connection uses may have
/// changed: addresses, interfaces, and routes through a gateway (not the
/// neighbour-cache entries macOS adds and removes all the time).
#[cfg(target_os = "macos")]
fn route_change(message: &[u8]) -> bool {
    // struct rt_msghdr / ifa_msghdr / if_msghdr all start with
    // msglen (u16), version (u8), type (u8); rt_msghdr's flags (i32) are at
    // offset 8.
    const RTM_ADD: u8 = 0x1;
    const RTM_DELETE: u8 = 0x2;
    const RTM_CHANGE: u8 = 0x3;
    const RTM_NEWADDR: u8 = 0xc;
    const RTM_DELADDR: u8 = 0xd;
    const RTM_IFINFO: u8 = 0xe;
    const RTF_GATEWAY: i32 = 0x2;
    const RTF_WASCLONED: i32 = 0x20000;
    const RTF_LLINFO: i32 = 0x400;
    let Some(&kind) = message.get(3) else {
        return false;
    };
    match kind {
        RTM_NEWADDR | RTM_DELADDR | RTM_IFINFO => true,
        RTM_ADD | RTM_DELETE | RTM_CHANGE => message.get(8..12).is_some_and(|bytes| {
            let flags = i32::from_ne_bytes(bytes.try_into().unwrap_or_default());
            flags & RTF_GATEWAY != 0 && flags & (RTF_WASCLONED | RTF_LLINFO) == 0
        }),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
mod routes {
    use std::io::Read;
    use std::os::fd::FromRawFd;

    /// Block reading the routing socket; `changed` for each relevant
    /// message.
    pub fn watch(changed: impl Fn()) -> std::io::Result<()> {
        // A raw routing socket receives every routing message of the system.
        let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // A new descriptor that nothing else owns.
        let mut socket = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut buffer = [0_u8; 4096];
        loop {
            let read = match socket.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if super::route_change(&buffer[..read]) {
                changed();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod routes {
    use std::io::Read;
    use std::os::fd::FromRawFd;

    /// Block reading an rtnetlink socket subscribed to link, address and
    /// route changes; `changed` for each datagram.
    pub fn watch(changed: impl Fn()) -> std::io::Result<()> {
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // A new descriptor that nothing else owns.
        let mut socket = unsafe { std::fs::File::from_raw_fd(fd) };
        // All zero is a valid sockaddr_nl; family and groups are set below.
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as u16;
        address.nl_groups = (libc::RTMGRP_LINK
            | libc::RTMGRP_IPV4_IFADDR
            | libc::RTMGRP_IPV6_IFADDR
            | libc::RTMGRP_IPV4_ROUTE
            | libc::RTMGRP_IPV6_ROUTE) as u32;
        // The address lives for the call and its size is passed with it.
        let bound = unsafe {
            libc::bind(
                fd,
                (&raw const address).cast(),
                std::mem::size_of::<libc::sockaddr_nl>() as u32,
            )
        };
        if bound < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buffer = [0_u8; 8192];
        loop {
            match socket.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(_) => changed(),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                // ENOBUFS: messages were lost, which itself means changes.
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => changed(),
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_wake {
    use crate::connection::Signal;
    use objc2::{msg_send, rc::Retained, runtime::AnyClass};
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
    use std::{ptr::NonNull, sync::mpsc::Sender};

    /// `NSWorkspaceDidWakeNotification` on NSWorkspace's notification
    /// centre; the observer stays for the process. Its block runs on the
    /// main thread, where AppKit posts it while SDL waits for events.
    pub fn observe(sender: Sender<Signal>, wake: fn()) {
        let Some(class) = AnyClass::get(c"NSWorkspace") else {
            tracing::info!("NSWorkspace unavailable; system wake is not watched");
            return;
        };
        // Plain AppKit getters on the main thread.
        let center: Option<Retained<NSNotificationCenter>> = unsafe {
            let workspace: Option<Retained<objc2::runtime::NSObject>> =
                msg_send![class, sharedWorkspace];
            workspace.and_then(|workspace| msg_send![&workspace, notificationCenter])
        };
        let Some(center) = center else {
            return;
        };
        let sender = std::sync::Mutex::new(sender);
        let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Ok(sender) = sender.lock() {
                let _ = sender.send(Signal::SystemWake);
            }
            wake();
        });
        let name = NSString::from_str("NSWorkspaceDidWakeNotification");
        // The block is copied by the centre and lives with the observer.
        let observer = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block)
        };
        std::mem::forget(observer);
    }
}

#[cfg(target_os = "linux")]
mod linux_wake {
    use crate::connection::Signal;
    use futures_util::StreamExt;
    use std::sync::mpsc::Sender;

    /// logind's `PrepareForSleep(false)`: the system resumed.
    pub async fn watch(sender: &Sender<Signal>, wake: fn()) -> anyhow::Result<()> {
        let connection = zbus::Connection::system().await?;
        let manager = zbus::Proxy::new(
            &connection,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let mut signals = manager.receive_signal("PrepareForSleep").await?;
        while let Some(message) = signals.next().await {
            if let Ok(false) = message.body().deserialize::<bool>() {
                if sender.send(Signal::SystemWake).is_err() {
                    break;
                }
                wake();
            }
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::route_change;

    fn message(kind: u8, flags: i32) -> Vec<u8> {
        let mut bytes = vec![0_u8; 92];
        bytes[0..2].copy_from_slice(&92_u16.to_ne_bytes());
        bytes[2] = 5;
        bytes[3] = kind;
        bytes[8..12].copy_from_slice(&flags.to_ne_bytes());
        bytes
    }

    #[test]
    fn address_interface_and_gateway_routes_count_as_changes() {
        assert!(route_change(&message(0xc, 0)), "new address");
        assert!(route_change(&message(0xd, 0)), "address removed");
        assert!(route_change(&message(0xe, 0)), "interface up/down");
        assert!(
            route_change(&message(0x1, 0x2 | 0x1)),
            "default route added"
        );
        // Neighbour cache churn and lookups are not network changes.
        assert!(!route_change(&message(0x1, 0x400 | 0x20000)));
        assert!(!route_change(&message(0x2, 0x1)));
        assert!(!route_change(&message(0x7, 0x2)), "RTM_MISS");
        assert!(!route_change(&[]));
    }
}
