//! Bambu LAN SSDP (UDP 2021), ported from ClusterM/open-bamboo-networking `ssdp.cpp`.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

pub const SSDP_PORT: u16 = 2021;

#[derive(Debug, Error)]
pub enum SsdpError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredPrinter {
    pub dev_id: String,
    pub dev_ip: String,
    pub dev_name: String,
    pub dev_type: String,
    pub connect_type: String,
    pub bind_state: String,
}

pub fn parse_ssdp(data: &[u8]) -> Option<BTreeMap<String, String>> {
    let msg = std::str::from_utf8(data).ok()?;
    if !msg.contains("HTTP/1.") {
        return None;
    }
    let mut headers = BTreeMap::new();
    for line in msg.lines().skip(1) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    if headers.is_empty() {
        None
    } else {
        Some(headers)
    }
}

pub fn printer_from_headers(
    headers: &BTreeMap<String, String>,
    src_ip: Option<Ipv4Addr>,
) -> Option<DiscoveredPrinter> {
    let dev_id = headers.get("usn")?.clone();
    let dev_type = headers.get("devmodel.bambu.com")?.clone();
    if dev_id.is_empty() || dev_type.is_empty() {
        return None;
    }
    let dev_ip = headers
        .get("location")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| src_ip.map(|ip| ip.to_string()))
        .unwrap_or_default();
    Some(DiscoveredPrinter {
        dev_id,
        dev_ip,
        dev_name: headers
            .get("devname.bambu.com")
            .cloned()
            .unwrap_or_default(),
        dev_type,
        connect_type: headers
            .get("devconnect.bambu.com")
            .cloned()
            .unwrap_or_default(),
        bind_state: headers
            .get("devbind.bambu.com")
            .cloned()
            .unwrap_or_default(),
    })
}

/// Emit OBN Studio-shaped device-info JSON directly from an SSDP header bag
/// (OBN `obn::ssdp::to_device_info_json` / `ssdp_listener_test.cpp`).
pub fn to_device_info_json(headers: &BTreeMap<String, String>) -> String {
    let get = |k: &str| headers.get(k).map(String::as_str).unwrap_or("");
    serde_json::json!({
        "dev_id": get("usn"),
        "dev_ip": get("location"),
        "dev_type": get("devmodel.bambu.com"),
        "dev_name": get("devname.bambu.com"),
        "connect_type": get("devconnect.bambu.com"),
        "bind_state": get("devbind.bambu.com"),
    })
    .to_string()
}

const MSEARCH: &str = "M-SEARCH * HTTP/1.1\r\n\
Host: 239.255.255.250:1990\r\n\
Man: \"ssdp:discover\"\r\n\
ST: urn:bambulab-com:device:3dprinter:1\r\n\
MX: 3\r\n\
\r\n";

const SSDP_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_LEGACY_PORT: u16 = 1990;
/// Linux `net.ipv4.igmp_max_memberships` defaults to 20; cap per-socket joins well below it.
const MAX_MULTICAST_JOINS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LanInterface {
    name: String,
    ip: Ipv4Addr,
    broadcast: Option<Ipv4Addr>,
    virtual_iface: bool,
}

fn is_virtual_iface_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("br-")
        || n.starts_with("docker")
        || n.starts_with("veth")
        || n.starts_with("virbr")
        || n.starts_with("ve-")
        || n.starts_with("fc-")
        || n.starts_with("cni")
        || n.starts_with("flannel")
        || n.starts_with("podman")
        || n.starts_with("kube")
        || n.starts_with("wg")
        || n.starts_with("tailscale")
        || n.starts_with("tun")
        || n.starts_with("tap")
        || n == "lo"
}

fn parse_proc_route_hex_ip(hex: &str) -> Option<Ipv4Addr> {
    let raw = u32::from_str_radix(hex.trim(), 16).ok()?;
    let b = raw.to_ne_bytes();
    Some(Ipv4Addr::new(b[0], b[1], b[2], b[3]))
}

#[cfg(target_os = "linux")]
fn linux_iface_is_active_lan(name: &str) -> bool {
    let base = format!("/sys/class/net/{name}");
    if let Ok(flags_s) = std::fs::read_to_string(format!("{base}/flags")) {
        let trimmed = flags_s
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        if let Ok(flags) = u32::from_str_radix(trimmed, 16) {
            const IFF_UP: u32 = 0x1;
            const IFF_LOOPBACK: u32 = 0x8;
            const IFF_POINTOPOINT: u32 = 0x10;
            const IFF_MULTICAST: u32 = 0x1000;
            if (flags & IFF_UP) == 0
                || (flags & IFF_LOOPBACK) != 0
                || (flags & IFF_POINTOPOINT) != 0
                || (flags & IFF_MULTICAST) == 0
            {
                return false;
            }
        }
    }
    if let Ok(op) = std::fs::read_to_string(format!("{base}/operstate")) {
        let op = op.trim();
        if op == "down" || op == "dormant" || op == "notpresent" {
            return false;
        }
    }
    if let Ok(carrier) = std::fs::read_to_string(format!("{base}/carrier")) {
        if carrier.trim() == "0" {
            return false;
        }
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn linux_iface_is_active_lan(_name: &str) -> bool {
    true
}

fn parse_fib_trie_local_ips(text: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut prev_ip: Option<Ipv4Addr> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("|-- ") {
            prev_ip = rest.trim().parse::<Ipv4Addr>().ok();
        } else if trimmed.contains("/32 host LOCAL") {
            if let Some(ip) = prev_ip {
                if !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_link_local()
                    && !out.contains(&ip)
                {
                    out.push(ip);
                }
            }
        }
    }
    out
}

fn parse_proc_net_route_subnets(text: &str) -> Vec<(String, Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        let Some(dest) = parse_proc_route_hex_ip(cols[1]) else {
            continue;
        };
        let Some(gw) = parse_proc_route_hex_ip(cols[2]) else {
            continue;
        };
        let Some(mask) = parse_proc_route_hex_ip(cols[7]) else {
            continue;
        };
        let mask_u32 = u32::from(mask);
        // Direct subnet route: gateway == 0.0.0.0, non-zero mask, not /32 host route.
        if !gw.is_unspecified() || mask_u32 == 0 || mask_u32 == u32::MAX || dest.is_loopback() {
            continue;
        }
        out.push((iface.to_string(), dest, mask));
    }
    out
}

fn probe_local_ip_for(target: SocketAddrV4) -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect(target).ok()?;
    if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
        let ip = *v4.ip();
        if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
            return Some(ip);
        }
    }
    None
}

/// Discover active non-loopback, non-VPN LAN IPv4 interfaces and their subnet
/// broadcast addresses, prioritizing physical LAN NICs (e.g. `wlp*`, `eth*`, `en*`)
/// ahead of virtual bridges so multi-homed Linux hosts with WireGuard/Tailscale
/// and dozens of stopped Docker bridges always join and probe the real LAN.
fn active_lan_interfaces() -> Vec<LanInterface> {
    let mut ifaces: Vec<LanInterface> = Vec::new();

    // 1. Linux `/proc/net/route` + `/sys/class/net/<iface>` + `/proc/net/fib_trie`
    if let Ok(route_txt) = std::fs::read_to_string("/proc/net/route") {
        let local_ips = std::fs::read_to_string("/proc/net/fib_trie")
            .map(|t| parse_fib_trie_local_ips(&t))
            .unwrap_or_default();

        for (name, dest, mask) in parse_proc_net_route_subnets(&route_txt) {
            if !linux_iface_is_active_lan(&name) {
                continue;
            }
            let dest_u32 = u32::from(dest);
            let mask_u32 = u32::from(mask);
            let brd = Ipv4Addr::from(dest_u32 | !mask_u32);

            // Find local IP on this subnet from fib_trie, or via UDP connect probe.
            let matched_ip = local_ips
                .iter()
                .copied()
                .find(|ip| (u32::from(*ip) & mask_u32) == (dest_u32 & mask_u32))
                .or_else(|| {
                    let probe_host = Ipv4Addr::from((dest_u32 & mask_u32) | 1);
                    probe_local_ip_for(SocketAddrV4::new(probe_host, 80))
                        .filter(|ip| (u32::from(*ip) & mask_u32) == (dest_u32 & mask_u32))
                });

            if let Some(ip) = matched_ip {
                if !ifaces.iter().any(|existing| existing.ip == ip) {
                    ifaces.push(LanInterface {
                        virtual_iface: is_virtual_iface_name(&name),
                        name,
                        ip,
                        broadcast: Some(brd),
                    });
                }
            }
        }
    }

    // 2. Fallback / cross-platform route probe (no packets sent for UDP connect).
    for target in [
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(172, 16, 0, 1), 80),
        SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 80),
    ] {
        if let Some(ip) = probe_local_ip_for(target) {
            if !ifaces.iter().any(|existing| existing.ip == ip) {
                let oct = ip.octets();
                let brd = if oct[0] == 192 && oct[1] == 168 {
                    Some(Ipv4Addr::new(oct[0], oct[1], oct[2], 255))
                } else {
                    None
                };
                ifaces.push(LanInterface {
                    name: String::new(),
                    ip,
                    broadcast: brd,
                    virtual_iface: false,
                });
            }
        }
    }

    // Physical LAN interfaces first so IGMP membership caps never crowd them out.
    ifaces.sort_by_key(|i| i.virtual_iface);
    ifaces
}

fn join_ssdp_multicast(socket: &UdpSocket, ifaces: &[LanInterface]) {
    let mut joined = 0usize;
    for iface in ifaces {
        if joined >= MAX_MULTICAST_JOINS {
            break;
        }
        if socket
            .join_multicast_v4(&SSDP_MULTICAST_ADDR, &iface.ip)
            .is_ok()
        {
            joined += 1;
            tracing::debug!(
                target: "elysian_protocol::ssdp",
                iface = %iface.name,
                ip = %iface.ip,
                "joined SSDP multicast group 239.255.255.250"
            );
        }
    }
    if joined == 0 {
        let _ = socket.join_multicast_v4(&SSDP_MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED);
    }
}

fn send_msearch(socket: &UdpSocket, ifaces: &[LanInterface]) {
    let mut sent_any_iface = false;
    for iface in ifaces {
        if iface.virtual_iface && sent_any_iface {
            continue;
        }
        sent_any_iface = true;
        // Directed subnet broadcast routes out the matching LAN NIC even when a VPN holds 0.0.0.0/0.
        if let Some(brd) = iface.broadcast {
            let _ = socket.send_to(MSEARCH.as_bytes(), SocketAddrV4::new(brd, SSDP_PORT));
            let _ = socket.send_to(MSEARCH.as_bytes(), SocketAddrV4::new(brd, SSDP_LEGACY_PORT));
        }
    }
    let _ = socket.send_to(
        MSEARCH.as_bytes(),
        SocketAddrV4::new(Ipv4Addr::BROADCAST, SSDP_PORT),
    );
    let _ = socket.send_to(
        MSEARCH.as_bytes(),
        SocketAddr::from((SSDP_MULTICAST_ADDR, SSDP_LEGACY_PORT)),
    );
    let _ = socket.send_to(
        MSEARCH.as_bytes(),
        SocketAddr::from((SSDP_MULTICAST_ADDR, SSDP_PORT)),
    );
}

fn bind_per_iface_probe_sockets(ifaces: &[LanInterface]) -> Vec<(UdpSocket, LanInterface)> {
    let mut out = Vec::new();
    let mut has_physical = false;
    for iface in ifaces {
        if iface.virtual_iface && has_physical {
            continue;
        }
        if let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(iface.ip, 0)) {
            let _ = sock.set_broadcast(true);
            let _ = sock.set_nonblocking(true);
            let _ = sock.join_multicast_v4(&SSDP_MULTICAST_ADDR, &iface.ip);
            if !iface.virtual_iface {
                has_physical = true;
            }
            out.push((sock, iface.clone()));
        }
    }
    out
}

fn send_iface_msearch(sock: &UdpSocket, iface: &LanInterface) {
    let _ = sock.send_to(
        MSEARCH.as_bytes(),
        SocketAddr::from((SSDP_MULTICAST_ADDR, SSDP_LEGACY_PORT)),
    );
    let _ = sock.send_to(
        MSEARCH.as_bytes(),
        SocketAddr::from((SSDP_MULTICAST_ADDR, SSDP_PORT)),
    );
    if let Some(brd) = iface.broadcast {
        let _ = sock.send_to(MSEARCH.as_bytes(), SocketAddrV4::new(brd, SSDP_PORT));
        let _ = sock.send_to(MSEARCH.as_bytes(), SocketAddrV4::new(brd, SSDP_LEGACY_PORT));
    }
}

/// Extract a printer's LAN IPv4 address from a cloud/LAN `push_status` JSON payload
/// (`print.net.info[].ip` packed u32 LE or dotted string, or `print.ipcam.rtsp_url` host).
/// Mirrors OBN `agent.cpp` fallback when SSDP multicast is blocked by VPN/bridges.
pub fn lan_ip_from_push_status(payload: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    let print = v.get("print").unwrap_or(&v);
    if let Some(infos) = print
        .get("net")
        .and_then(|n| n.get("info"))
        .and_then(serde_json::Value::as_array)
    {
        for entry in infos {
            if let Some(ip_val) = entry.get("ip") {
                if let Some(n) = ip_val.as_u64() {
                    if n != 0 && n <= u64::from(u32::MAX) {
                        let b = (n as u32).to_le_bytes();
                        let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
                        if !ip.is_unspecified() && !ip.is_loopback() {
                            return Some(ip.to_string());
                        }
                    }
                } else if let Some(s) = ip_val.as_str() {
                    let s = s.trim();
                    if let Ok(ip) = s.parse::<Ipv4Addr>() {
                        if !ip.is_unspecified() && !ip.is_loopback() {
                            return Some(ip.to_string());
                        }
                    }
                }
            }
        }
    }
    if let Some(rtsp) = print
        .get("ipcam")
        .and_then(|c| c.get("rtsp_url"))
        .and_then(serde_json::Value::as_str)
    {
        if let Some(rest) = rtsp
            .strip_prefix("rtsps://")
            .or_else(|| rtsp.strip_prefix("rtsp://"))
        {
            let after_auth = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
            let host_port = after_auth.split('/').next().unwrap_or("");
            let host = host_port.split(':').next().unwrap_or("").trim();
            if let Ok(ip) = host.parse::<Ipv4Addr>() {
                if !ip.is_unspecified() && !ip.is_loopback() {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

fn parse_proc_net_arp_neighbors(text: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 {
            continue;
        }
        let ip_str = cols[0];
        let flags = cols[2];
        let iface = cols[5];
        if flags == "0x0" || is_virtual_iface_name(iface) {
            continue;
        }
        if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
            if !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && !out.contains(&ip)
            {
                out.push(ip);
            }
        }
    }
    out
}

fn looks_like_bambu_serial(cn: &str) -> bool {
    let s = cn.trim();
    s.len() == 15
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn infer_model_from_serial(serial: &str) -> (&'static str, &'static str) {
    match serial.get(..3).unwrap_or("") {
        "31B" => ("O1C2", "Bambu Lab H2C"),
        "094" => ("O1D", "Bambu Lab H2D"),
        "00M" => ("BL-P001", "Bambu Lab X1C"),
        "00W" => ("BL-P002", "Bambu Lab X1"),
        "03W" => ("C13", "Bambu Lab X1E"),
        "01P" => ("C12", "Bambu Lab P1S"),
        "01S" => ("C11", "Bambu Lab P1P"),
        "22E" => ("N7", "Bambu Lab P2S"),
        "039" => ("N2S", "Bambu Lab A1"),
        "030" => ("N1", "Bambu Lab A1 mini"),
        _ => ("", "Bambu Printer"),
    }
}

/// Fast parallel unicast fallback for multi-NIC / VPN hosts (e.g. Mullvad / WireGuard)
/// where host policy routing or firewall rules block LAN UDP `:2021` broadcast/multicast
/// while unicast LAN sharing remains open. Probes active LAN ARP neighbors on TLS `:8883`
/// to verify a Bambu printer leaf certificate CN (serial).
fn probe_arp_neighbors_for_bambu(per_host_timeout: Duration) -> Vec<DiscoveredPrinter> {
    let Ok(text) = std::fs::read_to_string("/proc/net/arp") else {
        return Vec::new();
    };
    let mut ips = parse_proc_net_arp_neighbors(&text);
    ips.truncate(32);
    if ips.is_empty() {
        return Vec::new();
    }

    let mut handles = Vec::with_capacity(ips.len());
    for ip in ips {
        handles.push(std::thread::spawn(move || {
            let ip_str = ip.to_string();
            let leaf = crate::tls::peek_peer_leaf_with_timeout(
                &ip_str,
                crate::mqtt::LAN_MQTT_PORT,
                per_host_timeout,
            )
            .ok()?;
            if !looks_like_bambu_serial(&leaf.cn) && !crate::tls::cert_issuer_is_bambu(&leaf.pem) {
                return None;
            }
            let serial = leaf.cn.trim().to_string();
            let (model_code, display) = infer_model_from_serial(&serial);
            let dev_type = if model_code.is_empty() {
                serial.chars().take(3).collect()
            } else {
                model_code.to_string()
            };
            Some(DiscoveredPrinter {
                dev_id: serial,
                dev_ip: ip_str,
                dev_name: display.to_string(),
                dev_type,
                connect_type: "lan".into(),
                bind_state: String::new(),
            })
        }));
    }

    let mut found = Vec::new();
    for h in handles {
        if let Ok(Some(p)) = h.join() {
            if !found
                .iter()
                .any(|e: &DiscoveredPrinter| e.dev_id == p.dev_id)
            {
                found.push(p);
            }
        }
    }
    found
}

/// Listen for printer NOTIFY/M-SEARCH replies on UDP 2021.
///
/// If UDP broadcast/multicast returns no printers (for example on Linux hosts with
/// active VPN policy routing such as Mullvad/WireGuard), automatically falls back
/// to a bounded parallel unicast TLS `:8883` certificate-CN probe of active LAN
/// ARP neighbors.
pub fn discover(timeout: Duration) -> Result<Vec<DiscoveredPrinter>, SsdpError> {
    let socket = match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT)) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            // Another SSDP listener (e.g. Bambu Studio or our background SsdpListener)
            // already holds :2021; bind ephemeral port so we still receive unicast M-SEARCH replies.
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?
        }
        Err(err) => return Err(err.into()),
    };
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    let ifaces = active_lan_interfaces();
    join_ssdp_multicast(&socket, &ifaces);
    send_msearch(&socket, &ifaces);
    let iface_sockets = bind_per_iface_probe_sockets(&ifaces);
    for (s, iface) in &iface_sockets {
        send_iface_msearch(s, iface);
    }

    let deadline = Instant::now() + timeout;
    let mut last_probe = Instant::now();
    let mut found = Vec::new();
    let mut buf = [0u8; 4096];
    let mut ingest = |data: &[u8], src: SocketAddr| {
        let Some(headers) = parse_ssdp(data) else {
            return;
        };
        let src_ip = match src {
            SocketAddr::V4(v) => Some(*v.ip()),
            SocketAddr::V6(_) => None,
        };
        if let Some(printer) = printer_from_headers(&headers, src_ip) {
            if !found
                .iter()
                .any(|p: &DiscoveredPrinter| p.dev_id == printer.dev_id)
            {
                found.push(printer);
            }
        }
    };
    while Instant::now() < deadline {
        if last_probe.elapsed() >= Duration::from_millis(1200) {
            send_msearch(&socket, &ifaces);
            for (s, iface) in &iface_sockets {
                send_iface_msearch(s, iface);
            }
            last_probe = Instant::now();
        }
        for (s, _) in &iface_sockets {
            while let Ok((n, src)) = s.recv_from(&mut buf) {
                ingest(&buf[..n], src);
            }
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                ingest(&buf[..n], src);
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
    if found.is_empty() {
        let arp_found = probe_arp_neighbors_for_bambu(Duration::from_millis(600));
        for p in arp_found {
            if !found.iter().any(|e| e.dev_id == p.dev_id) {
                found.push(p);
            }
        }
    }
    Ok(found)
}

#[derive(Debug, Default)]
struct RegistryInner {
    by_serial: BTreeMap<String, DiscoveredPrinter>,
    ip_to_serial: BTreeMap<String, String>,
}

/// Thread-safe bidirectional IP ↔ serial / model / connect_type / bind_state registry
/// populated by [`SsdpListener`] (or manual upserts).
#[derive(Debug, Clone)]
pub struct SsdpRegistry {
    inner: Arc<RwLock<RegistryInner>>,
    tx: broadcast::Sender<DiscoveredPrinter>,
}

impl Default for SsdpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SsdpRegistry {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(RwLock::new(RegistryInner::default())),
            tx,
        }
    }

    /// Insert or update a printer record. Returns `true` when new or any field changed.
    pub fn upsert(&self, printer: DiscoveredPrinter) -> bool {
        if printer.dev_id.is_empty() {
            return false;
        }
        let changed = {
            let Ok(mut guard) = self.inner.write() else {
                return false;
            };
            let prev = guard.by_serial.get(&printer.dev_id).cloned();
            let changed = prev.as_ref() != Some(&printer);
            if let Some(old) = &prev {
                if !old.dev_ip.is_empty()
                    && old.dev_ip != printer.dev_ip
                    && guard.ip_to_serial.get(&old.dev_ip) == Some(&old.dev_id)
                {
                    guard.ip_to_serial.remove(&old.dev_ip);
                }
            }
            if !printer.dev_ip.is_empty() {
                guard
                    .ip_to_serial
                    .insert(printer.dev_ip.clone(), printer.dev_id.clone());
            }
            guard
                .by_serial
                .insert(printer.dev_id.clone(), printer.clone());
            changed
        };
        if changed {
            let _ = self.tx.send(printer);
        }
        changed
    }

    pub fn lookup_by_serial(&self, dev_id: &str) -> Option<DiscoveredPrinter> {
        self.inner.read().ok()?.by_serial.get(dev_id).cloned()
    }

    pub fn lookup_by_ip(&self, ip: &str) -> Option<DiscoveredPrinter> {
        let guard = self.inner.read().ok()?;
        let serial = guard.ip_to_serial.get(ip)?;
        guard.by_serial.get(serial).cloned()
    }

    pub fn serial_for_ip(&self, ip: &str) -> Option<String> {
        self.inner.read().ok()?.ip_to_serial.get(ip).cloned()
    }

    pub fn ip_for_serial(&self, dev_id: &str) -> Option<String> {
        self.inner
            .read()
            .ok()?
            .by_serial
            .get(dev_id)
            .map(|p| p.dev_ip.clone())
            .filter(|s| !s.is_empty())
    }

    pub fn all(&self) -> Vec<DiscoveredPrinter> {
        self.inner
            .read()
            .map(|g| g.by_serial.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DiscoveredPrinter> {
        self.tx.subscribe()
    }
}

/// Continuous background UDP `:2021` SSDP listener maintaining an [`SsdpRegistry`].
pub struct SsdpListener {
    registry: SsdpRegistry,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl SsdpListener {
    /// Bind UDP `:2021` and spawn a background listener that updates `registry` on
    /// every printer NOTIFY / M-SEARCH response and periodically sends M-SEARCH probes.
    pub fn start(registry: SsdpRegistry) -> Result<Self, SsdpError> {
        Self::start_on_port(registry, SSDP_PORT, Duration::from_secs(30))
    }

    /// Start on a custom UDP port (useful for unit tests without grabbing `:2021`).
    pub fn start_on_port(
        registry: SsdpRegistry,
        port: u16,
        probe_interval: Duration,
    ) -> Result<Self, SsdpError> {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(Duration::from_millis(250)))?;
        let ifaces = active_lan_interfaces();
        if port == SSDP_PORT {
            join_ssdp_multicast(&socket, &ifaces);
            send_msearch(&socket, &ifaces);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let reg = registry.clone();
        let worker = std::thread::Builder::new()
            .name("elysian-ssdp".into())
            .spawn(move || {
                if port == SSDP_PORT {
                    for p in probe_arp_neighbors_for_bambu(Duration::from_millis(500)) {
                        reg.upsert(p);
                    }
                }
                let mut buf = [0u8; 4096];
                let mut last_probe = Instant::now();
                while !stop_flag.load(Ordering::Relaxed) {
                    if port == SSDP_PORT && last_probe.elapsed() >= probe_interval {
                        let cur_ifaces = active_lan_interfaces();
                        send_msearch(&socket, &cur_ifaces);
                        last_probe = Instant::now();
                    }
                    match socket.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            let Some(headers) = parse_ssdp(&buf[..n]) else {
                                continue;
                            };
                            let src_ip = match src {
                                SocketAddr::V4(v) => Some(*v.ip()),
                                SocketAddr::V6(_) => None,
                            };
                            if let Some(printer) = printer_from_headers(&headers, src_ip) {
                                reg.upsert(printer);
                            }
                        }
                        Err(err)
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                || err.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(err) => {
                            tracing::debug!(
                                target: "elysian_protocol::ssdp",
                                error = %err,
                                "SSDP listener recv error"
                            );
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
            })
            .map_err(SsdpError::Io)?;
        Ok(Self {
            registry,
            stop,
            worker: Some(worker),
        })
    }

    pub fn registry(&self) -> &SsdpRegistry {
        &self.registry
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SsdpListener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bambu_notify() {
        let pkt = b"NOTIFY * HTTP/1.1\r\n\
USN: 00M00A000000000\r\n\
Location: 192.168.1.42\r\n\
DevModel.bambu.com: C12\r\n\
DevName.bambu.com: p1s-desk\r\n\
DevConnect.bambu.com: lan\r\n\
DevBind.bambu.com: free\r\n\
\r\n";
        let h = parse_ssdp(pkt).unwrap();
        let p = printer_from_headers(&h, None).unwrap();
        assert_eq!(p.dev_id, "00M00A000000000");
        assert_eq!(p.dev_ip, "192.168.1.42");
        assert_eq!(p.dev_name, "p1s-desk");
        assert_eq!(p.dev_type, "C12");
    }

    #[test]
    fn ssdp_registry_tracks_ip_serial_and_updates() {
        let reg = SsdpRegistry::new();
        let mut rx = reg.subscribe();
        let p1 = DiscoveredPrinter {
            dev_id: "31B000000000001".into(),
            dev_ip: "192.168.1.10".into(),
            dev_name: "H2C".into(),
            dev_type: "O1C2".into(),
            connect_type: "cloud".into(),
            bind_state: "occupied".into(),
        };
        assert!(reg.upsert(p1.clone()));
        assert!(
            !reg.upsert(p1.clone()),
            "unchanged upsert should return false"
        );
        assert_eq!(
            reg.serial_for_ip("192.168.1.10").as_deref(),
            Some("31B000000000001")
        );
        assert_eq!(
            reg.ip_for_serial("31B000000000001").as_deref(),
            Some("192.168.1.10")
        );
        assert_eq!(rx.try_recv().unwrap().dev_ip, "192.168.1.10");

        // IP change updates reverse index and notifies subscribers.
        let mut p2 = p1;
        p2.dev_ip = "192.168.1.99".into();
        assert!(reg.upsert(p2));
        assert!(reg.serial_for_ip("192.168.1.10").is_none());
        assert_eq!(
            reg.serial_for_ip("192.168.1.99").as_deref(),
            Some("31B000000000001")
        );
        assert_eq!(rx.try_recv().unwrap().dev_ip, "192.168.1.99");
    }

    #[test]
    fn extracts_lan_ip_from_push_status_net_and_rtsp() {
        // 192.168.1.165 in little-endian u32 = 192 | (168<<8) | (1<<16) | (165<<24) = 2768349376
        let packed = u32::from_le_bytes([192, 168, 1, 165]);
        let json = format!(r#"{{"print":{{"net":{{"info":[{{"ip":{packed}}}]}}}}}}"#);
        assert_eq!(
            lan_ip_from_push_status(&json).as_deref(),
            Some("192.168.1.165")
        );
        let rtsp = r#"{"print":{"ipcam":{"rtsp_url":"rtsps://bblp:12345678@192.168.1.42:322/streaming/live/1"}}}"#;
        assert_eq!(
            lan_ip_from_push_status(rtsp).as_deref(),
            Some("192.168.1.42")
        );
        let disabled = r#"{"print":{"ipcam":{"rtsp_url":"disable"}}}"#;
        assert!(lan_ip_from_push_status(disabled).is_none());
    }

    #[test]
    fn parses_proc_net_route_and_filters_virtual_names() {
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlp9s0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
wlp9s0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
wg0-mullvad\t0100400A\t00000000\t0005\t0\t0\t0\tFFFFFFFF\t0\t0\t0
lo\t0000007F\t00000000\t0001\t0\t0\t30\t000000FF\t0\t0\t0
";
        let subnets = parse_proc_net_route_subnets(sample);
        assert_eq!(subnets.len(), 1);
        assert_eq!(subnets[0].0, "wlp9s0");
        assert!(!is_virtual_iface_name("wlp9s0"));
        assert!(is_virtual_iface_name("wg0-mullvad"));
        assert!(is_virtual_iface_name("br-0ccbedf9f84f"));
        assert!(is_virtual_iface_name("tailscale0"));
    }
}
