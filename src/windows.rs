//! Windows equivalents of the client's Unix calls: private files by access
//! control list instead of file modes, network interfaces from
//! `GetAdaptersAddresses` instead of `getifaddrs`, and thread CPU time.
use anyhow::{Result, ensure};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::ffi::OsStrExt,
    path::Path,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, FILETIME, GENERIC_ALL, HANDLE, LocalFree,
    },
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_PPP, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{
            ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
            SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
            TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        },
        CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
        GetTokenInformation, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_MAX_SID_SIZE,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    },
    System::Threading::{GetCurrentProcess, GetCurrentThread, GetThreadTimes, OpenProcessToken},
};

/// `ACCESS_ALLOWED_ACE_TYPE` (winnt.h).
const ACCESS_ALLOWED: u8 = 0;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// A SID copied out of the structure Windows returned it in.
struct Sid(Vec<u8>);

impl Sid {
    fn current_user() -> Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: valid out-pointers; the token handle is closed below.
        ensure!(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } != 0,
            "cannot open this process's token: {}",
            std::io::Error::last_os_error()
        );
        let mut buffer = vec![0u64; 64];
        let mut length = 0;
        // SAFETY: the buffer is writable for the length passed and aligned
        // for TOKEN_USER; Windows writes the SID inside it.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut length,
            )
        };
        let error = std::io::Error::last_os_error();
        // SAFETY: a handle OpenProcessToken returned.
        unsafe { CloseHandle(token) };
        ensure!(ok != 0, "cannot read this process's user: {error}");
        // SAFETY: GetTokenInformation filled a TOKEN_USER whose SID points
        // into `buffer`, which is still alive.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        Ok(Self(unsafe { sid_bytes(sid) }))
    }

    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Result<Self> {
        let mut bytes = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut length = bytes.len() as u32;
        // SAFETY: `bytes` holds SECURITY_MAX_SID_SIZE bytes, as passed.
        ensure!(
            unsafe {
                CreateWellKnownSid(
                    kind,
                    std::ptr::null_mut(),
                    bytes.as_mut_ptr().cast(),
                    &mut length,
                )
            } != 0,
            "cannot build a well-known SID: {}",
            std::io::Error::last_os_error()
        );
        bytes.truncate(length as usize);
        Ok(Self(bytes))
    }

    fn as_psid(&self) -> PSID {
        self.0.as_ptr() as PSID
    }

    /// # Safety
    /// `other` must point to a valid SID.
    unsafe fn equals(&self, other: PSID) -> bool {
        unsafe { EqualSid(self.as_psid(), other) != 0 }
    }
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_bytes(sid: PSID) -> Vec<u8> {
    // A SID is 8 bytes plus 4 per sub-authority (count at offset 1).
    let count = unsafe { *sid.cast::<u8>().add(1) } as usize;
    unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), 8 + 4 * count) }.to_vec()
}

/// Let only this user open `path`, replacing inherited permissions; for a
/// directory, everything created inside inherits that. The Windows
/// counterpart of `chmod 700` (SYSTEM and administrators keep their
/// backup and take-ownership privileges, as root does on Unix).
pub fn restrict_to_user(path: &Path) -> Result<()> {
    let user = Sid::current_user()?;
    let entry = |sid: &Sid| EXPLICIT_ACCESS_W {
        grfAccessPermissions: GENERIC_ALL,
        grfAccessMode: SET_ACCESS,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.as_psid().cast(),
        },
    };
    let entries = [entry(&user)];
    let mut acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `entries` and the SIDs they point to outlive the call; the new
    // ACL is freed with LocalFree.
    let result = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            std::ptr::null(),
            &mut acl,
        )
    };
    ensure!(
        result == ERROR_SUCCESS,
        "cannot build a private access list: {}",
        std::io::Error::from_raw_os_error(result as i32)
    );
    let name = wide(path);
    // SAFETY: a NUL-terminated path and the ACL built above.
    let result = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        )
    };
    // SAFETY: allocated by SetEntriesInAclW.
    unsafe { LocalFree(acl.cast()) };
    ensure!(
        result == ERROR_SUCCESS,
        "cannot make {} private: {}",
        path.display(),
        std::io::Error::from_raw_os_error(result as i32)
    );
    Ok(())
}

/// The counterpart of the Unix "mode & 0o077 == 0, owned by me" check:
/// `path` is owned by this user (or the Administrators group, the owner of
/// files an elevated process creates) and no one else is allowed into it
/// apart from SYSTEM and Administrators, who can take any file regardless.
pub fn check_private(path: &Path) -> Result<()> {
    let user = Sid::current_user()?;
    let system = Sid::well_known(WinLocalSystemSid)?;
    let administrators = Sid::well_known(WinBuiltinAdministratorsSid)?;
    let name = wide(path);
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: valid out-pointers; `owner` and `dacl` point into
    // `descriptor`, which is freed with LocalFree once they are read.
    let result = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    ensure!(
        result == ERROR_SUCCESS,
        "cannot read the permissions of {}: {}",
        path.display(),
        std::io::Error::from_raw_os_error(result as i32)
    );
    struct Descriptor(PSECURITY_DESCRIPTOR);
    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by GetNamedSecurityInfoW.
            unsafe { LocalFree(self.0) };
        }
    }
    let _descriptor = Descriptor(descriptor);
    // SAFETY: `owner` and `dacl` point into the live descriptor.
    unsafe {
        ensure!(
            !owner.is_null() && (user.equals(owner) || administrators.equals(owner)),
            "{} belongs to another user",
            path.display()
        );
        // A null DACL grants everyone everything.
        ensure!(
            !dacl.is_null(),
            "{} is accessible to every user; remove it and pair again",
            path.display()
        );
        let mut size = ACL_SIZE_INFORMATION::default();
        ensure!(
            GetAclInformation(
                dacl,
                (&raw mut size).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            ) != 0,
            "cannot read the access list of {}",
            path.display()
        );
        for index in 0..size.AceCount {
            let mut ace = std::ptr::null_mut();
            if GetAce(dacl, index, &mut ace) == 0 {
                continue;
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if header.AceType != ACCESS_ALLOWED
                || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            {
                continue;
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid: PSID = (&raw mut (*ace).SidStart).cast();
            ensure!(
                user.equals(sid) || system.equals(sid) || administrators.equals(sid),
                "{} is accessible to {} too; remove it and pair again (Teleport keeps it private to you)",
                path.display(),
                sid_string(sid)
            );
        }
    }
    Ok(())
}

/// `S-1-5-...` for messages.
///
/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_string(sid: PSID) -> String {
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: valid SID and out-pointer; the string is freed below.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
        return "another account".into();
    }
    // SAFETY: a NUL-terminated string allocated by Windows.
    let length = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    let string = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    string
}

/// One address of a local network interface.
#[derive(Clone, Debug)]
pub struct InterfaceAddress {
    pub name: String,
    pub address: IpAddr,
    pub prefix: u8,
    pub up: bool,
    pub broadcast: bool,
    pub loopback: bool,
}

/// Every unicast address of this machine's network adapters.
pub fn interface_addresses() -> Vec<InterfaceAddress> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64>;
    loop {
        buffer = vec![0; size.div_ceil(8) as usize];
        // SAFETY: the buffer is writable for `size` bytes and 8-aligned.
        let result = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match result {
            ERROR_SUCCESS => break,
            ERROR_BUFFER_OVERFLOW if size <= 1 << 20 => continue,
            _ => return Vec::new(),
        }
    }
    let mut list = Vec::new();
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: a linked list GetAdaptersAddresses built inside `buffer`;
    // every pointer is checked before it is followed.
    unsafe {
        while !adapter.is_null() {
            let entry = &*adapter;
            adapter = entry.Next;
            let name = if entry.FriendlyName.is_null() {
                String::new()
            } else {
                let length = (0..)
                    .take_while(|&i| *entry.FriendlyName.add(i) != 0)
                    .count();
                String::from_utf16_lossy(std::slice::from_raw_parts(entry.FriendlyName, length))
            };
            let up = entry.OperStatus == IfOperStatusUp;
            let loopback = entry.IfType == IF_TYPE_SOFTWARE_LOOPBACK;
            let mut unicast = entry.FirstUnicastAddress;
            while !unicast.is_null() {
                let address = &*unicast;
                unicast = address.Next;
                let socket = address.Address.lpSockaddr;
                if socket.is_null() {
                    continue;
                }
                let ip = match (*socket).sa_family {
                    AF_INET => IpAddr::V4(Ipv4Addr::from(u32::from_be(
                        (*socket.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr,
                    ))),
                    AF_INET6 => IpAddr::V6(Ipv6Addr::from(
                        (*socket.cast::<SOCKADDR_IN6>()).sin6_addr.u.Byte,
                    )),
                    _ => continue,
                };
                list.push(InterfaceAddress {
                    name: name.clone(),
                    address: ip,
                    prefix: address.OnLinkPrefixLength,
                    up,
                    broadcast: ip.is_ipv4() && !loopback && entry.IfType != IF_TYPE_PPP,
                    loopback,
                });
            }
        }
    }
    list
}

/// teleport.exe is a console program (for the CLI); started from Explorer
/// or a shortcut, Windows gives the launcher a console window of its own.
/// Close that window, but never a terminal the user started it from.
pub fn detach_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut processes = [0u32; 2];
    // SAFETY: the buffer holds the two entries passed.
    if unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) } == 1 {
        // SAFETY: no arguments; later console writes go nowhere.
        unsafe { FreeConsole() };
    }
}

/// Start child processes (sessions) without a console window of their own.
pub fn no_console_window(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    /// CREATE_NO_WINDOW (winbase.h).
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

/// CPU time consumed by the calling thread.
pub fn thread_cpu_time() -> Duration {
    let mut times = [FILETIME::default(); 4];
    let [creation, exit, kernel, user] = &mut times;
    // SAFETY: valid out-pointers; the pseudo-handle needs no closing.
    if unsafe { GetThreadTimes(GetCurrentThread(), creation, exit, kernel, user) } == 0 {
        return Duration::ZERO;
    }
    let ticks =
        |time: &FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    // FILETIME counts 100 ns intervals.
    Duration::from_nanos((ticks(kernel) + ticks(user)).saturating_mul(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn restricted_files_pass_the_private_check() -> Result<()> {
        let directory = tempfile::tempdir()?;
        restrict_to_user(directory.path())?;
        let file = directory.path().join("credential.json");
        std::fs::write(&file, b"{}")?;
        restrict_to_user(&file)?;
        check_private(&file).context("private access list")?;
        // Readable by Everyone: refused.
        let open = directory.path().join("open.json");
        std::fs::write(&open, b"{}")?;
        let everyone = Sid::well_known(windows_sys::Win32::Security::WinWorldSid)?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: SET_ACCESS,
            grfInheritance: 0,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: everyone.as_psid().cast(),
            },
        };
        let mut acl: *mut ACL = std::ptr::null_mut();
        let name = wide(&open);
        // SAFETY: as in restrict_to_user.
        unsafe {
            assert_eq!(
                SetEntriesInAclW(1, &entry, std::ptr::null(), &mut acl),
                ERROR_SUCCESS
            );
            assert_eq!(
                SetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    acl,
                    std::ptr::null(),
                ),
                ERROR_SUCCESS
            );
            LocalFree(acl.cast());
        }
        let error = check_private(&open).unwrap_err().to_string();
        assert!(error.contains("S-1-1-0"), "{error}");
        Ok(())
    }
}
