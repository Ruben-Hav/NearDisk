//! Other names for the same NAS.
//!
//! Windows has one connection for every server name, and all programs share it. While one of them
//! copies something large, small requests of the others wait behind that for seconds. Under a name
//! that nobody else uses, NearDisk gets a connection of its own.

use std::{
    mem,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, GetNameInfoW, NI_NAMEREQD, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
};

fn addresses(name: &str) -> Vec<IpAddr> {
    let all = (name, 445).to_socket_addrs();
    all.map_or(vec![], |all| all.map(|address| address.ip()).collect())
}

/// The full name that belongs to an address, if it has one.
fn name_of(address: IpAddr) -> Option<String> {
    // SAFETY: zero is valid for every kind of address.
    let mut from: SOCKADDR_INET = unsafe { mem::zeroed() };
    let size = match address {
        IpAddr::V4(address) => {
            from.Ipv4.sin_family = AF_INET;
            from.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(address.octets());
            size_of::<SOCKADDR_IN>()
        }
        IpAddr::V6(address) => {
            from.Ipv6.sin6_family = AF_INET6;
            from.Ipv6.sin6_addr.u.Byte = address.octets();
            size_of::<SOCKADDR_IN6>()
        }
    };
    // As long as a name can be.
    let mut name = [0u16; 1025];
    // SAFETY: both sizes match what they belong to.
    let failed = unsafe {
        GetNameInfoW(
            (&raw const from).cast(),
            size as _,
            name.as_mut_ptr(),
            name.len() as u32,
            std::ptr::null_mut(),
            0,
            NI_NAMEREQD as i32,
        )
    };
    let length = name.iter().position(|&unit| unit == 0)?;
    let name = String::from_utf16(&name[..length]).ok()?;
    let name = name.trim_end_matches('.');
    (failed == 0 && !name.is_empty()).then(|| name.to_string())
}

fn leads_only_to(name: &str, known: &[IpAddr]) -> bool {
    let found = addresses(name);
    !found.is_empty() && found.iter().all(|address| known.contains(address))
}

/// Whether another name still leads to this server. It counts as yes if nobody knows where the
/// server is, because that also happens when the network is gone for a moment.
pub fn is_same(name: &str, server: &str) -> bool {
    let known = addresses(server);
    known.is_empty() || leads_only_to(name, &known)
}

/// Other names for this server, the best one first. This can take a few seconds.
pub fn others(server: &str) -> Vec<String> {
    let known = addresses(server);
    let full = known.iter().filter_map(|address| name_of(*address));
    // An address of the newer kind can't be used in a network path.
    let numbers = known.iter().filter(|address| address.is_ipv4());
    let mut names: Vec<String> = Vec::new();
    for name in full.chain(numbers.map(ToString::to_string)) {
        let is_new = names.iter().chain([&server.to_string()]).all(|other| {
            // Windows ignores the case too.
            !other.eq_ignore_ascii_case(&name)
        });
        // The sign-in must not go to any other computer.
        if is_new && !name.contains(['\\', '/']) && leads_only_to(&name, &known) {
            names.push(name);
        }
    }
    names
}

/// Whether something answers there as a file server.
pub fn answers(server: &str, timeout: std::time::Duration) -> bool {
    let connects =
        |address: SocketAddr| std::net::TcpStream::connect_timeout(&address, timeout).is_ok();
    (server, 445)
        .to_socket_addrs()
        .is_ok_and(|mut all| all.any(connects))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_names_of_the_same_computer() {
        let names = others("localhost");
        assert!(names.contains(&"127.0.0.1".to_string()), "{names:?}");
        assert!(!names.iter().any(|name| name == "localhost"));
        for name in &names {
            assert!(addresses(name).iter().all(IpAddr::is_loopback), "{name}");
        }
        assert!(others("127.0.0.1").iter().all(|name| name != "127.0.0.1"));
        assert_eq!(others("no-such-server.invalid"), Vec::<String>::new());
        assert!(is_same("127.0.0.1", "localhost"));
        assert!(is_same("127.0.0.1", "no-such-server.invalid"));
        assert!(!is_same("192.0.2.1", "localhost"));
        assert!(!is_same("no-such-server.invalid", "localhost"));
    }
}
