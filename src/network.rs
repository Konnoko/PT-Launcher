use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::process::Command;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn hidden_cmd(program: &str) -> Command {
    let mut c = Command::new(program);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Encodes an IPv4 address, port, and optional room name into a compact `PT-<HEX>` invite code.
pub fn encode_invite_code(ip: Ipv4Addr, port: u16, room: &str) -> String {
    let octets = ip.octets();
    let p = port.to_be_bytes();

    // Truncate cleanly on a UTF-8 char boundary (max 16 bytes).
    let mut room_bytes: Vec<u8> = Vec::with_capacity(16);
    for ch in room.trim().chars() {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf).as_bytes();
        if room_bytes.len() + encoded.len() > 16 {
            break;
        }
        room_bytes.extend_from_slice(encoded);
    }

    let mut payload = Vec::with_capacity(8 + room_bytes.len());
    payload.push(1u8); // version
    payload.extend_from_slice(&octets);
    payload.extend_from_slice(&p);
    payload.push(room_bytes.len() as u8);
    payload.extend_from_slice(&room_bytes);

    let checksum = payload
        .iter()
        .fold(0x5Au8, |acc, b| acc.wrapping_add(*b) ^ 0x33);
    payload.push(checksum);

    let mut hex = String::with_capacity(3 + payload.len() * 2);
    hex.push_str("PT-");
    for b in payload {
        hex.push_str(&format!("{b:02X}"));
    }
    hex
}

/// Decodes either a `PT-<HEX>` invite code or a raw `ip` / `ip:port` string.
pub fn decode_invite_or_addr(
    input: &str,
    default_port: u16,
) -> Result<(Ipv4Addr, u16, String), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Ingresa un código de invitación o una dirección IP.".to_string());
    }

    if let Some(hex) = trimmed
        .strip_prefix("PT-")
        .or_else(|| trimmed.strip_prefix("pt-"))
    {
        let hex_clean: String = hex
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
        if hex_clean.len() % 2 != 0 || hex_clean.len() < 18 {
            return Err("Código de invitación inválido (longitud incorrecta).".to_string());
        }
        let mut bytes = Vec::with_capacity(hex_clean.len() / 2);
        for i in (0..hex_clean.len()).step_by(2) {
            let b = u8::from_str_radix(&hex_clean[i..i + 2], 16).map_err(|_| {
                "Código de invitación inválido (caracteres no hexadecimales).".to_string()
            })?;
            bytes.push(b);
        }
        if bytes.len() < 9 {
            return Err("Código de invitación incompleto.".to_string());
        }
        let (data, chk) = bytes.split_at(bytes.len() - 1);
        let expected = data
            .iter()
            .fold(0x5Au8, |acc, b| acc.wrapping_add(*b) ^ 0x33);
        if chk[0] != expected {
            return Err("El código de invitación está dañado o mal copiado.".to_string());
        }
        if data[0] != 1 {
            return Err("Versión de código de invitación no soportada.".to_string());
        }
        let ip = Ipv4Addr::new(data[1], data[2], data[3], data[4]);
        let port = u16::from_be_bytes([data[5], data[6]]);
        let name_len = data[7] as usize;
        if data.len() < 8 + name_len {
            return Err("Código de invitación truncado.".to_string());
        }
        let room = String::from_utf8_lossy(&data[8..8 + name_len])
            .trim()
            .to_string();
        return Ok((ip, port, room));
    }

    if let Some((ip_str, port_str)) = trimmed.split_once(':') {
        let ip: Ipv4Addr = ip_str
            .trim()
            .parse()
            .map_err(|_| format!("Dirección IP inválida: {}", ip_str.trim()))?;
        let port: u16 = port_str
            .trim()
            .parse()
            .map_err(|_| format!("Puerto inválido: {}", port_str.trim()))?;
        return Ok((ip, port, String::new()));
    }

    let ip: Ipv4Addr = trimmed
        .parse()
        .map_err(|_| format!("Formato no válido: '{trimmed}'. Usa un código PT-... o IP:Puerto."))?;
    Ok((ip, default_port, String::new()))
}

#[derive(Clone, Debug)]
pub struct DetectedIp {
    pub label: String,
    pub ip: Ipv4Addr,
    pub is_vpn: bool,
}

/// Detects local LAN and VPN IPv4 addresses (Radmin, Tailscale, ZeroTier, Hamachi, LAN)
/// and always includes `127.0.0.1` ("Local (Offline)").
pub fn detect_local_ips() -> Vec<DetectedIp> {
    let mut found: Vec<DetectedIp> = Vec::new();
    let mut push_unique = |label: String, ip: Ipv4Addr, is_vpn: bool| {
        if ip.is_unspecified() || ip.is_link_local() {
            return;
        }
        if !found.iter().any(|d| d.ip == ip) {
            found.push(DetectedIp { label, ip, is_vpn });
        }
    };

    if let Ok(out) = hidden_cmd("ipconfig").output() {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut current_adapter = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if !line.starts_with(' ') && !line.starts_with('\t') && trimmed.ends_with(':') {
                current_adapter = trimmed.trim_end_matches(':').to_string();
            } else if (trimmed.contains("IPv4") || trimmed.contains("Dirección IPv4"))
                && trimmed.contains(':')
            {
                if let Some((_, rhs)) = trimmed.rsplit_once(':') {
                    let candidate = rhs
                        .trim()
                        .trim_end_matches("(Preferido)")
                        .trim_end_matches("(Preferred)")
                        .trim();
                    if let Ok(ip) = candidate.parse::<Ipv4Addr>() {
                        if !ip.is_loopback() {
                            let (lbl, is_vpn) = classify_ip(ip, &current_adapter);
                            push_unique(lbl, ip, is_vpn);
                        }
                    }
                }
            }
        }
    }

    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(addr)) = sock.local_addr() {
                if !addr.ip().is_loopback() {
                    let (lbl, is_vpn) = classify_ip(*addr.ip(), "Principal");
                    push_unique(lbl, *addr.ip(), is_vpn);
                }
            }
        }
    }

    found.sort_by_key(|d| !d.is_vpn);
    if !found.iter().any(|d| d.ip == Ipv4Addr::LOCALHOST) {
        found.push(DetectedIp {
            label: "Local (Offline)".to_string(),
            ip: Ipv4Addr::LOCALHOST,
            is_vpn: false,
        });
    }
    found
}

fn classify_ip(ip: Ipv4Addr, adapter: &str) -> (String, bool) {
    let o = ip.octets();
    let lower = adapter.to_lowercase();
    let (tag, is_vpn) = if o[0] == 26 || lower.contains("radmin") {
        ("Radmin VPN", true)
    } else if (o[0] == 100 && (64..=127).contains(&o[1])) || lower.contains("tailscale") {
        ("Tailscale", true)
    } else if lower.contains("zerotier") {
        ("ZeroTier", true)
    } else if lower.contains("hamachi") || o[0] == 25 {
        ("Hamachi", true)
    } else if o[0] == 192 && o[1] == 168 {
        ("LAN", false)
    } else if o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) {
        ("Red Privada", false)
    } else {
        ("Red", false)
    };
    (format!("{tag} ({ip})"), is_vpn)
}

pub fn check_tcp(addr: &str, port: u16, timeout_ms: u64) -> bool {
    let target = format!("{addr}:{port}");
    let Ok(sock_addr) = target.parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&sock_addr, Duration::from_millis(timeout_ms)).is_ok()
}

/// Finds the PID of a local process LISTENING on TCP `port` via `netstat`
/// without opening a socket to Priston Tale's server.
pub fn find_pid_listening_on_port(port: u16) -> Option<u32> {
    let out = hidden_cmd("netstat").args(["-ano", "-p", "tcp"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let suffix = format!(":{port}");
    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        if !(upper.contains("LISTENING") || upper.contains("ESCUCHANDO")) {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 && cols[1].ends_with(&suffix) {
            if let Ok(pid) = cols[cols.len() - 1].parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

pub fn is_local_port_listening(port: u16) -> bool {
    find_pid_listening_on_port(port).is_some()
}

pub fn check_sql_server_available() -> (bool, String) {
    if check_tcp("127.0.0.1", 1433, 250) {
        return (true, "SQL Server activo (127.0.0.1:1433)".to_string());
    }
    for svc in ["MSSQL$SQLEXPRESS", "MSSQLSERVER"] {
        if let Ok(out) = hidden_cmd("sc").args(["query", svc]).output() {
            let text = String::from_utf8_lossy(&out.stdout).to_ascii_uppercase();
            if text.contains("RUNNING") {
                return (true, format!("Servicio {svc} activo"));
            } else if text.contains("STOPPED") {
                return (false, format!("{svc} instalado pero detenido"));
            }
        }
    }
    (
        false,
        "SQL Server no detectado (necesario para Host/Offline y crear cuentas)".to_string(),
    )
}

/// Hides console windows (`ConsoleWindowClass`) created via `AllocConsole()`
/// by a spawned child process (such as unpatched `server.dll`).
#[cfg(windows)]
pub fn hide_console_windows_for_pid(target_pid: u32) {
    use core::ffi::c_void;

    type HWnd = *mut c_void;
    type LParam = isize;
    type Bool = i32;

    const SW_HIDE: i32 = 0;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(HWnd, LParam) -> Bool, lparam: LParam) -> Bool;
        fn GetWindowThreadProcessId(hwnd: HWnd, lpdw_process_id: *mut u32) -> u32;
        fn GetClassNameW(hwnd: HWnd, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn IsWindowVisible(hwnd: HWnd) -> Bool;
        fn ShowWindow(hwnd: HWnd, n_cmd_show: i32) -> Bool;
    }

    extern "system" fn enum_cb(hwnd: HWnd, lparam: LParam) -> Bool {
        let target = lparam as u32;
        unsafe {
            let mut win_pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid == target && IsWindowVisible(hwnd) != 0 {
                let mut class_buf = [0u16; 64];
                let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
                if len > 0 {
                    let cls = String::from_utf16_lossy(&class_buf[..len as usize]);
                    if cls == "ConsoleWindowClass" {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
        }
        1
    }

    unsafe {
        EnumWindows(enum_cb, target_pid as LParam);
    }
}

#[cfg(not(windows))]
pub fn hide_console_windows_for_pid(_target_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_invite_code() {
        let ip = Ipv4Addr::new(192, 168, 1, 42);
        let code = encode_invite_code(ip, 10009, "Amigos");
        assert!(code.starts_with("PT-"));
        let (decoded_ip, decoded_port, room) = decode_invite_or_addr(&code, 10009).unwrap();
        assert_eq!(decoded_ip, ip);
        assert_eq!(decoded_port, 10009);
        assert_eq!(room, "Amigos");
    }

    #[test]
    fn parse_raw_ip_and_port() {
        let (ip, port, _) = decode_invite_or_addr("26.12.34.56:10010", 10009).unwrap();
        assert_eq!(ip, Ipv4Addr::new(26, 12, 34, 56));
        assert_eq!(port, 10010);
        let (ip2, port2, _) = decode_invite_or_addr("127.0.0.1", 10009).unwrap();
        assert_eq!(ip2, Ipv4Addr::LOCALHOST);
        assert_eq!(port2, 10009);
    }

    #[test]
    fn rejects_corrupted_code() {
        let mut code = encode_invite_code(Ipv4Addr::new(10, 0, 0, 5), 10009, "Test");
        let last = code.pop().unwrap();
        code.push(if last == '0' { '1' } else { '0' });
        assert!(decode_invite_or_addr(&code, 10009).is_err());
    }
}
