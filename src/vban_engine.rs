//! VBAN UDP packet routing engine and route configuration store.
//!
//! Mirrors `vban_engine.py`, plus shared 28-byte VBAN header helpers for
//! upcoming `audio::player` and `web::routes_dj` modules.

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tracing::{error, info};

pub const VBAN_HEADER_LEN: usize = 28;
pub const VBAN_MAGIC: &[u8; 4] = b"VBAN";
const SOCKET_BUF_BYTES: usize = 1024 * 1024;

/// Official VBAN protocol sample-rate table (`VBAN_SRList`, indices 0..=20).
pub const VBAN_SR_LIST: [u32; 21] = [
    6000, 12000, 24000, 48000, 96000, 192000, 384000, 8000, 16000, 32000, 64000, 128000, 256000,
    512000, 11025, 22050, 44100, 88200, 176400, 352800, 705600,
];

/// Map a sample rate in Hz to its VBAN header `format_SR` index (audio protocol, 0..=20).
pub fn sample_rate_to_vban_sr(sample_rate: u32) -> Option<u8> {
    VBAN_SR_LIST
        .iter()
        .position(|&sr| sr == sample_rate)
        .map(|idx| idx as u8)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteDestination {
    pub dest_ip: String,
    pub new_name: String,
    pub active: bool,
}

pub type RouteMap = HashMap<String, Vec<RouteDestination>>;

#[derive(Debug, Error)]
pub enum RouteError {
    #[error("Route not found")]
    NotFound,
    #[error("Destination IP already exists for this stream")]
    DuplicateDestination,
}

#[derive(Debug, Clone)]
pub struct VbanEngine {
    routes: Arc<RwLock<RouteMap>>,
    version: Arc<AtomicU64>,
    config_file: PathBuf,
}

impl VbanEngine {
    /// Create a new VBAN engine backed by `config_file` and load existing routes.
    pub fn new(config_file: impl Into<PathBuf>) -> Self {
        let engine = Self {
            routes: Arc::new(RwLock::new(HashMap::new())),
            version: Arc::new(AtomicU64::new(1)),
            config_file: config_file.into(),
        };
        engine.load_config();
        engine
    }

    /// Monotonically increasing version counter bumped whenever the route table changes.
    pub fn routes_version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn load_config(&self) {
        let mut guard = self.routes.write().expect("route lock poisoned");
        if self.config_file.exists() {
            match fs::read_to_string(&self.config_file)
                .map_err(anyhow::Error::from)
                .and_then(|s| serde_json::from_str::<RouteMap>(&s).map_err(anyhow::Error::from))
            {
                Ok(parsed) => {
                    *guard = parsed;
                }
                Err(err) => {
                    error!("Failed to load VBAN config: {err}. Using default.");
                    *guard = HashMap::new();
                }
            }
        } else {
            *guard = HashMap::new();
            save_config_nolock(&self.config_file, &guard);
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn get_routes(&self) -> RouteMap {
        self.routes.read().expect("route lock poisoned").clone()
    }

    pub fn toggle_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<bool, RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        if let Some(destinations) = guard.get_mut(&route_key) {
            for dest in destinations.iter_mut() {
                if dest.dest_ip == dest_ip {
                    dest.active = !dest.active;
                    let new_state = dest.active;
                    save_config_nolock(&self.config_file, &guard);
                    self.version.fetch_add(1, Ordering::Release);
                    return Ok(new_state);
                }
            }
        }
        Err(RouteError::NotFound)
    }

    pub fn delete_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<(), RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        if let Some(destinations) = guard.get_mut(&route_key) {
            let orig_len = destinations.len();
            destinations.retain(|d| d.dest_ip != dest_ip);
            if destinations.len() < orig_len {
                if destinations.is_empty() {
                    guard.remove(&route_key);
                }
                save_config_nolock(&self.config_file, &guard);
                self.version.fetch_add(1, Ordering::Release);
                return Ok(());
            }
        }
        Err(RouteError::NotFound)
    }

    pub fn add_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
        new_name: &str,
    ) -> Result<(), RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        let list = guard.entry(route_key).or_default();
        if list.iter().any(|d| d.dest_ip == dest_ip) {
            return Err(RouteError::DuplicateDestination);
        }
        list.push(RouteDestination {
            dest_ip: dest_ip.to_string(),
            new_name: new_name.to_string(),
            active: true,
        });
        save_config_nolock(&self.config_file, &guard);
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Blocking UDP forwarding loop. Intended to run on a dedicated OS/blocking thread.
    pub fn run_router_loop(&self, udp_ip: &str, listen_port: u16, dest_port: u16) {
        self.load_config();

        let bind_ip: IpAddr = udp_ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let sock = match bind_vban_udp_socket(udp_ip, listen_port) {
            Ok(s) => s,
            Err(err) => {
                if err.kind() == ErrorKind::AddrInUse {
                    error!(
                        "Failed to bind VBAN socket on port {listen_port}: Address already in use ({err}). \
                         Another application (e.g. Voicemeeter or another instance) is already using UDP port {listen_port}."
                    );
                } else {
                    error!("Failed to bind VBAN socket on port {listen_port}: {err}");
                }
                return;
            }
        };

        info!(
            "🎧 VBAN Audio Engine listening on {bind_ip}:{listen_port} → forwarding to UDP port {dest_port}..."
        );

        let mut buf = [0u8; 2048];
        let mut local_ip_cache: HashMap<IpAddr, bool> = HashMap::new();
        loop {
            let Ok((len, src_addr)) = sock.recv_from(&mut buf) else {
                continue;
            };

            self.forward_datagram(
                &sock,
                &buf[..len],
                src_addr,
                bind_ip,
                listen_port,
                dest_port,
                &mut local_ip_cache,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_datagram(
        &self,
        sock: &UdpSocket,
        raw_packet: &[u8],
        src_addr: SocketAddr,
        bind_ip: IpAddr,
        listen_port: u16,
        dest_port: u16,
        local_ip_cache: &mut HashMap<IpAddr, bool>,
    ) {
        let source_ip = src_addr.ip();
        // Prevent routing loops from our own socket across loopback and any local LAN/VPN interface
        if src_addr.port() == listen_port && is_local_ip_cached(source_ip, local_ip_cache) {
            return;
        }

        if raw_packet.len() < VBAN_HEADER_LEN || &raw_packet[..4] != VBAN_MAGIC {
            return;
        }

        let original_name = extract_stream_name(&raw_packet[8..24]);
        let route_key = make_route_key(&source_ip.to_string(), &original_name);

        let destinations = {
            let guard = self.routes.read().expect("route lock poisoned");
            guard.get(&route_key).cloned()
        };

        if let Some(dests) = destinations {
            let mut packet = raw_packet.to_vec();
            for dest in dests {
                if !dest.active {
                    continue;
                }
                let Ok(dest_ip) = dest.dest_ip.parse::<IpAddr>() else {
                    continue;
                };
                if would_hit_own_socket(bind_ip, listen_port, dest_ip, dest_port, local_ip_cache) {
                    continue;
                }
                rewrite_stream_name(&mut packet, &dest.new_name);
                let _ = sock.send_to(&packet, SocketAddr::new(dest_ip, dest_port));
            }
        }
    }
}

/// Check whether `ip` belongs to a local interface on this host, caching probe results.
fn is_local_ip_cached(ip: IpAddr, cache: &mut HashMap<IpAddr, bool>) -> bool {
    if ip.is_loopback() {
        return true;
    }
    *cache
        .entry(ip)
        .or_insert_with(|| UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok())
}

/// Return true if sending to `(dest_ip, dest_port)` would loop back into our own listening socket.
fn would_hit_own_socket(
    bind_ip: IpAddr,
    listen_port: u16,
    dest_ip: IpAddr,
    dest_port: u16,
    local_ip_cache: &mut HashMap<IpAddr, bool>,
) -> bool {
    if dest_port != listen_port {
        return false;
    }
    if bind_ip.is_unspecified() {
        is_local_ip_cached(dest_ip, local_ip_cache)
    } else {
        dest_ip == bind_ip
    }
}

pub fn make_route_key(source_ip: &str, stream_name: &str) -> String {
    format!("{source_ip}::{stream_name}")
}

/// Extract the ASCII stream name from VBAN header bytes `[8..24]`.
pub fn extract_stream_name(raw_name: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(raw_name);
    lossy.trim_matches(|c| c == '\0' || c == ' ').to_string()
}

/// Encode a stream name into the 16-byte zero-padded VBAN header field.
pub fn encode_stream_name(name: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let ascii_bytes: Vec<u8> = name
        .bytes()
        .filter(|b| b.is_ascii())
        .take(16)
        .collect();
    let copy_len = ascii_bytes.len().min(16);
    out[..copy_len].copy_from_slice(&ascii_bytes[..copy_len]);
    out
}

/// Overwrite bytes `[8..24]` of a VBAN packet with `new_name`.
pub fn rewrite_stream_name(packet: &mut [u8], new_name: &str) {
    if packet.len() >= VBAN_HEADER_LEN {
        packet[8..24].copy_from_slice(&encode_stream_name(new_name));
    }
}

/// Build a 28-byte VBAN audio header (`<4sBBBB16sI` little-endian layout).
pub fn build_vban_header(
    sr_byte: u8,
    num_samples_minus_one: u8,
    channels_minus_one: u8,
    data_format: u8,
    stream_name: &str,
    frame_counter: u32,
) -> [u8; VBAN_HEADER_LEN] {
    let mut header = [0u8; VBAN_HEADER_LEN];
    header[0..4].copy_from_slice(VBAN_MAGIC);
    header[4] = sr_byte;
    header[5] = num_samples_minus_one;
    header[6] = channels_minus_one;
    header[7] = data_format;
    header[8..24].copy_from_slice(&encode_stream_name(stream_name));
    header[24..28].copy_from_slice(&frame_counter.to_le_bytes());
    header
}

fn save_config_nolock(path: &Path, routes: &RouteMap) {
    let json = match serde_json::to_string_pretty(routes) {
        Ok(j) => j,
        Err(err) => {
            error!("Failed to serialize VBAN config: {err}");
            return;
        }
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(err) = fs::create_dir_all(parent) {
        error!("Failed to create VBAN config directory: {err}");
        return;
    }

    // Write to a sibling temp file and atomically rename into place.
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(json.as_bytes())?;
        tmp.flush()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        error!("Failed to atomically save VBAN config: {err}");
    }
}

fn bind_vban_udp_socket(udp_ip: &str, udp_port: u16) -> std::io::Result<UdpSocket> {
    let ip: IpAddr = udp_ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let addr = SocketAddr::new(ip, udp_port);
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = socket.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = socket.set_send_buffer_size(SOCKET_BUF_BYTES);
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn route_crud_persists_to_json() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("vban_config.json");
        let engine = VbanEngine::new(&cfg_path);

        assert!(engine.get_routes().is_empty());

        engine
            .add_route("127.0.0.1", "CableAS3", "192.168.1.50", "VRLeft")
            .unwrap();
        assert!(matches!(
            engine.add_route("127.0.0.1", "CableAS3", "192.168.1.50", "VRLeft"),
            Err(RouteError::DuplicateDestination)
        ));

        let active = engine
            .toggle_route("127.0.0.1", "CableAS3", "192.168.1.50")
            .unwrap();
        assert!(!active);

        // Reload from disk to verify persistence
        let reloaded = VbanEngine::new(&cfg_path);
        let routes = reloaded.get_routes();
        let list = routes.get("127.0.0.1::CableAS3").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].new_name, "VRLeft");
        assert!(!list[0].active);

        reloaded
            .delete_route("127.0.0.1", "CableAS3", "192.168.1.50")
            .unwrap();
        assert!(reloaded.get_routes().is_empty());

        // Atomic writes must leave only vban_config.json with no leftover temp files
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["vban_config.json"]);
    }

    #[test]
    fn vban_header_and_rewrite_match_protocol_layout() {
        let mut header = build_vban_header(3, 255, 1, 1, "CableAS1", 42);
        assert_eq!(&header[0..4], b"VBAN");
        assert_eq!(header[4], 3);
        assert_eq!(header[5], 255);
        assert_eq!(header[6], 1);
        assert_eq!(header[7], 1);
        assert_eq!(extract_stream_name(&header[8..24]), "CableAS1");
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), 42);

        rewrite_stream_name(&mut header, "DJLive");
        assert_eq!(extract_stream_name(&header[8..24]), "DJLive");
    }

    #[test]
    fn maps_standard_sample_rates_to_vban_spec_indices() {
        assert_eq!(sample_rate_to_vban_sr(48000), Some(3));
        assert_eq!(sample_rate_to_vban_sr(44100), Some(16));
        assert_eq!(sample_rate_to_vban_sr(96000), Some(4));
        assert_eq!(sample_rate_to_vban_sr(8000), Some(7));
        assert_eq!(sample_rate_to_vban_sr(11025), Some(14));
        assert_eq!(sample_rate_to_vban_sr(705600), Some(20));
        assert_eq!(sample_rate_to_vban_sr(12345), None);
    }

    #[test]
    fn forwards_to_dest_port_and_blocks_self_loops() {
        let dir = tempdir().unwrap();
        let engine = VbanEngine::new(dir.path().join("vban_config.json"));
        engine
            .add_route("127.0.0.1", "InStream", "127.0.0.1", "OutStream")
            .unwrap();

        let router_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listen_port = router_sock.local_addr().unwrap().port();
        let dest_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        dest_sock
            .set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        let dest_port = dest_sock.local_addr().unwrap().port();
        assert_ne!(listen_port, dest_port);

        let mut pkt = build_vban_header(3, 255, 1, 1, "InStream", 7).to_vec();
        pkt.extend_from_slice(&[0u8; 16]);

        let mut cache = HashMap::new();
        // Separate dest_port forwards and rewrites stream name to dest_port (B3)
        let external_src = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen_port.wrapping_add(1));
        engine.forward_datagram(
            &router_sock,
            &pkt,
            external_src,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            dest_port,
            &mut cache,
        );

        let mut recv_buf = [0u8; 128];
        let (n, _) = dest_sock.recv_from(&mut recv_buf).unwrap();
        assert_eq!(n, pkt.len());
        assert_eq!(extract_stream_name(&recv_buf[8..24]), "OutStream");

        // Self-loop guard blocks same-port local destinations across wildcard binds (B7)
        assert!(would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6980,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            6980,
            &mut cache,
        ));
        assert!(!would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6981,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            6980,
            &mut cache,
        ));
        assert!(!would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6980,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            6980,
            &mut cache,
        ));
    }
}
