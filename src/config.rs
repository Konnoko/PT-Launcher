use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct DatabaseConfig {
    pub server: String,
    pub database: String,
    pub user: String,
    pub password: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            server: r".\SQLEXPRESS".to_string(),
            database: "UserDB".to_string(),
            user: "sa".to_string(),
            password: String::new(),
        }
    }
}

/// Reads an INI value for `[section] key=value` (case-insensitive section & key).
pub fn read_ini_value(path: &Path, section: &str, key: &str) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let sec_target = section.to_ascii_lowercase();
    let key_target = key.to_ascii_lowercase();
    let mut in_section = false;

    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            let name = t[1..t.len() - 1].trim().to_ascii_lowercase();
            in_section = name == sec_target;
            continue;
        }
        if in_section {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim().to_ascii_lowercase() == key_target {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

/// Updates or inserts specific keys inside `[section]` while preserving all other keys,
/// comments, and sections (e.g. `World=`, `Seasonal=` in `[Server]`).
pub fn upsert_ini_keys(
    path: &Path,
    section: &str,
    entries: &[(&str, String)],
) -> Result<(), String> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let sec_target = section.to_ascii_lowercase();
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut found_section = false;
    let mut written = vec![false; entries.len()];

    for raw_line in existing.lines() {
        let t = raw_line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            if in_section {
                flush_missing_keys(&mut out_lines, entries, &mut written);
                in_section = false;
            }
            let name = t[1..t.len() - 1].trim().to_ascii_lowercase();
            if name == sec_target {
                found_section = true;
                in_section = true;
                out_lines.push(format!("[{section}]"));
                continue;
            }
            out_lines.push(raw_line.to_string());
            continue;
        }

        if in_section && !t.starts_with('#') && !t.starts_with(';') {
            if let Some((k, _)) = t.split_once('=') {
                let k_lower = k.trim().to_ascii_lowercase();
                if let Some(pos) = entries
                    .iter()
                    .position(|(ek, _)| ek.to_ascii_lowercase() == k_lower)
                {
                    if !written[pos] {
                        out_lines.push(format!("{}={}", entries[pos].0, entries[pos].1));
                        written[pos] = true;
                    }
                    continue;
                }
            }
        }

        out_lines.push(raw_line.to_string());
    }

    if in_section {
        flush_missing_keys(&mut out_lines, entries, &mut written);
    } else if !found_section {
        if let Some(last) = out_lines.last() {
            if !last.trim().is_empty() {
                out_lines.push(String::new());
            }
        }
        out_lines.push(format!("[{section}]"));
        for (k, v) in entries {
            out_lines.push(format!("{k}={v}"));
        }
    }

    let mut out = out_lines.join("\r\n");
    if !out.is_empty() {
        out.push_str("\r\n");
    }

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(path, out).map_err(|e| format!("No se pudo escribir {}: {e}", path.display()))
}

fn flush_missing_keys(
    out_lines: &mut Vec<String>,
    entries: &[(&str, String)],
    written: &mut [bool],
) {
    let mut trailing_blanks = 0usize;
    while out_lines
        .last()
        .map(|l| l.trim().is_empty())
        .unwrap_or(false)
    {
        out_lines.pop();
        trailing_blanks += 1;
    }

    for (i, (k, v)) in entries.iter().enumerate() {
        if !written[i] {
            out_lines.push(format!("{k}={v}"));
            written[i] = true;
        }
    }

    for _ in 0..trailing_blanks {
        out_lines.push(String::new());
    }
}

/// Reads the SQL Server connection settings from `[Database]` in `server.ini`,
/// matching `Server/server/SQLConnection.cpp` (UserDB_* overrides fallback to base keys).
pub fn read_database_config(server_ini_path: &Path) -> DatabaseConfig {
    let server = read_ini_value(server_ini_path, "Database", "UserDB_Host")
        .filter(|s| !s.is_empty())
        .or_else(|| read_ini_value(server_ini_path, "Database", "Host"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| r".\SQLEXPRESS".to_string());

    let user = read_ini_value(server_ini_path, "Database", "UserDB_User")
        .filter(|s| !s.is_empty())
        .or_else(|| read_ini_value(server_ini_path, "Database", "User"))
        .unwrap_or_default();

    let password = read_ini_value(server_ini_path, "Database", "UserDB_Password")
        .filter(|s| !s.is_empty())
        .or_else(|| read_ini_value(server_ini_path, "Database", "Password"))
        .unwrap_or_default();

    DatabaseConfig {
        server,
        database: "UserDB".to_string(),
        user,
        password,
    }
}

/// Resolves the `Files` root folder from the executable location or working directory.
pub fn locate_files_root() -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
            candidates.push(dir.join("Files"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("Files"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("Files"));
                    if let Some(p3) = p2.parent() {
                        candidates.push(p3.join("Files"));
                    }
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.clone());
        candidates.push(cwd.join("Files"));
        if let Some(p) = cwd.parent() {
            candidates.push(p.join("Files"));
        }
    }

    for c in candidates {
        if c.join("Game").exists() && c.join("Server").exists() {
            return c;
        }
    }
    PathBuf::from("Files")
}

/// Updates `[Server]`, `[LoginServer]`, and `[GameServer1]` in `server.ini` while
/// preserving existing keys such as `World`, `Seasonal`, and `Version`.
///
/// NOTE: `IP` is intentionally written before `IP2`/`IP3` to avoid the prefix bug in
/// `shared/CConfigFile.cpp` (`FindKey` compares `key` instead of `key=`).
pub fn apply_server_ini(
    server_ini_path: &Path,
    server_type: &str,
    server_name: &str,
    public_ip: &str,
    login_port: u16,
    game_port: u16,
    max_users: u16,
) -> Result<(), String> {
    let version = read_ini_value(server_ini_path, "Server", "Version")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "1017".into());

    let server_entries = [
        ("Version", version),
        ("GameServers", "1".into()),
        ("Type", server_type.into()),
        ("MaxUsers", max_users.to_string()),
    ];
    let login_entries = [
        ("ID", "0".into()),
        ("Name", server_name.into()),
        ("IP", public_ip.into()),
        ("IP2", public_ip.into()),
        ("IP3", public_ip.into()),
        ("NetIP", "127.0.0.1".into()),
        ("Port", login_port.to_string()),
        ("MaxUsers", max_users.to_string()),
    ];
    let game_entries = [
        ("ID", "1".into()),
        ("Name", server_name.into()),
        ("IP", public_ip.into()),
        ("IP2", public_ip.into()),
        ("IP3", public_ip.into()),
        ("NetIP", "127.0.0.1".into()),
        ("Port", game_port.to_string()),
        ("MaxUsers", max_users.to_string()),
    ];

    upsert_ini_keys(server_ini_path, "Server", &server_entries)?;
    upsert_ini_keys(server_ini_path, "LoginServer", &login_entries)?;
    upsert_ini_keys(server_ini_path, "GameServer1", &game_entries)?;
    Ok(())
}

/// Writes the `[Network]` section into `Files\Game\game.ini` so a patched C++ client (`game.dll`)
/// reads the exact mode, server IP, port, invite code and local Rust IPC port.
pub fn apply_game_network_ini(
    game_ini_path: &Path,
    mode: &str,
    host_ip: &str,
    port: u16,
    invite_code: &str,
    control_port: u16,
    server_name: &str,
) -> Result<(), String> {
    let entries = [
        ("Mode", mode.into()),
        ("HostIP", host_ip.into()),
        ("Port", port.to_string()),
        ("InviteCode", invite_code.into()),
        ("ControlPort", control_port.to_string()),
        ("ServerName", server_name.into()),
    ];
    upsert_ini_keys(game_ini_path, "Network", &entries)
}

/// Returns the shared portable SQLite database path (`Files\Server\data\priston.db`).
pub fn sqlite_db_path(files_root: &Path) -> PathBuf {
    files_root.join("Server").join("data").join("priston.db")
}

/// Returns true when the server should run in zero-dependency SQLite mode:
/// `[Database] Engine=SQLite` in `login-server\server.ini`, or auto-detected when
/// `Engine` is unset and `priston.db` already exists.
pub fn is_sqlite_mode(files_root: &Path) -> bool {
    let login_ini = files_root
        .join("Server")
        .join("login-server")
        .join("server.ini");
    if let Some(engine) = read_ini_value(&login_ini, "Database", "Engine") {
        let e = engine.trim().to_ascii_lowercase();
        if e == "sqlite" {
            return true;
        }
        if e == "mssql" || e == "sqlserver" || e == "odbc" {
            return false;
        }
    }
    sqlite_db_path(files_root).exists()
}

/// Writes `[Database] Engine=` and `SQLitePath=` into a `server.ini` file while preserving
/// existing SQL Server keys so switching back remains instant.
pub fn set_database_engine(
    server_ini_path: &Path,
    engine: &str,
    sqlite_path: &str,
) -> Result<(), String> {
    let entries = [
        ("Engine", engine.to_string()),
        ("SQLitePath", sqlite_path.to_string()),
    ];
    upsert_ini_keys(server_ini_path, "Database", &entries)
}


/// Real `[Event]` keys read by `Server/server/servercore.cpp`.
#[derive(Clone, Debug)]
pub struct ServerRatesConfig {
    pub rate_exp: i32,
    pub event_exp: i32,
    pub bellatra: bool,
    pub siege_war: bool,
    pub wanted_moriph: bool,
    pub wanted_wolf: bool,
    pub monster_damage_reduce: bool,
    pub mimic: bool,
    pub halloween: bool,
    pub christmas: bool,
    pub easter: bool,
    pub star_wars: bool,
    pub bee: bool,
    pub event_girl_free: bool,
    pub aging_free: bool,
}

impl Default for ServerRatesConfig {
    fn default() -> Self {
        Self {
            rate_exp: 1,
            event_exp: 0,
            bellatra: true,
            siege_war: false,
            wanted_moriph: false,
            wanted_wolf: false,
            monster_damage_reduce: false,
            mimic: false,
            halloween: false,
            christmas: false,
            easter: false,
            star_wars: false,
            bee: false,
            event_girl_free: false,
            aging_free: false,
        }
    }
}

fn read_ini_on_off(path: &Path, section: &str, key: &str, default_val: bool) -> bool {
    match read_ini_value(path, section, key) {
        Some(v) => {
            let l = v.trim().to_ascii_lowercase();
            matches!(l.as_str(), "on" | "true" | "1" | "yes")
        }
        None => default_val,
    }
}

fn on_off(b: bool) -> String {
    if b { "On".to_string() } else { "Off".to_string() }
}

pub fn read_rates_config(game_server_ini: &Path) -> ServerRatesConfig {
    let mut cfg = ServerRatesConfig::default();
    if let Some(v) = read_ini_value(game_server_ini, "Event", "RateExp") {
        if let Ok(n) = v.trim().parse::<i32>() {
            cfg.rate_exp = n.max(1);
        }
    }
    if let Some(v) = read_ini_value(game_server_ini, "Event", "EventExp") {
        if let Ok(n) = v.trim().parse::<i32>() {
            cfg.event_exp = n.max(0);
        }
    }
    cfg.bellatra = read_ini_on_off(game_server_ini, "Event", "Bellatra", cfg.bellatra);
    cfg.siege_war = read_ini_on_off(game_server_ini, "Event", "SiegeWar", cfg.siege_war);
    cfg.wanted_moriph = read_ini_on_off(game_server_ini, "Event", "WantedMoriph", cfg.wanted_moriph);
    cfg.wanted_wolf = read_ini_on_off(game_server_ini, "Event", "WantedWolf", cfg.wanted_wolf);
    cfg.monster_damage_reduce = read_ini_on_off(game_server_ini, "Event", "MonsterDamageReduce", cfg.monster_damage_reduce);
    cfg.mimic = read_ini_on_off(game_server_ini, "Event", "Mimic", cfg.mimic);
    cfg.halloween = read_ini_on_off(game_server_ini, "Event", "Halloween", cfg.halloween);
    cfg.christmas = read_ini_on_off(game_server_ini, "Event", "Christmas", cfg.christmas);
    cfg.easter = read_ini_on_off(game_server_ini, "Event", "Easter", cfg.easter);
    cfg.star_wars = read_ini_on_off(game_server_ini, "Event", "StarWars", cfg.star_wars);
    cfg.bee = read_ini_on_off(game_server_ini, "Event", "Bee", cfg.bee);
    cfg.event_girl_free = read_ini_on_off(game_server_ini, "Event", "EventGirlFree", cfg.event_girl_free);
    cfg.aging_free = read_ini_on_off(game_server_ini, "Event", "AgingFree", cfg.aging_free);
    cfg
}

pub fn save_rates_config(ini_path: &Path, cfg: &ServerRatesConfig) -> Result<(), String> {
    let entries = [
        ("RateExp", cfg.rate_exp.max(1).to_string()),
        ("EventExp", cfg.event_exp.max(0).to_string()),
        ("Bellatra", on_off(cfg.bellatra)),
        ("SiegeWar", on_off(cfg.siege_war)),
        ("WantedMoriph", on_off(cfg.wanted_moriph)),
        ("WantedWolf", on_off(cfg.wanted_wolf)),
        ("MonsterDamageReduce", on_off(cfg.monster_damage_reduce)),
        ("Mimic", on_off(cfg.mimic)),
        ("Halloween", on_off(cfg.halloween)),
        ("Christmas", on_off(cfg.christmas)),
        ("Easter", on_off(cfg.easter)),
        ("StarWars", on_off(cfg.star_wars)),
        ("Bee", on_off(cfg.bee)),
        ("EventGirlFree", on_off(cfg.event_girl_free)),
        ("AgingFree", on_off(cfg.aging_free)),
    ];
    upsert_ini_keys(ini_path, "Event", &entries)
}
