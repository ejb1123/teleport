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

/// Interfaces whose changes never decide whether a host can be reached, and
/// which change all the time: macOS's peer-to-peer Wi-Fi (`awdl`, AirDrop
/// and Continuity) and its low-latency companion (`llw`); Linux's container
/// and VM plumbing (veth pairs, Docker, CNI, libvirt bridges). VPN tunnels
/// (`utun`, `tun`, `wg`) do decide it and are kept.
fn irrelevant_interface(name: &str) -> bool {
    const PREFIXES: [&str; 10] = [
        "awdl", "llw", "veth", "docker", "br-", "virbr", "cni", "flannel", "cali", "lxc",
    ];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// The interface with this index, by name (`None` once it is gone).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn interface_name(index: u32) -> Option<String> {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // The buffer is IF_NAMESIZE long, as if_indextoname requires.
    let found = unsafe { libc::if_indextoname(index, name.as_mut_ptr()) };
    if found.is_null() {
        return None;
    }
    // NUL-terminated by if_indextoname.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

/// Whether a change on interface `index` may matter: one that is gone
/// (its name can no longer be read) may have carried the connection.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn relevant(index: u32, name_of: &impl Fn(u32) -> Option<String>) -> bool {
    name_of(index).is_none_or(|name| !irrelevant_interface(&name))
}

/// Whether a routing message says the network a connection uses may have
/// changed: addresses, interfaces, and routes through a gateway (not the
/// neighbour-cache entries macOS adds and removes all the time), except on
/// [`irrelevant_interface`]s.
#[cfg(target_os = "macos")]
fn route_change(message: &[u8], name_of: &impl Fn(u32) -> Option<String>) -> bool {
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
    // The interface index: if_msghdr's and ifa_msghdr's ifm_index at
    // offset 12, rt_msghdr's rtm_index at offset 4 (all u16).
    let index = |offset: usize| {
        message
            .get(offset..offset + 2)
            .map(|bytes| u32::from(u16::from_ne_bytes([bytes[0], bytes[1]])))
    };
    match kind {
        RTM_NEWADDR | RTM_DELADDR | RTM_IFINFO => {
            index(12).is_none_or(|index| relevant(index, name_of))
        }
        RTM_ADD | RTM_DELETE | RTM_CHANGE => {
            message.get(8..12).is_some_and(|bytes| {
                let flags = i32::from_ne_bytes(bytes.try_into().unwrap_or_default());
                flags & RTF_GATEWAY != 0 && flags & (RTF_WASCLONED | RTF_LLINFO) == 0
            }) && index(4).is_none_or(|index| relevant(index, name_of))
        }
        _ => false,
    }
}

/// Whether an rtnetlink datagram (one or more messages) says the network
/// a connection uses may have changed: a link or address change, or a
/// main-table route that is a default route or goes through a gateway,
/// except on [`irrelevant_interface`]s.
#[cfg(any(target_os = "linux", test))]
fn netlink_change(datagram: &[u8], name_of: &impl Fn(u32) -> Option<String>) -> bool {
    // <linux/netlink.h>, <linux/rtnetlink.h>
    const HEADER: usize = 16;
    const RTM_NEWLINK: u16 = 16;
    const RTM_DELLINK: u16 = 17;
    const RTM_NEWADDR: u16 = 20;
    const RTM_DELADDR: u16 = 21;
    const RTM_NEWROUTE: u16 = 24;
    const RTM_DELROUTE: u16 = 25;
    const RT_TABLE_MAIN: u8 = 254;
    const RTA_OIF: u16 = 4;
    const RTA_GATEWAY: u16 = 5;
    const RTA_TABLE: u16 = 15;
    let u16_at = |bytes: &[u8], at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_ne_bytes([b[0], b[1]]))
    };
    let u32_at = |bytes: &[u8], at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut rest = datagram;
    while let (Some(length), Some(kind)) = (u32_at(rest, 0), u16_at(rest, 4)) {
        let length = length as usize;
        if length < HEADER || length > rest.len() {
            // Malformed: count it, as a lost message would be.
            return true;
        }
        let payload = &rest[HEADER..length];
        let changed = match kind {
            // ifinfomsg's and ifaddrmsg's index (at 4).
            RTM_NEWLINK | RTM_DELLINK | RTM_NEWADDR | RTM_DELADDR => {
                u32_at(payload, 4).is_none_or(|index| relevant(index, name_of))
            }
            RTM_NEWROUTE | RTM_DELROUTE => {
                // rtmsg: family, dst_len, src_len, tos, table, ... (12
                // bytes), then attributes.
                let destination_length = payload.get(1).copied().unwrap_or(0);
                let mut table = payload.get(4).copied().map(u32::from);
                let (mut gateway, mut interface) = (false, None);
                let mut attributes = payload.get(12..).unwrap_or_default();
                while let (Some(size), Some(kind)) = (u16_at(attributes, 0), u16_at(attributes, 2))
                {
                    let size = usize::from(size);
                    if size < 4 || size > attributes.len() {
                        break;
                    }
                    match kind {
                        RTA_GATEWAY => gateway = true,
                        RTA_OIF => interface = u32_at(attributes, 4),
                        RTA_TABLE => table = u32_at(attributes, 4),
                        _ => (),
                    }
                    attributes = attributes
                        .get(size.next_multiple_of(4)..)
                        .unwrap_or_default();
                }
                table == Some(u32::from(RT_TABLE_MAIN))
                    && (gateway || destination_length == 0)
                    && interface.is_none_or(|index| relevant(index, name_of))
            }
            _ => false,
        };
        if changed {
            return true;
        }
        rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
    }
    false
}

#[cfg(target_os = "macos")]
mod routes {
    use std::io::Read;
    use std::os::fd::FromRawFd;

    /// Block reading the routing socket; `changed` for each relevant
    /// message.
    pub fn watch(changed: impl Fn()) -> std::io::Result<()> {
        let mut socket = open()?;
        let mut buffer = [0_u8; 4096];
        loop {
            let read = match socket.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if super::route_change(&buffer[..read], &super::interface_name) {
                changed();
            }
        }
    }

    /// The routing socket, closed on exec: children this process starts
    /// (a launcher, a helper) must not inherit it.
    pub(super) fn open() -> std::io::Result<std::fs::File> {
        // A raw routing socket receives every routing message of the system.
        let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // A new descriptor that nothing else owns.
        let socket = unsafe { std::fs::File::from_raw_fd(fd) };
        // macOS has no SOCK_CLOEXEC, so it is set at once (the watcher
        // starts before the window can spawn anything). Plain fcntl on the
        // descriptor just opened.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(socket)
    }
}

#[cfg(target_os = "linux")]
mod routes {
    use std::io::Read;
    use std::os::fd::FromRawFd;

    /// Block reading an rtnetlink socket subscribed to link, address and
    /// route changes; `changed` for each datagram.
    pub fn watch(changed: impl Fn()) -> std::io::Result<()> {
        let mut socket = open()?;
        let mut buffer = [0_u8; 8192];
        loop {
            match socket.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => {
                    if super::netlink_change(&buffer[..read], &super::interface_name) {
                        changed();
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                // ENOBUFS: messages were lost, which itself means changes.
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => changed(),
                Err(error) => return Err(error),
            }
        }
    }

    /// The rtnetlink socket, bound to the groups above and closed on exec
    /// (`SOCK_CLOEXEC`, atomically).
    pub(super) fn open() -> std::io::Result<std::fs::File> {
        use std::os::fd::AsRawFd;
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
        let socket = unsafe { std::fs::File::from_raw_fd(fd) };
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
        debug_assert_eq!(socket.as_raw_fd(), fd);
        Ok(socket)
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

#[cfg(test)]
mod netlink_tests {
    use super::netlink_change;

    /// Interface 2 is Wi-Fi, 7 a container's veth pair.
    fn name_of(index: u32) -> Option<String> {
        match index {
            2 => Some("wlan0".into()),
            7 => Some("veth1a2b".into()),
            9 => Some("docker0".into()),
            _ => None,
        }
    }

    fn message(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(16 + payload.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&[0; 10]);
        bytes.extend_from_slice(payload);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        bytes
    }

    /// ifinfomsg / ifaddrmsg with the index at offset 4.
    fn on_interface(kind: u16, index: u32) -> Vec<u8> {
        let mut payload = vec![0; 16];
        payload[4..8].copy_from_slice(&index.to_ne_bytes());
        message(kind, &payload)
    }

    fn route(destination_length: u8, gateway: bool, interface: u32) -> Vec<u8> {
        let mut payload = vec![0; 12];
        payload[1] = destination_length;
        payload[4] = 254;
        let mut attribute = |kind: u16, value: &[u8]| {
            payload.extend_from_slice(&(4 + value.len() as u16).to_ne_bytes());
            payload.extend_from_slice(&kind.to_ne_bytes());
            payload.extend_from_slice(value);
        };
        if gateway {
            attribute(5, &[192, 168, 1, 1]);
        }
        attribute(4, &interface.to_ne_bytes());
        message(24, &payload)
    }

    #[test]
    fn container_churn_is_not_a_network_change() {
        // A link or address on Wi-Fi, or one that is gone.
        assert!(netlink_change(&on_interface(16, 2), &name_of));
        assert!(netlink_change(&on_interface(21, 2), &name_of));
        assert!(netlink_change(&on_interface(17, 42), &name_of));
        // Docker starting a container: a veth pair, its bridge's address.
        assert!(!netlink_change(&on_interface(16, 7), &name_of));
        assert!(!netlink_change(&on_interface(20, 9), &name_of));
        // The default route, a route via a gateway; not a link route or
        // one on the container bridge.
        assert!(netlink_change(&route(0, false, 2), &name_of));
        assert!(netlink_change(&route(24, true, 2), &name_of));
        assert!(!netlink_change(&route(24, false, 2), &name_of));
        assert!(!netlink_change(&route(0, true, 9), &name_of));
        // One relevant message among several is enough.
        let mut datagram = on_interface(16, 7);
        datagram.extend(route(0, false, 2));
        assert!(netlink_change(&datagram, &name_of));
        assert!(!netlink_change(&[], &name_of));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    #[test]
    fn the_netlink_socket_is_closed_on_exec() {
        use std::os::fd::AsRawFd;
        let socket = super::routes::open().unwrap();
        // Reads the descriptor's flags.
        let flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "{flags}");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::route_change;

    fn name_of(index: u32) -> Option<String> {
        match index {
            4 => Some("en0".into()),
            11 => Some("awdl0".into()),
            12 => Some("llw0".into()),
            15 => Some("utun3".into()),
            _ => None,
        }
    }

    fn message(kind: u8, flags: i32) -> Vec<u8> {
        on_interface(kind, flags, 4)
    }

    /// Interface `index` at both places a message may carry it.
    fn on_interface(kind: u8, flags: i32, index: u16) -> Vec<u8> {
        let mut bytes = vec![0_u8; 92];
        bytes[0..2].copy_from_slice(&92_u16.to_ne_bytes());
        bytes[2] = 5;
        bytes[3] = kind;
        if matches!(kind, 0x1..=0x3) {
            bytes[4..6].copy_from_slice(&index.to_ne_bytes());
        } else {
            bytes[12..14].copy_from_slice(&index.to_ne_bytes());
        }
        bytes[8..12].copy_from_slice(&flags.to_ne_bytes());
        bytes
    }

    #[test]
    fn peer_to_peer_wifi_churn_is_not_a_network_change() {
        for index in [11, 12] {
            assert!(!route_change(&on_interface(0xe, 0, index), &name_of));
            assert!(!route_change(&on_interface(0xc, 0, index), &name_of));
            assert!(!route_change(&on_interface(0x1, 0x2, index), &name_of));
        }
        // A VPN tunnel and an interface that is gone still count.
        assert!(route_change(&on_interface(0xe, 0, 15), &name_of));
        assert!(route_change(&on_interface(0xd, 0, 99), &name_of));
    }

    #[test]
    fn the_routing_socket_is_closed_on_exec() {
        use std::os::fd::AsRawFd;
        let socket = super::routes::open().unwrap();
        // Reads the descriptor's flags.
        let flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "{flags}");
    }

    #[test]
    fn address_interface_and_gateway_routes_count_as_changes() {
        assert!(route_change(&message(0xc, 0), &name_of), "new address");
        assert!(route_change(&message(0xd, 0), &name_of), "address removed");
        assert!(
            route_change(&message(0xe, 0), &name_of),
            "interface up/down"
        );
        assert!(
            route_change(&message(0x1, 0x2 | 0x1), &name_of),
            "default route added"
        );
        // Neighbour cache churn and lookups are not network changes.
        assert!(!route_change(&message(0x1, 0x400 | 0x20000), &name_of));
        assert!(!route_change(&message(0x2, 0x1), &name_of));
        assert!(!route_change(&message(0x7, 0x2), &name_of), "RTM_MISS");
        assert!(!route_change(&[], &name_of));
    }
}
