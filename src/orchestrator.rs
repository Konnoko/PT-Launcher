use serde::Serialize;
use serde_json::json;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::{
    apply_game_network_ini, apply_server_ini, is_sqlite_mode, locate_files_root,
    set_database_engine, sqlite_db_path,
};
#[cfg(windows)]
use crate::network::CREATE_NO_WINDOW;
use crate::network::{
    check_sql_server_available, check_tcp, decode_invite_or_addr, detect_local_ips,
    encode_invite_code, find_pid_listening_on_port, hidden_cmd, hide_console_windows_for_pid,
    is_local_port_listening, DetectedIp,
};

pub const DEFAULT_LOGIN_PORT: u16 = 10009;
pub const DEFAULT_GAME_PORT: u16 = 10007;
pub const CONTROL_IPC_PORT: u16 = 19510;
const MAX_LOG_ENTRIES: usize = 1500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunMode {
    Offline,
    Host,
    Join,
}

impl RunMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunMode::Offline => "offline",
            RunMode::Host => "host",
            RunMode::Join => "join",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogSource {
    Launcher,
    Login,
    Game,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub source: LogSource,
    pub line: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct StatusSnapshot {
    pub mode: String,
    pub host_ip: String,
    pub port: u16,
    pub game_port: u16,
    pub room_name: String,
    pub invite_code: String,
    pub login_up: bool,
    pub game_up: bool,
    pub sql_up: bool,
    pub sql_message: String,
    pub login_pid: Option<u32>,
    pub game_pid: Option<u32>,
    pub files_root: String,
    pub local_ips: Vec<String>,
}

pub struct AppState {
    pub files_root: PathBuf,
    pub mode: RunMode,
    pub host_ip: String,
    pub login_port: u16,
    pub game_port: u16,
    pub room_name: String,
    pub join_input: String,
    pub invite_code: String,
    pub max_users: u16,
    pub stop_on_exit: bool,

    pub detected_ips: Vec<DetectedIp>,
    pub login_up: bool,
    pub game_up: bool,
    pub sql_up: bool,
    pub sql_message: String,

    login_proc: Option<Child>,
    game_proc: Option<Child>,
    login_tail_stop: Option<Arc<AtomicBool>>,
    game_tail_stop: Option<Arc<AtomicBool>>,
    last_login_msg: String,
    last_game_msg: String,

    pub logs: VecDeque<LogEntry>,
    pub last_error: Option<String>,
    pub refresh_requested: Arc<AtomicBool>,
}

impl AppState {
    pub fn new() -> Self {
        let files_root = locate_files_root();
        let detected_ips = detect_local_ips();
        let default_ip = detected_ips
            .iter()
            .find(|d| !d.ip.is_loopback())
            .map(|d| d.ip)
            .unwrap_or(Ipv4Addr::LOCALHOST);
        let invite_code = encode_invite_code(default_ip, DEFAULT_LOGIN_PORT, "MiSala");

        let mut s = Self {
            files_root,
            mode: RunMode::Offline,
            host_ip: "127.0.0.1".to_string(),
            login_port: DEFAULT_LOGIN_PORT,
            game_port: DEFAULT_GAME_PORT,
            room_name: "MiSala".to_string(),
            join_input: String::new(),
            invite_code,
            max_users: 20,
            stop_on_exit: true,
            detected_ips,
            login_up: false,
            game_up: false,
            sql_up: false,
            sql_message: "Verificando...".to_string(),
            login_proc: None,
            game_proc: None,
            login_tail_stop: None,
            game_tail_stop: None,
            last_login_msg: String::new(),
            last_game_msg: String::new(),
            logs: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            last_error: None,
            refresh_requested: Arc::new(AtomicBool::new(true)),
        };
        s.log(format!("Carpeta Files detectada: {}", s.files_root.display()));
        s
    }

    fn timestamp() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 86_400)
            .unwrap_or(0);
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    }

    fn push_entry(&mut self, source: LogSource, line: String) {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry { source, line });
    }

    pub fn log(&mut self, msg: impl Into<String>) {
        let ts = Self::timestamp();
        self.push_entry(LogSource::Launcher, format!("[{ts}] [LAUNCHER] {}", msg.into()));
    }

    pub fn push_server_log(&mut self, source: LogSource, raw: &str) {
        let cleaned = raw.trim_end_matches(&['\r', '\n'][..]).trim();
        if cleaned.is_empty() {
            return;
        }
        let key = normalize_log_dedup_key(cleaned);
        match source {
            LogSource::Login => {
                if !key.is_empty() && key == self.last_login_msg {
                    return;
                }
                self.last_login_msg = key;
                self.push_entry(source, format!("[LOGIN] {cleaned}"));
            }
            LogSource::Game => {
                if !key.is_empty() && key == self.last_game_msg {
                    return;
                }
                self.last_game_msg = key;
                self.push_entry(source, format!("[GAME] {cleaned}"));
            }
            LogSource::Launcher => self.log(cleaned),
        }
    }

    pub fn clear_logs(&mut self, filter: Option<LogSource>) {
        match filter {
            None => self.logs.clear(),
            Some(src) => self.logs.retain(|e| e.source != src),
        }
    }

    pub fn login_dir(&self) -> PathBuf {
        self.files_root.join("Server").join("login-server")
    }

    pub fn game_srv_dir(&self) -> PathBuf {
        self.files_root.join("Server").join("game-server")
    }

    pub fn sqlite_path(&self) -> PathBuf {
        sqlite_db_path(&self.files_root)
    }

    pub fn is_sqlite_active(&self) -> bool {
        is_sqlite_mode(&self.files_root)
    }

    pub fn set_sqlite_enabled(&mut self, use_sqlite: bool) -> Result<(), String> {
        let engine = if use_sqlite { "SQLite" } else { "MSSQL" };
        let rel = r"..\data\priston.db";
        let login_ini = self.login_dir().join("server.ini");
        let game_ini = self.game_srv_dir().join("server.ini");
        if login_ini.exists() {
            set_database_engine(&login_ini, engine, rel)?;
        }
        if game_ini.exists() {
            set_database_engine(&game_ini, engine, rel)?;
        }
        self.log(format!("Motor de base de datos establecido en: {engine}"));
        self.request_refresh();
        Ok(())
    }

    pub fn client_dir(&self) -> PathBuf {
        self.files_root.join("Game")
    }

    pub fn request_refresh(&self) {
        self.refresh_requested.store(true, Ordering::Release);
    }

    pub fn reap_children(&mut self) {
        if let Some(child) = self.login_proc.as_mut() {
            if let Ok(Some(code)) = child.try_wait() {
                self.log(format!("LoginServer terminó ({code})."));
                self.login_proc = None;
                if let Some(flag) = self.login_tail_stop.take() {
                    flag.store(true, Ordering::Release);
                }
            }
        }
        if let Some(child) = self.game_proc.as_mut() {
            if let Ok(Some(code)) = child.try_wait() {
                self.log(format!("GameServer terminó ({code})."));
                self.game_proc = None;
                if let Some(flag) = self.game_tail_stop.take() {
                    flag.store(true, Ordering::Release);
                }
            }
        }
    }

    pub fn apply_status_update(
        &mut self,
        login_up: bool,
        game_up: bool,
        sql_up: bool,
        sql_message: String,
    ) {
        self.reap_children();
        self.login_up = login_up;
        self.game_up = game_up;
        self.sql_up = sql_up;
        self.sql_message = sql_message;
        let _ = self.write_status_file();
    }

    pub fn refresh_ips(&mut self) {
        self.detected_ips = detect_local_ips();
        self.log(format!("Interfaces detectadas: {}", self.detected_ips.len()));
    }

    pub fn snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            mode: self.mode.as_str().to_string(),
            host_ip: self.host_ip.clone(),
            port: self.login_port,
            game_port: self.game_port,
            room_name: self.room_name.clone(),
            invite_code: self.invite_code.clone(),
            login_up: self.login_up,
            game_up: self.game_up,
            sql_up: self.sql_up,
            sql_message: self.sql_message.clone(),
            login_pid: self.login_proc.as_ref().map(|c| c.id()),
            game_pid: self.game_proc.as_ref().map(|c| c.id()),
            files_root: self.files_root.display().to_string(),
            local_ips: self.detected_ips.iter().map(|d| d.ip.to_string()).collect(),
        }
    }

    pub fn set_offline_mode(&mut self) -> Result<(), String> {
        self.mode = RunMode::Offline;
        self.host_ip = "127.0.0.1".to_string();
        self.login_port = DEFAULT_LOGIN_PORT;
        self.game_port = DEFAULT_GAME_PORT;
        self.invite_code = encode_invite_code(Ipv4Addr::LOCALHOST, self.login_port, "Offline");
        self.apply_configs()?;
        self.request_refresh();
        self.log("Modo Offline aplicado (127.0.0.1:10009 / 10007).");
        Ok(())
    }

    pub fn set_host_mode(&mut self, public_ip: &str, port: u16) -> Result<String, String> {
        let parsed: Ipv4Addr = public_ip
            .trim()
            .parse()
            .map_err(|_| format!("IP de host inválida: '{}'", public_ip.trim()))?;
        self.mode = RunMode::Host;
        self.host_ip = parsed.to_string();
        self.login_port = port;
        self.game_port = DEFAULT_GAME_PORT;
        self.invite_code = encode_invite_code(parsed, self.login_port, &self.room_name);
        self.apply_configs()?;
        self.request_refresh();
        if parsed.is_loopback() {
            self.log(
                "Aviso: la IP seleccionada es 127.0.0.1; tus amigos necesitarán tu IP LAN o VPN (Radmin/Tailscale/ZeroTier).",
            );
        } else {
            self.log(format!(
                "Modo Host aplicado ({}:{}) — Código: {}",
                self.host_ip, self.login_port, self.invite_code
            ));
        }
        Ok(self.invite_code.clone())
    }

    pub fn set_join_mode(&mut self, target: &str) -> Result<(String, u16), String> {
        let (ip, port, room) = decode_invite_or_addr(target, DEFAULT_LOGIN_PORT)?;
        self.mode = RunMode::Join;
        self.host_ip = ip.to_string();
        self.login_port = port;
        if !room.is_empty() {
            self.room_name = room;
        }
        self.invite_code = encode_invite_code(ip, port, &self.room_name);
        self.join_input = target.trim().to_string();

        let game_ini = self.client_dir().join("game.ini");
        apply_game_network_ini(
            &game_ini,
            "join",
            &self.host_ip,
            self.login_port,
            &self.invite_code,
            CONTROL_IPC_PORT,
            &self.room_name,
        )?;
        let _ = self.write_status_file();
        self.request_refresh();
        self.log(format!(
            "Modo Unirse configurado hacia {}:{}",
            self.host_ip, self.login_port
        ));
        Ok((self.host_ip.clone(), self.login_port))
    }

    pub fn apply_configs(&mut self) -> Result<(), String> {
        let login_ini = self.login_dir().join("server.ini");
        let game_srv_ini = self.game_srv_dir().join("server.ini");
        let client_ini = self.client_dir().join("game.ini");

        if self.mode != RunMode::Join {
            let public_ip = if self.mode == RunMode::Offline {
                "127.0.0.1"
            } else {
                self.host_ip.as_str()
            };
            let server_name = if self.room_name.trim().is_empty() {
                "Babel"
            } else {
                self.room_name.trim()
            };
            apply_server_ini(
                &login_ini,
                "LoginServer",
                server_name,
                public_ip,
                self.login_port,
                self.game_port,
                self.max_users,
            )?;
            apply_server_ini(
                &game_srv_ini,
                "GameServer1",
                server_name,
                public_ip,
                self.login_port,
                self.game_port,
                self.max_users,
            )?;
        }

        let client_connect_ip = if self.mode == RunMode::Join {
            self.host_ip.as_str()
        } else {
            "127.0.0.1"
        };
        apply_game_network_ini(
            &client_ini,
            self.mode.as_str(),
            client_connect_ip,
            self.login_port,
            &self.invite_code,
            CONTROL_IPC_PORT,
            &self.room_name,
        )?;
        let _ = self.write_status_file();
        Ok(())
    }

    fn write_status_file(&self) -> Result<(), String> {
        let status_path = self.client_dir().join("network_status.ini");
        let content = format!(
            "[Status]\r\nMode={}\r\nHostIP={}\r\nPort={}\r\nGamePort={}\r\nRoomName={}\r\nInviteCode={}\r\nLoginUp={}\r\nGameUp={}\r\nSqlUp={}\r\nControlPort={}\r\n",
            self.mode.as_str(),
            self.host_ip,
            self.login_port,
            self.game_port,
            self.room_name,
            self.invite_code,
            if self.login_up { 1 } else { 0 },
            if self.game_up { 1 } else { 0 },
            if self.sql_up { 1 } else { 0 },
            CONTROL_IPC_PORT
        );
        if let Some(p) = status_path.parent() {
            let _ = fs::create_dir_all(p);
        }
        fs::write(&status_path, content).map_err(|e| e.to_string())
    }

    pub fn start_servers(&mut self, shared: &Arc<Mutex<AppState>>) -> Result<(), String> {
        if self.mode == RunMode::Join {
            return Err("En modo Unirse no necesitas iniciar servidores locales.".to_string());
        }
        self.apply_configs()?;

        let (sql_ok, sql_msg) = if self.is_sqlite_active() {
            let p = self.sqlite_path();
            if p.exists() {
                (true, format!("SQLite local activo ({})", p.display()))
            } else {
                (false, format!("Falta {} (migra desde SQL Server)", p.display()))
            }
        } else {
            check_sql_server_available()
        };
        self.sql_up = sql_ok;
        self.sql_message = sql_msg.clone();
        if !sql_ok {
            self.log(format!("Aviso SQL: {sql_msg}"));
        }

        if self.login_proc.is_none() && !is_local_port_listening(self.login_port) {
            let dir = self.login_dir();
            let exe = dir.join("Server.exe");
            if !exe.exists() {
                return Err(format!("No se encontró {}", exe.display()));
            }
            let prev_log_size = fs::metadata(dir.join("Log.txt")).map(|m| m.len()).ok();
            let child = spawn_embedded_server(&exe, &dir, LogSource::Login, shared)
                .map_err(|e| format!("Error iniciando LoginServer: {e}"))?;
            let pid = child.id();
            self.log(format!(
                "LoginServer iniciado oculto (PID {pid}) — logs integrados aquí."
            ));
            let stop_flag = spawn_log_tailer(
                dir.join("Log.txt"),
                prev_log_size,
                LogSource::Login,
                Arc::clone(shared),
            );
            self.login_tail_stop = Some(stop_flag);
            self.login_proc = Some(child);
        } else {
            self.log("LoginServer ya está ejecutándose.");
        }

        if self.game_proc.is_none() && !is_local_port_listening(self.game_port) {
            let dir = self.game_srv_dir();
            let exe = dir.join("Server.exe");
            if !exe.exists() {
                return Err(format!("No se encontró {}", exe.display()));
            }
            let prev_log_size = fs::metadata(dir.join("Log.txt")).map(|m| m.len()).ok();
            let child = spawn_embedded_server(&exe, &dir, LogSource::Game, shared)
                .map_err(|e| format!("Error iniciando GameServer: {e}"))?;
            let pid = child.id();
            self.log(format!(
                "GameServer iniciado oculto (PID {pid}) — logs integrados aquí."
            ));
            let stop_flag = spawn_log_tailer(
                dir.join("Log.txt"),
                prev_log_size,
                LogSource::Game,
                Arc::clone(shared),
            );
            self.game_tail_stop = Some(stop_flag);
            self.game_proc = Some(child);
        } else {
            self.log("GameServer ya está ejecutándose.");
        }

        self.request_refresh();
        Ok(())
    }

    pub fn stop_servers(&mut self) {
        if let Some(flag) = self.game_tail_stop.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(flag) = self.login_tail_stop.take() {
            flag.store(true, Ordering::Release);
        }

        if let Some(mut c) = self.game_proc.take() {
            stop_child_gracefully(&mut c);
            self.log("GameServer detenido.");
        } else if let Some(pid) = find_pid_listening_on_port(self.game_port) {
            kill_pid_tree(pid, true);
            self.log(format!("GameServer externo detenido (PID {pid})."));
        }

        if let Some(mut c) = self.login_proc.take() {
            stop_child_gracefully(&mut c);
            self.log("LoginServer detenido.");
        } else if let Some(pid) = find_pid_listening_on_port(self.login_port) {
            kill_pid_tree(pid, true);
            self.log(format!("LoginServer externo detenido (PID {pid})."));
        }

        let _ = fs::remove_file(self.game_srv_dir().join("online_players.txt"));
        let _ = fs::remove_file(self.game_srv_dir().join("launcher_cmd.txt"));
        self.login_up = is_local_port_listening(self.login_port);
        self.game_up = is_local_port_listening(self.game_port);
        let _ = self.write_status_file();
        self.request_refresh();
    }

    pub fn launch_game(&mut self) -> Result<(), String> {
        self.apply_configs()?;
        let exe = self.client_dir().join("Game.exe");
        if !exe.exists() {
            return Err(format!("No se encontró {}", exe.display()));
        }
        let child = Command::new(&exe)
            .current_dir(self.client_dir())
            .spawn()
            .map_err(|e| format!("No se pudo lanzar Game.exe: {e}"))?;
        self.log(format!("Game.exe lanzado (PID {}).", child.id()));
        Ok(())
    }

    pub fn open_files_folder(&self) {
        let _ = Command::new("explorer").arg(&self.files_root).spawn();
    }

    pub fn open_log_file(&self, source: LogSource) {
        let path = match source {
            LogSource::Login => self.login_dir().join("Log.txt"),
            LogSource::Game => self.game_srv_dir().join("Log.txt"),
            LogSource::Launcher => self.files_root.clone(),
        };
        if path.exists() {
            let _ = Command::new("explorer").arg(&path).spawn();
        }
    }

    pub fn send_game_command(&mut self, cmd_line: &str) -> Result<(), String> {
        if !self.game_up {
            return Err("El servidor del mundo está apagado. Inícialo primero.".to_string());
        }
        let cmd_path = self.game_srv_dir().join("launcher_cmd.txt");
        if let Some(parent) = cmd_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&cmd_path)
            .map_err(|e| format!("No se pudo enviar orden al servidor: {e}"))?;
        writeln!(f, "{cmd_line}")
            .map_err(|e| format!("Error escribiendo orden al servidor: {e}"))?;
        self.log(format!("Orden enviada al servidor: {cmd_line}"));
        Ok(())
    }

    /// Returns `(bridge_ready, online_players)`.
    /// `bridge_ready` is true once the updated `server.dll` (`GameServer`)
    /// has created `online_players.txt` (even if 0 players are in-game yet).
    pub fn read_online_players(&self) -> (bool, Vec<(String, i32, i32)>) {
        if !self.game_up {
            return (false, Vec::new());
        }
        let path = self.game_srv_dir().join("online_players.txt");
        let Ok(content) = fs::read_to_string(path) else {
            return (false, Vec::new());
        };
        let mut out = Vec::new();
        for line in content.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let mut parts = t.split('|');
            let name = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let map_id = parts
                .next()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .unwrap_or(0);
            let level = parts
                .next()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .unwrap_or(1);
            out.push((name.to_string(), map_id, level));
        }
        (true, out)
    }
}

fn spawn_embedded_server(
    exe: &Path,
    dir: &Path,
    source: LogSource,
    shared: &Arc<Mutex<AppState>>,
) -> Result<Child, std::io::Error> {
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir)
        .env("PT_EMBEDDED_LOGS", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let pid = child.id();

    #[cfg(windows)]
    {
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                hide_console_windows_for_pid(pid);
                thread::sleep(Duration::from_millis(120));
            }
        });
    }

    if let Some(stdout) = child.stdout.take() {
        let s = Arc::clone(shared);
        thread::spawn(move || read_pipe_lines(stdout, source, s));
    }
    if let Some(stderr) = child.stderr.take() {
        let s = Arc::clone(shared);
        thread::spawn(move || read_pipe_lines(stderr, source, s));
    }

    Ok(child)
}

fn read_pipe_lines<R: Read>(reader: R, source: LogSource, shared: Arc<Mutex<AppState>>) {
    let mut buf_reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match buf_reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                if let Ok(mut st) = shared.lock() {
                    st.push_server_log(source, &text);
                }
            }
            Err(_) => break,
        }
    }
}

/// Tails `Log.txt` in real time so server logs stay inside the launcher even if
/// `server.dll` calls `freopen("conout$", "w", stdout)` after `AllocConsole()`.
fn spawn_log_tailer(
    path: PathBuf,
    prev_size: Option<u64>,
    source: LogSource,
    shared: Arc<Mutex<AppState>>,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    thread::spawn(move || {
        let mut offset: u64 = prev_size.unwrap_or(0);
        let rotate_deadline = Instant::now() + Duration::from_secs(3);
        while !stop_flag.load(Ordering::Acquire) && Instant::now() < rotate_deadline {
            if let Ok(meta) = fs::metadata(&path) {
                let len = meta.len();
                if prev_size.is_none() || len < offset {
                    offset = 0;
                    break;
                }
            } else {
                offset = 0;
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }

        let mut line_buf = Vec::with_capacity(512);
        while !stop_flag.load(Ordering::Acquire) {
            if let Ok(mut file) = File::open(&path) {
                if let Ok(meta) = file.metadata() {
                    let len = meta.len();
                    if len < offset {
                        offset = 0;
                    }
                    if len > offset && file.seek(SeekFrom::Start(offset)).is_ok() {
                        let mut reader = BufReader::new(file);
                        loop {
                            line_buf.clear();
                            match reader.read_until(b'\n', &mut line_buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    offset += n as u64;
                                    let text = String::from_utf8_lossy(&line_buf);
                                    if let Ok(mut st) = shared.lock() {
                                        st.push_server_log(source, &text);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(350));
        }
    });

    stop
}

fn normalize_log_dedup_key(s: &str) -> String {
    let mut t = s.trim();
    if let Some((_, rest)) = t.split_once(":\t") {
        t = rest.trim();
    }
    t.trim_start_matches("[STATUS]")
        .trim_start_matches("[WARN]")
        .trim_start_matches("[ERROR]")
        .trim_start_matches("STATUS:")
        .trim_start_matches("WARN:")
        .trim_start_matches("ERROR:")
        .trim()
        .to_string()
}

fn stop_child_gracefully(child: &mut Child) {
    let pid = child.id();
    kill_pid_tree(pid, false);

    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    kill_pid_tree(pid, true);
    let _ = child.kill();
    let _ = child.wait();
}

fn kill_pid_tree(pid: u32, force: bool) {
    let pid_str = pid.to_string();
    let mut args = vec!["/PID", pid_str.as_str(), "/T"];
    if force {
        args.push("/F");
    }
    let _ = hidden_cmd("taskkill").args(args).output();
}

/// Polls LoginServer, GameServer, and SQL Server off the UI thread so egui
/// and the local HTTP IPC server never freeze.
pub fn start_status_monitor(shared: Arc<Mutex<AppState>>, shutdown: Arc<AtomicBool>) {
    let wake_flag = {
        let s = shared.lock().unwrap();
        Arc::clone(&s.refresh_requested)
    };

    thread::spawn(move || {
        while !shutdown.load(Ordering::Acquire) {
            let (mode, host_ip, login_port, game_port) = {
                let Ok(s) = shared.lock() else {
                    break;
                };
                (s.mode, s.host_ip.clone(), s.login_port, s.game_port)
            };

            let (login_up, game_up) = if mode == RunMode::Join {
                (
                    check_tcp(&host_ip, login_port, 180),
                    check_tcp(&host_ip, game_port, 180),
                )
            } else {
                (
                    is_local_port_listening(login_port),
                    is_local_port_listening(game_port),
                )
            };

            let (sql_up, sql_msg) = {
                let files_root = shared.lock().ok().map(|s| s.files_root.clone());
                if let Some(root) = files_root {
                    if is_sqlite_mode(&root) {
                        let p = sqlite_db_path(&root);
                        if p.exists() {
                            (true, format!("SQLite local activo ({})", p.display()))
                        } else {
                            (false, format!("Falta {} (migra desde SQL Server)", p.display()))
                        }
                    } else {
                        check_sql_server_available()
                    }
                } else {
                    check_sql_server_available()
                }
            };

            if let Ok(mut s) = shared.lock() {
                s.apply_status_update(login_up, game_up, sql_up, sql_msg);
            }

            for _ in 0..20 {
                if shutdown.load(Ordering::Acquire) || wake_flag.swap(false, Ordering::AcqRel) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

/// Starts a lightweight localhost HTTP/JSON control API on `127.0.0.1:19510`
/// so a patched in-game C++ popup (`game.dll`) can query status, switch modes,
/// generate invite codes, join friends, and start/stop local servers.
pub fn start_control_server(shared: Arc<Mutex<AppState>>) {
    thread::spawn(move || {
        let listener = match TcpListener::bind(("127.0.0.1", CONTROL_IPC_PORT)) {
            Ok(l) => l,
            Err(e) => {
                if let Ok(mut s) = shared.lock() {
                    s.log(format!("IPC 127.0.0.1:{CONTROL_IPC_PORT} no disponible: {e}"));
                }
                return;
            }
        };
        if let Ok(mut s) = shared.lock() {
            s.log(format!(
                "Control local activo en http://127.0.0.1:{CONTROL_IPC_PORT}"
            ));
        }

        for stream in listener.incoming().flatten() {
            let shared_clone = Arc::clone(&shared);
            thread::spawn(move || handle_http(stream, shared_clone));
        }
    });
}

fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let mut expected_total: Option<usize> = None;

    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if data.len() > 16 * 1024 {
            break;
        }
        if expected_total.is_none() {
            if let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr_text = String::from_utf8_lossy(&data[..hdr_end]);
                let content_len = hdr_text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                expected_total = Some(hdr_end + 4 + content_len);
            }
        }
        if let Some(total) = expected_total {
            if data.len() >= total {
                break;
            }
        }
    }

    if data.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&data).into_owned())
    }
}

fn json_error(msg: &str) -> String {
    json!({ "ok": false, "error": msg }).to_string()
}

fn handle_http(mut stream: TcpStream, shared: Arc<Mutex<AppState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };

    let mut lines = req.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path_full = parts.next().unwrap_or("/");
    let (path, query) = path_full.split_once('?').unwrap_or((path_full, ""));
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b.trim()).unwrap_or("");
    let params = if !query.is_empty() { query } else { body };

    let (status, content_type, resp_body) = match (method, path) {
        ("GET", "/status") => {
            let Ok(s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            let json = serde_json::to_string(&s.snapshot()).unwrap_or_else(|_| "{}".to_string());
            ("200 OK", "application/json", json)
        }
        ("POST", "/mode/offline") => {
            let Ok(mut s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            match s.set_offline_mode() {
                Ok(()) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_string(&s.snapshot()).unwrap_or_default(),
                ),
                Err(e) => ("400 Bad Request", "application/json", json_error(&e)),
            }
        }
        ("POST", "/mode/host") => {
            let Ok(mut s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            let ip = get_param(params, "ip").unwrap_or_else(|| {
                s.detected_ips
                    .iter()
                    .find(|d| !d.ip.is_loopback())
                    .map(|d| d.ip.to_string())
                    .unwrap_or_else(|| "127.0.0.1".to_string())
            });
            let port = get_param(params, "port")
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(DEFAULT_LOGIN_PORT);
            match s.set_host_mode(&ip, port) {
                Ok(_) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_string(&s.snapshot()).unwrap_or_default(),
                ),
                Err(e) => ("400 Bad Request", "application/json", json_error(&e)),
            }
        }
        ("POST", "/mode/join") => {
            let Ok(mut s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            let target = get_param(params, "target").unwrap_or_default();
            match s.set_join_mode(&target) {
                Ok(_) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_string(&s.snapshot()).unwrap_or_default(),
                ),
                Err(e) => ("400 Bad Request", "application/json", json_error(&e)),
            }
        }
        ("POST", "/servers/start") => {
            let Ok(mut s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            match s.start_servers(&shared) {
                Ok(()) => ("200 OK", "application/json", "{\"ok\":true}".to_string()),
                Err(e) => ("400 Bad Request", "application/json", json_error(&e)),
            }
        }
        ("POST", "/servers/stop") => {
            let Ok(mut s) = shared.lock() else {
                return send_http(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json_error("Lock error"),
                );
            };
            s.stop_servers();
            ("200 OK", "application/json", "{\"ok\":true}".to_string())
        }
        _ => (
            "404 Not Found",
            "application/json",
            json_error("not found"),
        ),
    };

    send_http(&mut stream, status, content_type, &resp_body);
}

fn send_http(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn get_param(raw: &str, key: &str) -> Option<String> {
    for pair in raw.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim() == key {
                return Some(url_decode(v.trim()));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(b) = u8::from_str_radix(hex, 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
