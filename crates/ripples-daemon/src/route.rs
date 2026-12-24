//! Whether the network path to the server is metered, from the device the kernel routes it over.
//! NetworkManager's global Metered follows its primary connection, which can be a different
//! device than the one carrying the traffic.

use std::net::{IpAddr, SocketAddr, UdpSocket};

use gio::prelude::*;
use glib::variant::ToVariant;

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const SETTINGS_CONN: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const TYPE_TUN: u32 = 16;
const TYPE_IP_TUNNEL: u32 = 17;
const TYPE_WIREGUARD: u32 = 29;
const MAX_HOPS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub metered: bool,
    /// The NetworkManager connection the decision came from, such as "T-Mobile".
    pub name: String,
}

/// None when NetworkManager can't say, so the caller keeps GIO's answer.
pub async fn check(sys: &gio::DBusConnection, peer: IpAddr) -> Option<Route> {
    let mut target = peer;
    for _ in 0..MAX_HOPS {
        let iface = iface_for(target)?;
        let dev = call(sys, NM_PATH, NM, "GetDeviceByIpIface", Some((iface.as_str(),).to_variant())).await?.child_value(0).str().map(str::to_string)?;
        let kind: u32 = prop(sys, &dev, DEVICE, "DeviceType").await?.get()?;
        let metered: u32 = prop(sys, &dev, DEVICE, "Metered").await?.get()?;
        let active = prop(sys, &dev, DEVICE, "ActiveConnection").await.and_then(|v| v.str().map(str::to_string)).filter(|p| p != "/");
        let tunnel = matches!(kind, TYPE_TUN | TYPE_IP_TUNNEL | TYPE_WIREGUARD);
        // A tunnel's own explicit setting wins; otherwise the path to its far end decides.
        if !tunnel || matches!(metered, 1 | 2) {
            return decided(sys, metered, active.as_deref()).await;
        }
        if kind == TYPE_WIREGUARD {
            target = wireguard_endpoint(sys, active.as_deref()?, peer).await?;
            continue;
        }
        let vpn = only_vpn(sys).await?;
        let parent = prop(sys, &vpn, ACTIVE, "Devices").await?.get::<Vec<glib::variant::ObjectPath>>()?.into_iter().next()?;
        let metered: u32 = prop(sys, parent.as_str(), DEVICE, "Metered").await?.get()?;
        let active = prop(sys, parent.as_str(), DEVICE, "ActiveConnection").await.and_then(|v| v.str().map(str::to_string)).filter(|p| p != "/");
        return decided(sys, metered, active.as_deref()).await;
    }
    None
}

async fn decided(sys: &gio::DBusConnection, metered: u32, active: Option<&str>) -> Option<Route> {
    let metered = match metered {
        1 | 3 => true,
        2 | 4 => false,
        _ => return None,
    };
    let name = match active {
        Some(a) => prop(sys, a, ACTIVE, "Id").await.and_then(|v| v.str().map(str::to_string)).unwrap_or_default(),
        None => String::new(),
    };
    Some(Route { metered, name })
}

/// The kernel picks a route on connect without sending anything; the bound address names the device.
fn iface_for(target: IpAddr) -> Option<String> {
    let bind: SocketAddr = if target.is_ipv4() { "0.0.0.0:0".parse().ok()? } else { "[::]:0".parse().ok()? };
    let sock = UdpSocket::bind(bind).ok()?;
    sock.connect(SocketAddr::new(target, 443)).ok()?;
    iface_with(sock.local_addr().ok()?.ip())
}

fn iface_with(local: IpAddr) -> Option<String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut cur = list;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() {
            continue;
        }
        let ip = unsafe {
            match (*ifa.ifa_addr).sa_family as i32 {
                libc::AF_INET => IpAddr::from(std::net::Ipv4Addr::from(u32::from_be((*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr))),
                libc::AF_INET6 => IpAddr::from((*(ifa.ifa_addr as *const libc::sockaddr_in6)).sin6_addr.s6_addr),
                _ => continue,
            }
        };
        if ip == local {
            found = Some(unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned());
            break;
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// The endpoint of the peer whose allowed IPs cover `peer`, or of the only peer.
async fn wireguard_endpoint(sys: &gio::DBusConnection, active: &str, peer: IpAddr) -> Option<IpAddr> {
    let conn = prop(sys, active, ACTIVE, "Connection").await?.str()?.to_string();
    let settings = call(sys, &conn, SETTINGS_CONN, "GetSettings", None).await?.child_value(0);
    let wg = entry(&settings, "wireguard")?;
    let peers = entry(&wg, "peers")?;
    let mut endpoints = Vec::new();
    for i in 0..peers.n_children() {
        let p = peers.child_value(i);
        let Some(endpoint) = entry(&p, "endpoint").and_then(|v| v.str().map(str::to_string)) else { continue };
        let allowed: Vec<String> = entry(&p, "allowed-ips").and_then(|v| v.get()).unwrap_or_default();
        endpoints.push((endpoint, allowed.iter().any(|c| covers(c, peer))));
    }
    let endpoint = match endpoints.iter().find(|(_, c)| *c) {
        Some((e, _)) => e.clone(),
        None if endpoints.len() == 1 => endpoints[0].0.clone(),
        None => return None,
    };
    let host = split_host(&endpoint)?;
    if let Ok(ip) = host.parse() {
        return Some(ip);
    }
    let found = gio::Resolver::default().lookup_by_name_future(host).await.ok()?;
    found.first().and_then(|a| a.to_string().parse().ok())
}

/// The only active VPN connection; with several, which one carries the route is unknown.
async fn only_vpn(sys: &gio::DBusConnection) -> Option<String> {
    let all = prop(sys, NM_PATH, NM, "ActiveConnections").await?.get::<Vec<glib::variant::ObjectPath>>()?;
    let mut vpns = Vec::new();
    for a in all {
        if prop(sys, a.as_str(), ACTIVE, "Vpn").await.and_then(|v| v.get::<bool>()).unwrap_or(false) {
            vpns.push(a.as_str().to_string());
        }
    }
    (vpns.len() == 1).then(|| vpns.remove(0))
}

async fn call(sys: &gio::DBusConnection, path: &str, iface: &str, method: &str, args: Option<glib::Variant>) -> Option<glib::Variant> {
    sys.call_future(Some(NM), path, iface, method, args.as_ref(), None, gio::DBusCallFlags::NONE, 5_000).await.ok()
}

async fn prop(sys: &gio::DBusConnection, path: &str, iface: &str, name: &str) -> Option<glib::Variant> {
    call(sys, path, "org.freedesktop.DBus.Properties", "Get", Some((iface, name).to_variant())).await?.child_value(0).as_variant()
}

/// A value from a D-Bus dictionary, unwrapped when it is a variant.
fn entry(dict: &glib::Variant, key: &str) -> Option<glib::Variant> {
    (0..dict.n_children()).map(|i| dict.child_value(i)).find(|e| e.child_value(0).str() == Some(key)).map(|e| {
        let v = e.child_value(1);
        v.as_variant().unwrap_or(v)
    })
}

fn split_host(endpoint: &str) -> Option<&str> {
    if let Some(rest) = endpoint.strip_prefix('[') {
        return rest.split_once(']').map(|(h, _)| h);
    }
    endpoint.rsplit_once(':').map(|(h, _)| h)
}

fn covers(cidr: &str, ip: IpAddr) -> bool {
    let (net, bits) = cidr.split_once('/').unwrap_or((cidr, if cidr.contains(':') { "128" } else { "32" }));
    let (Ok(net), Ok(bits)) = (net.parse::<IpAddr>(), bits.parse::<u32>()) else { return false };
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(i)) if bits <= 32 => {
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            u32::from(n) & mask == u32::from(i) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(i)) if bits <= 128 => {
            let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
            u128::from(n) & mask == u128::from(i) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_and_endpoints() {
        assert!(covers("10.0.0.0/8", "10.1.2.3".parse().unwrap()));
        assert!(!covers("10.0.0.0/8", "11.1.2.3".parse().unwrap()));
        assert!(covers("::/0", "2001:db8::1".parse().unwrap()));
        assert!(covers("2001:db8::/32", "2001:db8:5::1".parse().unwrap()));
        assert!(!covers("2001:db8::/32", "10.0.0.1".parse().unwrap()));
        assert!(covers("192.168.1.5", "192.168.1.5".parse().unwrap()));
        assert_eq!(split_host("[2001:db8::1]:51820"), Some("2001:db8::1"));
        assert_eq!(split_host("vpn.example.net:51820"), Some("vpn.example.net"));
        assert_eq!(split_host("203.0.113.5:51820"), Some("203.0.113.5"));
    }

    #[test]
    fn dictionary_entries() {
        let peer = glib::VariantDict::new(None);
        peer.insert_value("endpoint", &"203.0.113.5:51820".to_variant());
        let v = peer.end();
        assert_eq!(entry(&v, "endpoint").and_then(|e| e.str().map(str::to_string)).as_deref(), Some("203.0.113.5:51820"));
        assert!(entry(&v, "allowed-ips").is_none());
    }

    #[test]
    fn loopback_route_names_a_device() {
        assert!(iface_for("127.0.0.1".parse().unwrap()).is_some());
    }
}
