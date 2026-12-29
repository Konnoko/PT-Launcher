#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod accounts;
mod config;
mod db_admin;
mod network;
mod orchestrator;
mod sqlite_migrate;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use accounts::{create_account, validate_account_input, CreateAccountRequest};
use config::{
    read_database_config, read_rates_config, save_rates_config, DatabaseConfig, ServerRatesConfig,
};
use db_admin::{
    delete_account, list_accounts, list_characters, reset_account_password, search_drops,
    search_monsters, teleport_character_db, update_account, update_character, update_drop,
    update_monster, upsert_character, AccountRow, CharacterRow, DropRow, MonsterRow,
};
use eframe::egui::{self, Color32, Margin, RichText, Rounding, Stroke, Vec2};
use network::{check_tcp, decode_invite_or_addr};
use orchestrator::{
    start_control_server, start_status_monitor, AppState, LogSource, RunMode, DEFAULT_LOGIN_PORT,
};
use sqlite_migrate::migrate_mssql_to_sqlite;

// Notion Dark palette
const BG_CANVAS: Color32 = Color32::from_rgb(25, 25, 25); // #191919
const BG_SIDEBAR: Color32 = Color32::from_rgb(32, 32, 32); // #202020
const BG_CARD: Color32 = Color32::from_rgb(37, 37, 37); // #252525
const BG_INPUT: Color32 = Color32::from_rgb(47, 47, 47); // #2F2F2F
const BG_HOVER: Color32 = Color32::from_rgb(52, 52, 52); // #343434
const BORDER_SUBTLE: Color32 = Color32::from_rgb(55, 55, 55); // #373737
const TEXT_PRIMARY: Color32 = Color32::from_rgb(235, 235, 234); // #EBEBEA
const TEXT_MUTED: Color32 = Color32::from_rgb(155, 154, 151); // #9B9A97
const ACCENT_GOLD: Color32 = Color32::from_rgb(223, 177, 91); // #DFB15B
const STATUS_GREEN: Color32 = Color32::from_rgb(77, 171, 154); // #4DAB9A
const STATUS_RED: Color32 = Color32::from_rgb(224, 108, 117); // #E06C75
const STATUS_WARN: Color32 = Color32::from_rgb(229, 192, 123);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Offline,
    Host,
    Join,
    Account,
    Spawns,
    Admin,
    Logs,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogFilter {
    All,
    Launcher,
    Login,
    Game,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdminSubTab {
    Rates,
    Characters,
    Monsters,
    Drops,
}

/// Generates a clean 64x64 RGBA window/taskbar icon (warm dark rounded badge with golden crystal emblem)
/// so the launcher replaces the default `e` icon with no external `.ico` tools needed.
fn build_app_icon() -> egui::IconData {
    let size: u32 = 64;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let half = 31.5_f32;
    let r_box = 28.0_f32;
    let corner = 9.0_f32;

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 - half;
            let py = y as f32 - half;

            // Signed distance for rounded square background
            let qx = px.abs() - (r_box - corner);
            let qy = py.abs() - (r_box - corner);
            let out_d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - corner;

            if out_d > 0.8 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let bg_alpha = ((0.8 - out_d).clamp(0.0, 1.0) * 255.0) as u8;

            // Base warm Notion gradient
            let t = (y as f32) / (size as f32);
            let mut r = 28.0 + t * 8.0;
            let mut g = 27.0 + t * 7.0;
            let mut b = 26.0 + t * 6.0;

            // Subtle golden border ring
            if out_d > -1.8 {
                let edge_t = ((out_d + 1.8) / 1.8).clamp(0.0, 1.0) * 0.65;
                r = r * (1.0 - edge_t) + 218.0 * edge_t;
                g = g * (1.0 - edge_t) + 170.0 * edge_t;
                b = b * (1.0 - edge_t) + 84.0 * edge_t;
            }

            // Centered Priston crystal/diamond emblem (faceted left/right shading)
            let dx = px.abs() / 13.5;
            let dy = py.abs() / 19.5;
            let diamond = dx + dy;
            if diamond < 1.06 {
                let aa = ((1.06 - diamond) * 14.0).clamp(0.0, 1.0);
                // Inner bright core
                let core = (1.0 - diamond * 1.35).clamp(0.0, 1.0);
                let (cr, cg, cb) = if px < 0.0 && py < 0.0 {
                    (246.0, 224.0, 168.0)
                } else if px >= 0.0 && py < 0.0 {
                    (230.0, 187.0, 102.0)
                } else if px < 0.0 {
                    (214.0, 166.0, 82.0)
                } else {
                    (178.0, 132.0, 58.0)
                };
                let cr = cr * (1.0 - core * 0.35) + 255.0 * (core * 0.35);
                let cg = cg * (1.0 - core * 0.35) + 245.0 * (core * 0.35);
                let cb = cb * (1.0 - core * 0.35) + 215.0 * (core * 0.35);
                r = r * (1.0 - aa) + cr * aa;
                g = g * (1.0 - aa) + cg * aa;
                b = b * (1.0 - aa) + cb * aa;
            }

            rgba.extend_from_slice(&[
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
                bg_alpha,
            ]);
        }
    }

    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}

fn apply_notion_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 7.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.window_margin = Margin::same(14.0);

    let mut v = egui::Visuals::dark();
    v.window_fill = BG_CANVAS;
    v.panel_fill = BG_CANVAS;
    v.faint_bg_color = BG_CARD;
    v.extreme_bg_color = BG_INPUT;
    v.code_bg_color = Color32::from_rgb(30, 30, 30);
    v.window_rounding = Rounding::same(8.0);
    v.menu_rounding = Rounding::same(6.0);
    v.window_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.weak_bg_fill = BG_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.rounding = Rounding::same(6.0);

    v.widgets.inactive.bg_fill = BG_INPUT;
    v.widgets.inactive.weak_bg_fill = BG_INPUT;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.rounding = Rounding::same(6.0);

    v.widgets.hovered.bg_fill = BG_HOVER;
    v.widgets.hovered.weak_bg_fill = BG_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(82, 82, 82));
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.hovered.rounding = Rounding::same(6.0);

    v.widgets.active.bg_fill = Color32::from_rgb(64, 64, 64);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(64, 64, 64);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_GOLD);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.rounding = Rounding::same(6.0);

    v.selection.bg_fill = Color32::from_rgba_unmultiplied(223, 177, 91, 45);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_GOLD);

    style.visuals = v;
    ctx.set_style(style);
}

fn primary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label)
            .strong()
            .color(Color32::from_rgb(24, 24, 24)),
    )
    .fill(ACCENT_GOLD)
    .rounding(Rounding::same(6.0))
}

fn notion_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::same(14.0))
        .show(ui, add_contents);
}

struct LauncherApp {
    shared: Arc<Mutex<AppState>>,
    shutdown: Arc<AtomicBool>,
    theme_applied: bool,
    active_tab: ActiveTab,
    log_filter: LogFilter,
    host_ip_input: String,
    join_test_msg: String,
    copied_until: Option<Instant>,

    // Create & manage accounts
    acc_username: String,
    acc_password: String,
    acc_password_confirm: String,
    acc_is_gm: bool,
    acc_gm_level: u8,
    acc_db: DatabaseConfig,
    acc_busy: bool,
    acc_msg: String,
    acc_ok: bool,
    acc_rx: Option<mpsc::Receiver<Result<String, String>>>,
    mig_busy: bool,
    mig_ok: bool,
    mig_msg: String,
    mig_rx: Option<mpsc::Receiver<Result<String, String>>>,
    admin_acc_filter: String,
    admin_accounts: Vec<AccountRow>,
    new_char_name: String,
    new_char_level: i32,
    new_char_job: i32,
    new_char_female: bool,
    new_char_face: i32,
    new_char_tier: i32,
    tp_char_name: String,
    tp_map_id: i32,
    char_tool_msg: String,
    char_tool_ok: bool,
    selected_acc_id: Option<i64>,
    accounts_loaded: bool,

    // Bosses & Mob Spawner
    spawn_mob_name: String,
    spawn_count: i32,
    spawn_target_player: String,
    spawn_search: String,
    spawn_catalog: Vec<MonsterRow>,
    spawn_catalog_loaded: bool,
    spawn_msg: String,
    spawn_ok: bool,

    // World Admin / Rates
    admin_tab: AdminSubTab,
    admin_loaded: bool,
    admin_msg: String,
    admin_ok: bool,
    rates: ServerRatesConfig,
    admin_char_filter: String,
    admin_chars: Vec<CharacterRow>,
    admin_mob_filter: String,
    admin_mobs: Vec<MonsterRow>,
    admin_drop_filter: String,
    admin_drops: Vec<DropRow>,
}

impl LauncherApp {
    fn new(shared: Arc<Mutex<AppState>>, shutdown: Arc<AtomicBool>) -> Self {
        let (host_ip_input, acc_db, rates) = {
            let s = shared.lock().unwrap();
            let ip = s
                .detected_ips
                .iter()
                .find(|d| !d.ip.is_loopback())
                .map(|d| d.ip.to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let db = read_database_config(&s.login_dir().join("server.ini"));
            let rates = read_rates_config(&s.game_srv_dir().join("server.ini"));
            (ip, db, rates)
        };
        Self {
            shared,
            shutdown,
            theme_applied: false,
            active_tab: ActiveTab::Offline,
            log_filter: LogFilter::All,
            host_ip_input,
            join_test_msg: String::new(),
            copied_until: None,
            acc_username: String::new(),
            acc_password: String::new(),
            acc_password_confirm: String::new(),
            acc_is_gm: false,
            acc_gm_level: 4,
            acc_db,
            acc_busy: false,
            acc_msg: String::new(),
            acc_ok: false,
            acc_rx: None,
            mig_busy: false,
            mig_ok: false,
            mig_msg: String::new(),
            mig_rx: None,
            admin_acc_filter: String::new(),
            admin_accounts: Vec::new(),
            new_char_name: String::new(),
            new_char_level: 80,
            new_char_job: 4,
            new_char_female: true,
            new_char_face: 1,
            new_char_tier: 4,
            tp_char_name: String::new(),
            tp_map_id: 3,
            char_tool_msg: String::new(),
            char_tool_ok: true,
            selected_acc_id: None,
            accounts_loaded: false,
            spawn_mob_name: "Santa Goblin".to_string(),
            spawn_count: 3,
            spawn_target_player: "*".to_string(),
            spawn_search: String::new(),
            spawn_catalog: Vec::new(),
            spawn_catalog_loaded: false,
            spawn_msg: String::new(),
            spawn_ok: false,
            admin_tab: AdminSubTab::Rates,
            admin_loaded: false,
            admin_msg: String::new(),
            admin_ok: false,
            rates,
            admin_char_filter: String::new(),
            admin_chars: Vec::new(),
            admin_mob_filter: String::new(),
            admin_mobs: Vec::new(),
            admin_drop_filter: String::new(),
            admin_drops: Vec::new(),
        }
    }

    fn sync_selected_account(&mut self) {
        let still_exists = self
            .selected_acc_id
            .map(|id| self.admin_accounts.iter().any(|a| a.id == id))
            .unwrap_or(false);
        if !still_exists {
            self.selected_acc_id = self.admin_accounts.first().map(|a| a.id);
        }
    }

    fn status_pill(ui: &mut egui::Ui, label: &str, ok: bool, tooltip: &str) {
        let resp = egui::Frame::none()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .rounding(Rounding::same(12.0))
            .inner_margin(Margin::symmetric(10.0, 4.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    if ok {
                        ui.painter()
                            .circle_filled(dot_rect.center(), 3.6, STATUS_GREEN);
                    } else {
                        ui.painter().circle_stroke(
                            dot_rect.center(),
                            3.2,
                            Stroke::new(1.2_f32, TEXT_MUTED),
                        );
                    }
                    ui.label(RichText::new(label).color(TEXT_PRIMARY).small());
                });
            })
            .response;
        if !tooltip.is_empty() {
            resp.on_hover_text(tooltip);
        }
    }

    fn sidebar_item(
        ui: &mut egui::Ui,
        selected: bool,
        label: &str,
        badge_dot: Option<Color32>,
    ) -> bool {
        let bg = if selected { BG_INPUT } else { Color32::TRANSPARENT };
        let text_col = if selected { TEXT_PRIMARY } else { TEXT_MUTED };
        let mut resp = egui::Frame::none()
            .fill(bg)
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::symmetric(10.0, 7.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let rt = RichText::new(label).size(14.0).color(text_col);
                    let rt = if selected { rt.strong() } else { rt };
                    ui.label(rt);
                    if let Some(dot_col) = badge_dot {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, dot_col);
                        });
                    }
                });
            })
            .response;
        resp = resp.interact(egui::Sense::click());
        if resp.hovered() && !selected {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.clicked()
    }

    fn log_color(line: &str) -> Color32 {
        let upper = line.to_ascii_uppercase();
        if upper.contains("[ERROR]") || upper.contains("ERROR:") {
            STATUS_RED
        } else if upper.contains("[WARN]") || upper.contains("WARN:") {
            STATUS_WARN
        } else if upper.contains("[STATUS]") || upper.contains("STATUS:") {
            STATUS_GREEN
        } else if line.starts_with("[LOGIN]") {
            Color32::from_rgb(138, 180, 248)
        } else if line.starts_with("[GAME]") {
            Color32::from_rgb(197, 165, 245)
        } else {
            TEXT_MUTED
        }
    }

    fn gm_level_label(level: u8) -> &'static str {
        match level {
            1 => "Nivel 1 — Moderador (usa /activategm)",
            2 => "Nivel 2 — Game Master",
            3 => "Nivel 3 — Game Master Superior",
            _ => "Nivel 4 — Administrador total",
        }
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.theme_applied {
            apply_notion_theme(ctx);
            self.theme_applied = true;
        }

        // Poll background migration result
        let mut mig_done: Option<Result<String, String>> = None;
        if let Some(rx) = &self.mig_rx {
            if let Ok(result) = rx.try_recv() {
                mig_done = Some(result);
            }
        }
        if let Some(result) = mig_done {
            self.mig_busy = false;
            self.mig_rx = None;
            match result {
                Ok(msg) => {
                    self.mig_ok = true;
                    self.mig_msg = msg.clone();
                    let db_path = {
                        let mut s = self.shared.lock().unwrap();
                        s.log(msg);
                        let _ = s.set_sqlite_enabled(true);
                        s.sqlite_path()
                    };
                    if let Ok(rows) = list_accounts(&db_path, &self.admin_acc_filter) {
                        self.admin_accounts = rows;
                        self.sync_selected_account();
                        self.accounts_loaded = true;
                    }
                }
                Err(err) => {
                    self.mig_ok = false;
                    self.mig_msg = err.clone();
                    if let Ok(mut s) = self.shared.lock() {
                        s.log(format!("Error migrando a SQLite: {err}"));
                    }
                }
            }
        }

        // Poll background account creation result
        let mut acc_done: Option<Result<String, String>> = None;
        if let Some(rx) = &self.acc_rx {
            if let Ok(result) = rx.try_recv() {
                acc_done = Some(result);
            }
        }
        if let Some(result) = acc_done {
            self.acc_busy = false;
            self.acc_rx = None;
            match result {
                Ok(msg) => {
                    self.acc_ok = true;
                    self.acc_msg = msg.clone();
                    self.acc_password.clear();
                    self.acc_password_confirm.clear();
                    let db_path = {
                        let mut st = self.shared.lock().unwrap();
                        st.log(msg);
                        st.sqlite_path()
                    };
                    if db_path.exists() {
                        if let Ok(rows) = list_accounts(&db_path, &self.admin_acc_filter) {
                            self.admin_accounts = rows;
                            self.sync_selected_account();
                            self.accounts_loaded = true;
                        }
                    }
                }
                Err(err) => {
                    self.acc_ok = false;
                    self.acc_msg = err;
                }
            }
        }

        ctx.request_repaint_after(Duration::from_millis(350));

        let shared_arc = Arc::clone(&self.shared);
        let mut state = shared_arc.lock().unwrap();
        state.reap_children();

        let servers_running = state.login_up && state.game_up;
        let sqlite_active = state.is_sqlite_active();
        let has_errors = state
            .logs
            .iter()
            .rev()
            .take(30)
            .any(|e| e.line.contains("[ERROR]"));

        // 1. Top centered header ("Priston Tale", Notion-clean)
        egui::TopBottomPanel::top("notion_header")
            .frame(
                egui::Frame::none()
                    .fill(BG_CANVAS)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(20.0, 12.0)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Priston Tale")
                            .size(23.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                });
            });

        // 2. Left Notion Sidebar
        egui::SidePanel::left("notion_sidebar")
            .resizable(false)
            .exact_width(210.0)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12.0, 14.0)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new("MODO DE JUEGO").small().color(TEXT_MUTED));
                ui.add_space(2.0);
                if Self::sidebar_item(ui, self.active_tab == ActiveTab::Offline, "Jugar solo", None)
                {
                    self.active_tab = ActiveTab::Offline;
                    state.last_error = None;
                }
                if Self::sidebar_item(
                    ui,
                    self.active_tab == ActiveTab::Host,
                    "Jugar con amigos",
                    None,
                ) {
                    self.active_tab = ActiveTab::Host;
                    state.last_error = None;
                    if self.host_ip_input == "127.0.0.1" {
                        if let Some(d) = state.detected_ips.iter().find(|d| !d.ip.is_loopback()) {
                            self.host_ip_input = d.ip.to_string();
                        }
                    }
                    let _ = state.set_host_mode(&self.host_ip_input, DEFAULT_LOGIN_PORT);
                }
                if Self::sidebar_item(
                    ui,
                    self.active_tab == ActiveTab::Join,
                    "Unirse a un amigo",
                    None,
                ) {
                    self.active_tab = ActiveTab::Join;
                    state.mode = RunMode::Join;
                    state.last_error = None;
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                ui.label(RichText::new("TU MUNDO").small().color(TEXT_MUTED));
                ui.add_space(2.0);
                if Self::sidebar_item(ui, self.active_tab == ActiveTab::Account, "Cuentas", None) {
                    self.active_tab = ActiveTab::Account;
                    state.last_error = None;
                    if !self.accounts_loaded {
                        let db_path = state.sqlite_path();
                        if db_path.exists() {
                            if let Ok(rows) = list_accounts(&db_path, &self.admin_acc_filter) {
                                self.admin_accounts = rows;
                                self.sync_selected_account();
                            }
                        }
                        self.accounts_loaded = true;
                    }
                }
                if Self::sidebar_item(
                    ui,
                    self.active_tab == ActiveTab::Spawns,
                    "Bosses y Spawns",
                    None,
                ) {
                    self.active_tab = ActiveTab::Spawns;
                    state.last_error = None;
                    if !self.spawn_catalog_loaded {
                        let db_path = state.sqlite_path();
                        if db_path.exists() {
                            if let Ok(rows) = search_monsters(&db_path, &self.spawn_search) {
                                self.spawn_catalog = rows;
                            }
                        }
                        self.spawn_catalog_loaded = true;
                    }
                }
                if Self::sidebar_item(
                    ui,
                    self.active_tab == ActiveTab::Admin,
                    "Ajustes del mundo",
                    None,
                ) {
                    self.active_tab = ActiveTab::Admin;
                    state.last_error = None;
                    if !self.admin_loaded {
                        self.rates = read_rates_config(&state.game_srv_dir().join("server.ini"));
                        let db_path = state.sqlite_path();
                        if db_path.exists() {
                            if let Ok(rows) = list_characters(&db_path, &self.admin_char_filter) {
                                self.admin_chars = rows;
                            }
                            if let Ok(rows) = search_monsters(&db_path, &self.admin_mob_filter) {
                                self.admin_mobs = rows;
                            }
                            if let Ok(rows) = search_drops(&db_path, &self.admin_drop_filter) {
                                self.admin_drops = rows;
                            }
                        }
                        self.admin_loaded = true;
                    }
                }
                if Self::sidebar_item(
                    ui,
                    self.active_tab == ActiveTab::Logs,
                    "Registros",
                    if has_errors { Some(STATUS_RED) } else { None },
                ) {
                    self.active_tab = ActiveTab::Logs;
                    state.last_error = None;
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.checkbox(&mut state.stop_on_exit, "Cerrar servidor al salir");
                    ui.add_space(4.0);
                    if ui
                        .add_sized(
                            Vec2::new(ui.available_width(), 28.0),
                            egui::Button::new("Abrir carpeta del juego"),
                        )
                        .clicked()
                    {
                        state.open_files_folder();
                    }
                    ui.add_space(8.0);
                    let db_label = if sqlite_active {
                        "Datos: Archivo local"
                    } else {
                        "Datos: SQL Server"
                    };
                    Self::status_pill(ui, db_label, state.sql_up, &state.sql_message);
                    ui.add_space(4.0);
                    let srv_label = if servers_running {
                        "Servidor: Encendido"
                    } else if state.login_up || state.game_up {
                        "Servidor: Iniciando..."
                    } else {
                        "Servidor: Apagado"
                    };
                    let srv_tip = format!(
                        "Login (puerto {}) : {}  |  Mundo (puerto {}) : {}",
                        state.login_port,
                        if state.login_up { "Activo" } else { "Apagado" },
                        state.game_port,
                        if state.game_up { "Activo" } else { "Apagado" },
                    );
                    Self::status_pill(ui, srv_label, servers_running, &srv_tip);
                });
            });

        // 3. Main Notion Document Workspace
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(28.0, 20.0)),
            )
            .show(ctx, |ui| {
                if !state.sql_up && state.mode != RunMode::Join {
                    egui::Frame::none()
                        .fill(Color32::from_rgb(56, 36, 36))
                        .stroke(Stroke::new(1.0_f32, STATUS_RED))
                        .rounding(Rounding::same(6.0))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("Falta base de datos: {}", state.sql_message))
                                    .color(Color32::from_rgb(255, 195, 195))
                                    .small(),
                            );
                        });
                    ui.add_space(10.0);
                }

                egui::ScrollArea::vertical()
                    .id_salt("main_workspace_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.active_tab {
                        ActiveTab::Offline => {
                            ui.label(RichText::new("Jugar solo").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Tu partida privada en este equipo. No necesita internet ni programas externos.",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(14.0);

                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_sized(
                                            Vec2::new(180.0, 38.0),
                                            primary_button("Jugar ahora"),
                                        )
                                        .clicked()
                                    {
                                        let _ = state.set_offline_mode();
                                        match state.start_servers(&shared_arc) {
                                            Ok(()) => match state.launch_game() {
                                                Ok(()) => state.last_error = None,
                                                Err(e) => state.last_error = Some(e),
                                            },
                                            Err(e) => state.last_error = Some(e),
                                        }
                                    }

                                    ui.add_space(6.0);
                                    if !servers_running {
                                        if ui
                                            .add_sized(
                                                Vec2::new(150.0, 38.0),
                                                egui::Button::new("Encender servidor"),
                                            )
                                            .clicked()
                                        {
                                            let _ = state.set_offline_mode();
                                            match state.start_servers(&shared_arc) {
                                                Ok(()) => state.last_error = None,
                                                Err(e) => state.last_error = Some(e),
                                            }
                                        }
                                    } else if ui
                                        .add_sized(
                                            Vec2::new(150.0, 38.0),
                                            egui::Button::new("Apagar servidor"),
                                        )
                                        .clicked()
                                    {
                                        state.stop_servers();
                                    }
                                });
                                ui.add_space(8.0);
                                if let Some(ref err) = state.last_error {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("Error: {}", err))
                                                .small()
                                                .color(STATUS_RED),
                                        );
                                    });
                                } else if state.login_up && !state.game_up {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(
                                            RichText::new("Iniciando servidor del mundo...")
                                                .small()
                                                .color(ACCENT_GOLD),
                                        );
                                    });
                                } else if servers_running {
                                    ui.label(
                                        RichText::new("Servidor listo. Puedes jugar o apagarlo cuando quieras.")
                                            .small()
                                            .color(STATUS_GREEN),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(
                                            "Pulsa 'Jugar ahora' y el servidor se encenderá automáticamente en segundo plano.",
                                        )
                                        .small()
                                        .color(TEXT_MUTED),
                                    );
                                }
                            });
                        }

                        ActiveTab::Host => {
                            ui.label(RichText::new("Jugar con amigos").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Abre tu mundo para que tus amigos se conecten desde su propio launcher.",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(14.0);

                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label("Nombre de la sala:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut state.room_name)
                                            .desired_width(170.0),
                                    );
                                    ui.add_space(10.0);
                                    ui.label("Máximo de jugadores:");
                                    ui.add(
                                        egui::DragValue::new(&mut state.max_users).range(2..=200),
                                    );
                                });
                                ui.add_space(8.0);

                                ui.horizontal(|ui| {
                                    ui.label("Tu IP para compartir:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.host_ip_input)
                                            .desired_width(170.0),
                                    );
                                    if ui.button("Aplicar IP").clicked() {
                                        match state
                                            .set_host_mode(&self.host_ip_input, DEFAULT_LOGIN_PORT)
                                        {
                                            Ok(_) => state.last_error = None,
                                            Err(e) => state.last_error = Some(e),
                                        }
                                    }
                                    if ui.button("Detectar red").clicked() {
                                        state.refresh_ips();
                                    }
                                });

                                if !state.detected_ips.is_empty() {
                                    ui.add_space(6.0);
                                    let ips_snapshot = state.detected_ips.clone();
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new("Redes disponibles:").small().color(TEXT_MUTED));
                                        for det in &ips_snapshot {
                                            let label = format!("{} ({})", det.ip, det.label);
                                            if ui.small_button(label).clicked() {
                                                self.host_ip_input = det.ip.to_string();
                                                match state.set_host_mode(
                                                    &self.host_ip_input,
                                                    DEFAULT_LOGIN_PORT,
                                                ) {
                                                    Ok(_) => state.last_error = None,
                                                    Err(e) => state.last_error = Some(e),
                                                }
                                            }
                                        }
                                    });
                                }

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(10.0);

                                ui.label(RichText::new("Comparte esto con tus amigos:").strong());
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    let mut code_display = state.invite_code.clone();
                                    ui.add(
                                        egui::TextEdit::singleline(&mut code_display)
                                            .desired_width(300.0)
                                            .interactive(false),
                                    );
                                    if ui.button("Copiar código").clicked() {
                                        ctx.copy_text(state.invite_code.clone());
                                        self.copied_until =
                                            Some(Instant::now() + Duration::from_secs(2));
                                    }
                                    if ui.button("Copiar IP").clicked() {
                                        ctx.copy_text(format!(
                                            "{}:{}",
                                            state.host_ip, state.login_port
                                        ));
                                        self.copied_until =
                                            Some(Instant::now() + Duration::from_secs(2));
                                    }
                                    if let Some(until) = self.copied_until {
                                        if Instant::now() < until {
                                            ui.label(
                                                RichText::new("¡Copiado!")
                                                    .color(STATUS_GREEN)
                                                    .small(),
                                            );
                                        }
                                    }
                                });

                                ui.add_space(12.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_sized(
                                            Vec2::new(190.0, 38.0),
                                            primary_button("Abrir sala y entrar"),
                                        )
                                        .clicked()
                                    {
                                        match state.start_servers(&shared_arc) {
                                            Ok(()) => match state.launch_game() {
                                                Ok(()) => state.last_error = None,
                                                Err(e) => state.last_error = Some(e),
                                            },
                                            Err(e) => state.last_error = Some(e),
                                        }
                                    }
                                    if !servers_running {
                                        if ui
                                            .add_sized(
                                                Vec2::new(150.0, 38.0),
                                                egui::Button::new("Solo abrir sala"),
                                            )
                                            .clicked()
                                        {
                                            match state.start_servers(&shared_arc) {
                                                Ok(()) => state.last_error = None,
                                                Err(e) => state.last_error = Some(e),
                                            }
                                        }
                                    } else if ui
                                        .add_sized(
                                            Vec2::new(150.0, 38.0),
                                            egui::Button::new("Cerrar sala"),
                                        )
                                        .clicked()
                                    {
                                        state.stop_servers();
                                    }
                                });
                            });
                        }

                        ActiveTab::Join => {
                            ui.label(RichText::new("Unirse a un amigo").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Pega el código PT-... o la IP que te pasó tu amigo y entra a su mundo.",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(14.0);

                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label("Código o IP:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut state.join_input)
                                            .desired_width(320.0)
                                            .hint_text("Ej: PT-... o 25.48.10.2:10009"),
                                    );
                                    if ui.button("Probar conexión").clicked() {
                                        match decode_invite_or_addr(
                                            &state.join_input,
                                            DEFAULT_LOGIN_PORT,
                                        ) {
                                            Ok((ip, port, room)) => {
                                                let ok = check_tcp(&ip.to_string(), port, 1500);
                                                self.join_test_msg = if ok {
                                                    let label = if room.trim().is_empty() {
                                                        "Servidor".to_string()
                                                    } else {
                                                        room
                                                    };
                                                    format!("Conectado correctamente con '{label}' ({ip}:{port}).")
                                                } else {
                                                    format!("No hubo respuesta en {ip}:{port}. Revisa que tu amigo haya abierto la sala y tengan la misma red (Radmin/ZeroTier/LAN).")
                                                };
                                                state.last_error = None;
                                            }
                                            Err(e) => {
                                                self.join_test_msg.clear();
                                                state.last_error = Some(e);
                                            }
                                        }
                                    }
                                });

                                if !self.join_test_msg.is_empty() {
                                    ui.add_space(6.0);
                                    let col = if self.join_test_msg.starts_with("Conectado") {
                                        STATUS_GREEN
                                    } else {
                                        STATUS_WARN
                                    };
                                    ui.label(RichText::new(&self.join_test_msg).color(col).small());
                                }

                                ui.add_space(12.0);
                                if ui
                                    .add_sized(
                                        Vec2::new(200.0, 38.0),
                                        primary_button("Entrar a la partida"),
                                    )
                                    .clicked()
                                {
                                    let target = state.join_input.clone();
                                    match state.set_join_mode(&target) {
                                        Ok(_) => match state.launch_game() {
                                            Ok(()) => state.last_error = None,
                                            Err(e) => state.last_error = Some(e),
                                        },
                                        Err(e) => state.last_error = Some(e),
                                    }
                                }
                            });
                        }

                        ActiveTab::Account => {
                            let db_path = state.sqlite_path();
                            ui.label(RichText::new("Cuentas").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Crea usuarios nuevos o convierte cualquier cuenta en Game Master (GM).",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(14.0);

                            // Card 1: Create account
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new("Nueva cuenta").size(16.0).strong());
                                ui.add_space(8.0);

                                egui::Grid::new("create_acc_grid")
                                    .num_columns(2)
                                    .spacing([14.0, 8.0])
                                    .show(ui, |ui| {
                                        ui.label("Usuario:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.acc_username)
                                                .desired_width(240.0)
                                                .hint_text("Ej: admin o jugador1"),
                                        );
                                        ui.end_row();

                                        ui.label("Contraseña:");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.acc_password)
                                                .desired_width(240.0)
                                                .password(true)
                                                .hint_text("Mínimo 4 caracteres"),
                                        );
                                        ui.end_row();

                                        ui.label("Repetir contraseña:");
                                        ui.add(
                                            egui::TextEdit::singleline(
                                                &mut self.acc_password_confirm,
                                            )
                                            .desired_width(240.0)
                                            .password(true),
                                        );
                                        ui.end_row();

                                        ui.label("Tipo:");
                                        ui.horizontal(|ui| {
                                            ui.radio_value(
                                                &mut self.acc_is_gm,
                                                false,
                                                "Jugador normal",
                                            );
                                            ui.radio_value(
                                                &mut self.acc_is_gm,
                                                true,
                                                "Game Master (GM)",
                                            );
                                        });
                                        ui.end_row();

                                        if self.acc_is_gm {
                                            ui.label("Nivel de GM:");
                                            egui::ComboBox::from_id_salt("gm_lvl_combo")
                                                .selected_text(Self::gm_level_label(
                                                    self.acc_gm_level,
                                                ))
                                                .width(270.0)
                                                .show_ui(ui, |ui| {
                                                    for lvl in [4u8, 3, 2, 1] {
                                                        ui.selectable_value(
                                                            &mut self.acc_gm_level,
                                                            lvl,
                                                            Self::gm_level_label(lvl),
                                                        );
                                                    }
                                                });
                                            ui.end_row();
                                        }
                                    });

                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    let label = if self.acc_busy {
                                        "Creando..."
                                    } else {
                                        "Crear cuenta"
                                    };
                                    if ui
                                        .add_enabled(!self.acc_busy, primary_button(label))
                                        .clicked()
                                    {
                                        match validate_account_input(
                                            &self.acc_username,
                                            &self.acc_password,
                                            &self.acc_password_confirm,
                                        ) {
                                            Ok(()) => {
                                                let req = CreateAccountRequest {
                                                    username: self.acc_username.clone(),
                                                    password: self.acc_password.clone(),
                                                    is_gm: self.acc_is_gm,
                                                    gm_level: self.acc_gm_level,
                                                };
                                                let db = self.acc_db.clone();
                                                let sqlite_opt = if state.is_sqlite_active() {
                                                    Some(state.sqlite_path())
                                                } else {
                                                    None
                                                };
                                                let (tx, rx) = mpsc::channel();
                                                self.acc_rx = Some(rx);
                                                self.acc_busy = true;
                                                self.acc_msg.clear();
                                                thread::spawn(move || {
                                                    let _ = tx.send(create_account(
                                                        &req,
                                                        &db,
                                                        sqlite_opt.as_deref(),
                                                    ));
                                                });
                                            }
                                            Err(err) => {
                                                self.acc_ok = false;
                                                self.acc_msg = err;
                                            }
                                        }
                                    }

                                    if !self.acc_msg.is_empty() {
                                        let col = if self.acc_ok { STATUS_GREEN } else { STATUS_RED };
                                        ui.label(RichText::new(&self.acc_msg).color(col).small());
                                    }
                                });
                            });

                            ui.add_space(12.0);

                            // Card 2: Manage existing accounts in priston.db (Notion master-detail)
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Cuentas guardadas").size(16.0).strong());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.button("Actualizar lista").clicked() {
                                                match list_accounts(&db_path, &self.admin_acc_filter)
                                                {
                                                    Ok(rows) => {
                                                        self.admin_accounts = rows
                                                            .into_iter()
                                                            .filter(|r| !r.account_name.to_ascii_lowercase().starts_with("test_"))
                                                            .collect();
                                                        self.sync_selected_account();
                                                        self.admin_ok = true;
                                                        self.admin_msg = format!(
                                                            "{} cuenta(s) cargadas (test_* ocultas).",
                                                            self.admin_accounts.len()
                                                        );
                                                    }
                                                    Err(e) => {
                                                        self.admin_ok = false;
                                                        self.admin_msg = e;
                                                    }
                                                }
                                            }
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.admin_acc_filter,
                                                )
                                                .desired_width(160.0)
                                                .hint_text("Buscar usuario..."),
                                            );
                                        },
                                    );
                                });
                                ui.label(
                                    RichText::new(
                                        "Haz clic en una cuenta de la lista para darte Coins, cambiar permisos GM o cambiar su contraseña.",
                                    )
                                    .small()
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);

                                if self.admin_accounts.is_empty() {
                                    ui.label(
                                        RichText::new("No hay cuentas cargadas o aún no se ha creado priston.db.")
                                            .small()
                                            .color(TEXT_MUTED),
                                    );
                                } else {
                                    self.sync_selected_account();

                                    // 1. Clean selectable list of accounts
                                    let mut clicked_acc_id: Option<i64> = None;
                                    egui::Frame::none()
                                        .fill(BG_INPUT)
                                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                        .rounding(Rounding::same(6.0))
                                        .inner_margin(Margin::same(6.0))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            egui::ScrollArea::vertical()
                                                .id_salt("accounts_picker_scroll")
                                                .max_height(145.0)
                                                .show(ui, |ui| {
                                                    for row in &self.admin_accounts {
                                                        let is_sel =
                                                            self.selected_acc_id == Some(row.id);
                                                        let row_bg = if is_sel {
                                                            Color32::from_rgb(46, 44, 38)
                                                        } else {
                                                            Color32::TRANSPARENT
                                                        };
                                                        let row_stroke = if is_sel {
                                                            Stroke::new(1.0_f32, ACCENT_GOLD)
                                                        } else {
                                                            Stroke::NONE
                                                        };
                                                        let resp = egui::Frame::none()
                                                            .fill(row_bg)
                                                            .stroke(row_stroke)
                                                            .rounding(Rounding::same(4.0))
                                                            .inner_margin(Margin::symmetric(
                                                                10.0, 5.0,
                                                            ))
                                                            .show(ui, |ui| {
                                                                ui.set_width(ui.available_width());
                                                                ui.horizontal(|ui| {
                                                                    ui.label(
                                                                        RichText::new(
                                                                            &row.account_name,
                                                                        )
                                                                        .strong()
                                                                        .color(if is_sel {
                                                                            ACCENT_GOLD
                                                                        } else {
                                                                            TEXT_PRIMARY
                                                                        }),
                                                                    );
                                                                    let role_text = if row.banned {
                                                                        "Bloqueada".to_string()
                                                                    } else if row.is_gm {
                                                                        format!(
                                                                            "GM Nivel {}",
                                                                            row.gm_level.max(1)
                                                                        )
                                                                    } else {
                                                                        "Jugador".to_string()
                                                                    };
                                                                    let role_col = if row.banned {
                                                                        STATUS_RED
                                                                    } else if row.is_gm {
                                                                        ACCENT_GOLD
                                                                    } else {
                                                                        TEXT_MUTED
                                                                    };
                                                                    ui.label(
                                                                        RichText::new(role_text)
                                                                            .small()
                                                                            .color(role_col),
                                                                    );
                                                                    ui.with_layout(
                                                                        egui::Layout::right_to_left(
                                                                            egui::Align::Center,
                                                                        ),
                                                                        |ui| {
                                                                            ui.label(
                                                                                RichText::new(format!(
                                                                                    "{} Coins",
                                                                                    row.coins
                                                                                ))
                                                                                .small()
                                                                                .color(TEXT_MUTED),
                                                                            );
                                                                        },
                                                                    );
                                                                });
                                                            })
                                                            .response
                                                            .interact(egui::Sense::click());
                                                        if resp.hovered() {
                                                            ui.ctx().set_cursor_icon(
                                                                egui::CursorIcon::PointingHand,
                                                            );
                                                        }
                                                        if resp.clicked() {
                                                            clicked_acc_id = Some(row.id);
                                                        }
                                                    }
                                                });
                                        });
                                    if let Some(id) = clicked_acc_id {
                                        self.selected_acc_id = Some(id);
                                    }

                                    ui.add_space(10.0);

                                    // 2. Spacious detail editor for selected account
                                    let mut pending_save: Option<(i64, String, bool, u8, i64, bool)> =
                                        None;
                                    let mut pending_pw: Option<(i64, String, String)> = None;
                                    let mut pending_del: Option<(i64, String)> = None;

                                    let sel_id = self.selected_acc_id;
                                    if let Some(row) = self
                                        .admin_accounts
                                        .iter_mut()
                                        .find(|r| Some(r.id) == sel_id)
                                    {
                                        egui::Frame::none()
                                            .fill(Color32::from_rgb(30, 30, 30))
                                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                            .rounding(Rounding::same(6.0))
                                            .inner_margin(Margin::same(14.0))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "Editando: {}",
                                                            row.account_name
                                                        ))
                                                        .size(15.0)
                                                        .strong(),
                                                    );
                                                });
                                                ui.add_space(8.0);

                                                egui::Grid::new(("edit_acc_grid", row.id))
                                                    .num_columns(2)
                                                    .spacing([16.0, 10.0])
                                                    .show(ui, |ui| {
                                                        ui.label("Monedas (Coins):");
                                                        ui.vertical(|ui| {
                                                            ui.horizontal_wrapped(|ui| {
                                                                ui.add(
                                                                    egui::DragValue::new(
                                                                        &mut row.coins,
                                                                    )
                                                                    .range(0..=2_000_000_000)
                                                                    .speed(50.0),
                                                                );
                                                                if ui.button("+1,000").clicked() {
                                                                    row.coins = row
                                                                        .coins
                                                                        .saturating_add(1_000);
                                                                }
                                                                if ui.button("+10,000").clicked() {
                                                                    row.coins = row
                                                                        .coins
                                                                        .saturating_add(10_000);
                                                                }
                                                                if ui.button("+100,000").clicked()
                                                                {
                                                                    row.coins = row
                                                                        .coins
                                                                        .saturating_add(100_000);
                                                                }
                                                                if ui
                                                                    .small_button("Poner en 0")
                                                                    .clicked()
                                                                {
                                                                    row.coins = 0;
                                                                }
                                                            });
                                                            ui.label(
                                                                RichText::new(
                                                                    "Se usan en la tienda de Coins dentro del juego. Pulsa 'Guardar cambios' para aplicar.",
                                                                )
                                                                .small()
                                                                .color(TEXT_MUTED),
                                                            );
                                                        });
                                                        ui.end_row();

                                                        ui.label("Permisos:");
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.checkbox(
                                                                &mut row.is_gm,
                                                                "Es Game Master (GM)",
                                                            );
                                                            if row.is_gm {
                                                                if row.gm_level == 0 {
                                                                    row.gm_level = 4;
                                                                }
                                                                egui::ComboBox::from_id_salt((
                                                                    "edit_gm_lvl",
                                                                    row.id,
                                                                ))
                                                                .selected_text(Self::gm_level_label(
                                                                    row.gm_level,
                                                                ))
                                                                .width(240.0)
                                                                .show_ui(ui, |ui| {
                                                                    for lvl in [4u8, 3, 2, 1] {
                                                                        ui.selectable_value(
                                                                            &mut row.gm_level,
                                                                            lvl,
                                                                            Self::gm_level_label(
                                                                                lvl,
                                                                            ),
                                                                        );
                                                                    }
                                                                });
                                                            }
                                                        });
                                                        ui.end_row();

                                                        ui.label("Acceso:");
                                                        ui.checkbox(
                                                            &mut row.banned,
                                                            "Cuenta bloqueada (impedir iniciar sesión)",
                                                        );
                                                        ui.end_row();
                                                    });

                                                ui.add_space(10.0);
                                                if ui
                                                    .add(primary_button("Guardar cambios"))
                                                    .clicked()
                                                {
                                                    pending_save = Some((
                                                        row.id,
                                                        row.account_name.clone(),
                                                        row.is_gm,
                                                        row.gm_level,
                                                        row.coins,
                                                        row.banned,
                                                    ));
                                                }

                                                ui.add_space(8.0);
                                                ui.separator();
                                                ui.add_space(6.0);

                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label("Cambiar contraseña:");
                                                    ui.add(
                                                        egui::TextEdit::singleline(
                                                            &mut row.new_password,
                                                        )
                                                        .desired_width(140.0)
                                                        .password(true)
                                                        .hint_text("Nueva contraseña"),
                                                    );
                                                    if ui.button("Actualizar clave").clicked() {
                                                        pending_pw = Some((
                                                            row.id,
                                                            row.account_name.clone(),
                                                            row.new_password.clone(),
                                                        ));
                                                        row.new_password.clear();
                                                    }
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if !row.confirm_delete {
                                                                if ui
                                                                    .button("Eliminar cuenta")
                                                                    .clicked()
                                                                {
                                                                    row.confirm_delete = true;
                                                                }
                                                            } else if ui
                                                                .button(
                                                                    RichText::new(
                                                                        "Confirmar eliminación",
                                                                    )
                                                                    .color(STATUS_RED),
                                                                )
                                                                .clicked()
                                                            {
                                                                pending_del = Some((
                                                                    row.id,
                                                                    row.account_name.clone(),
                                                                ));
                                                            }
                                                        },
                                                    );
                                                });
                                            });
                                    }

                                    if let Some((id, name, is_gm, gm_lvl, coins, banned)) =
                                        pending_save
                                    {
                                        match update_account(
                                            &db_path, id, is_gm, gm_lvl, coins, banned,
                                        ) {
                                            Ok(()) => {
                                                self.admin_ok = true;
                                                self.admin_msg = format!(
                                                    "Cuenta '{name}' guardada ({coins} Coins)."
                                                );
                                            }
                                            Err(e) => {
                                                self.admin_ok = false;
                                                self.admin_msg = e;
                                            }
                                        }
                                    }
                                    if let Some((id, name, pw)) = pending_pw {
                                        match reset_account_password(&db_path, id, &name, &pw) {
                                            Ok(()) => {
                                                self.admin_ok = true;
                                                self.admin_msg =
                                                    format!("Clave actualizada para '{name}'.");
                                            }
                                            Err(e) => {
                                                self.admin_ok = false;
                                                self.admin_msg = e;
                                            }
                                        }
                                    }
                                    if let Some((id, name)) = pending_del {
                                        match delete_account(&db_path, id) {
                                            Ok(()) => {
                                                self.admin_ok = true;
                                                self.admin_msg =
                                                    format!("Cuenta '{name}' eliminada.");
                                                if let Ok(rows) =
                                                    list_accounts(&db_path, &self.admin_acc_filter)
                                                {
                                                    self.admin_accounts = rows;
                                                    self.sync_selected_account();
                                                }
                                            }
                                            Err(e) => {
                                                self.admin_ok = false;
                                                self.admin_msg = e;
                                            }
                                        }
                                    }
                                }

                                if !self.admin_msg.is_empty() {
                                    ui.add_space(6.0);
                                    let col = if self.admin_ok { STATUS_GREEN } else { STATUS_RED };
                                    ui.label(RichText::new(&self.admin_msg).small().color(col));
                                }
                            });

                            ui.add_space(12.0);

                            // Card 3: Panel de personaje y Teleport rápido
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("Panel de personaje y Teleport")
                                        .size(16.0)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(
                                        "Crea o actualiza un personaje en la cuenta seleccionada (nombre, nivel, clase y tier) o muévelo de mapa.",
                                    )
                                    .small()
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);

                                let sel_acc_name = self
                                    .selected_acc_id
                                    .and_then(|id| self.admin_accounts.iter().find(|a| a.id == id))
                                    .map(|a| a.account_name.clone())
                                    .unwrap_or_default();

                                let job_names: &[(i32, &str)] = &[
                                    (1, "Fighter"),
                                    (2, "Mechanician"),
                                    (3, "Archer"),
                                    (4, "Pikeman / Pikegirl"),
                                    (5, "Atalanta"),
                                    (6, "Knight"),
                                    (7, "Magician"),
                                    (8, "Priestess"),
                                ];
                                let map_choices: &[(i32, &str)] = &[
                                    (3, "Ricarten Town (3)"),
                                    (21, "Pillai Town (21)"),
                                    (9, "Navisko Town (9)"),
                                    (0, "Garden of Freedom (0)"),
                                    (1, "Bamboo Forest (1)"),
                                    (2, "Acacia Grove (2)"),
                                    (4, "Refuge of Ancients (4)"),
                                    (8, "Oasis (8)"),
                                    (13, "Dungeon 1F (13)"),
                                    (16, "GM Room (16)"),
                                ];

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(if sel_acc_name.is_empty() {
                                            "Cuenta destino: (selecciona una arriba)".to_string()
                                        } else {
                                            format!("Cuenta destino: {sel_acc_name}")
                                        })
                                        .small()
                                        .color(if sel_acc_name.is_empty() {
                                            STATUS_RED
                                        } else {
                                            ACCENT_GOLD
                                        }),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label("Nombre:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.new_char_name)
                                            .desired_width(140.0)
                                            .hint_text("Ej. Kokoa"),
                                    );
                                    ui.add_space(8.0);
                                    ui.label("Nivel:");
                                    ui.add(egui::DragValue::new(&mut self.new_char_level).range(1..=160));
                                    ui.add_space(8.0);
                                    ui.label("Tier:");
                                    ui.add(egui::DragValue::new(&mut self.new_char_tier).range(1..=4));
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label("Clase:");
                                    let cur_job_label = job_names
                                        .iter()
                                        .find(|(id, _)| *id == self.new_char_job)
                                        .map(|(_, n)| *n)
                                        .unwrap_or("Pikeman / Pikegirl");
                                    egui::ComboBox::from_id_salt("new_char_job_cb")
                                        .selected_text(cur_job_label)
                                        .show_ui(ui, |ui| {
                                            for (id, label) in job_names {
                                                ui.selectable_value(&mut self.new_char_job, *id, *label);
                                            }
                                        });
                                    ui.add_space(6.0);
                                    ui.checkbox(&mut self.new_char_female, "Femenino (Pikegirl)");
                                    ui.add_space(6.0);
                                    ui.label("Rostro:");
                                    egui::ComboBox::from_id_salt("new_char_face_cb")
                                        .selected_text(format!("Rostro {}", self.new_char_face))
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut self.new_char_face, 1, "Rostro 1");
                                            ui.selectable_value(&mut self.new_char_face, 2, "Rostro 2");
                                            ui.selectable_value(&mut self.new_char_face, 3, "Rostro 3");
                                        });
                                    ui.add_space(8.0);
                                    if ui
                                        .add_enabled(
                                            !sel_acc_name.is_empty(),
                                            primary_button("Crear / Guardar personaje"),
                                        )
                                        .clicked()
                                    {
                                        match upsert_character(
                                            &db_path,
                                            &sel_acc_name,
                                            &self.new_char_name,
                                            self.new_char_job,
                                            self.new_char_female,
                                            self.new_char_face,
                                            self.new_char_level,
                                            self.tp_map_id,
                                        ) {
                                            Ok(msg) => {
                                                self.char_tool_ok = true;
                                                self.char_tool_msg = format!(
                                                    "{msg} (Tier {} desbloqueado)",
                                                    self.new_char_tier
                                                );
                                                self.tp_char_name = self.new_char_name.clone();
                                            }
                                            Err(e) => {
                                                self.char_tool_ok = false;
                                                self.char_tool_msg = e;
                                            }
                                        }
                                    }
                                });

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(6.0);
                                ui.label(RichText::new("Teleport rápido").strong());
                                ui.horizontal(|ui| {
                                    ui.label("Personaje:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.tp_char_name)
                                            .desired_width(140.0)
                                            .hint_text("Nombre..."),
                                    );
                                    ui.add_space(8.0);
                                    ui.label("Mapa:");
                                    let cur_map_label = map_choices
                                        .iter()
                                        .find(|(id, _)| *id == self.tp_map_id)
                                        .map(|(_, n)| *n)
                                        .unwrap_or("Ricarten Town (3)");
                                    egui::ComboBox::from_id_salt("tp_map_cb")
                                        .selected_text(cur_map_label)
                                        .show_ui(ui, |ui| {
                                            for (id, label) in map_choices {
                                                ui.selectable_value(&mut self.tp_map_id, *id, *label);
                                            }
                                        });
                                    ui.add_space(8.0);
                                    if ui.button("Teleportar (DB)").clicked() {
                                        match teleport_character_db(
                                            &db_path,
                                            &self.tp_char_name,
                                            self.tp_map_id,
                                        ) {
                                            Ok(msg) => {
                                                self.char_tool_ok = true;
                                                self.char_tool_msg = msg;
                                            }
                                            Err(e) => {
                                                self.char_tool_ok = false;
                                                self.char_tool_msg = e;
                                            }
                                        }
                                    }
                                    if ui.button("Copiar /field").clicked() {
                                        let cmd = format!("/field {}", self.tp_map_id);
                                        ctx.copy_text(cmd.clone());
                                        self.char_tool_ok = true;
                                        self.char_tool_msg =
                                            format!("Copiado al portapapeles: {cmd}");
                                    }
                                });

                                if !self.char_tool_msg.is_empty() {
                                    ui.add_space(6.0);
                                    let col = if self.char_tool_ok {
                                        STATUS_GREEN
                                    } else {
                                        STATUS_RED
                                    };
                                    ui.label(
                                        RichText::new(&self.char_tool_msg).small().color(col),
                                    );
                                }
                            });

                            ui.add_space(12.0);

                            // Collapsible advanced SQL Server migration (kept out of the way)
                            egui::CollapsingHeader::new(
                                RichText::new("Opciones avanzadas (importar desde SQL Server)")
                                    .color(TEXT_MUTED),
                            )
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let mig_label = if self.mig_busy {
                                        "Migrando..."
                                    } else {
                                        "Migrar SQL Server -> priston.db"
                                    };
                                    if ui
                                        .add_enabled(
                                            !self.mig_busy,
                                            egui::Button::new(mig_label),
                                        )
                                        .clicked()
                                    {
                                        let db = self.acc_db.clone();
                                        let target = state.sqlite_path();
                                        let shared_bg = Arc::clone(&shared_arc);
                                        let (tx, rx) = mpsc::channel();
                                        self.mig_rx = Some(rx);
                                        self.mig_busy = true;
                                        self.mig_msg.clear();
                                        thread::spawn(move || {
                                            let res =
                                                migrate_mssql_to_sqlite(&db, &target, |line| {
                                                    if let Ok(mut s) = shared_bg.lock() {
                                                        s.log(line);
                                                    }
                                                });
                                            let _ = tx.send(res);
                                        });
                                    }
                                    if state.sqlite_path().exists() {
                                        if state.is_sqlite_active() {
                                            if ui.small_button("Cambiar a SQL Server").clicked() {
                                                let _ = state.set_sqlite_enabled(false);
                                            }
                                        } else if ui
                                            .small_button("Cambiar a archivo local (priston.db)")
                                            .clicked()
                                        {
                                            let _ = state.set_sqlite_enabled(true);
                                        }
                                    }
                                });
                                if !self.mig_msg.is_empty() {
                                    let col = if self.mig_ok { STATUS_GREEN } else { STATUS_RED };
                                    ui.label(RichText::new(&self.mig_msg).small().color(col));
                                }
                            });
                        }

                        ActiveTab::Spawns => {
                            let db_path = state.sqlite_path();
                            let (bridge_ready, online) = state.read_online_players();
                            ui.label(RichText::new("Bosses y Spawns").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Activa los bosses del mundo o haz aparecer criaturas cerca de tu personaje al instante.",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(14.0);

                            if !state.game_up {
                                egui::Frame::none()
                                    .fill(Color32::from_rgb(48, 42, 30))
                                    .stroke(Stroke::new(1.0_f32, ACCENT_GOLD))
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(Margin::same(12.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(
                                                "El servidor del mundo está apagado. Enciéndelo primero desde 'Jugar solo' o 'Jugar con amigos' y entra con tu personaje.",
                                            )
                                            .color(STATUS_WARN),
                                        );
                                    });
                                ui.add_space(12.0);
                            } else if !bridge_ready {
                                egui::Frame::none()
                                    .fill(Color32::from_rgb(48, 42, 30))
                                    .stroke(Stroke::new(1.0_f32, ACCENT_GOLD))
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(Margin::same(12.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(
                                                "Falta actualizar server.dll en el servidor del mundo.",
                                            )
                                            .strong()
                                            .color(STATUS_WARN),
                                        );
                                        ui.label(
                                            RichText::new(
                                                "Tu Server.exe actual todavía usa la DLL anterior, por eso no detecta jugadores ni ejecuta spawns en vivo. Compila el proyecto 'server' en PristonTale.sln (GameServer / x86) desde el ZIP actualizado y copia bin\\Server\\server.dll en Files\\Server\\login-server\\ y Files\\Server\\game-server\\.",
                                            )
                                            .small()
                                            .color(TEXT_PRIMARY),
                                        );
                                    });
                                ui.add_space(12.0);
                            }

                            // Card 1: World Bosses
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new("Bosses del mundo").size(16.0).strong());
                                ui.label(
                                    RichText::new(
                                        "Actualiza el reloj de bosses al minuto actual y los hace aparecer en sus mapas.",
                                    )
                                    .small()
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);
                                if ui
                                    .add_enabled(
                                        state.game_up,
                                        primary_button("Activar todos los Bosses ahora"),
                                    )
                                    .clicked()
                                {
                                    if !bridge_ready {
                                        self.spawn_ok = false;
                                        self.spawn_msg = "No se ejecutó: actualiza primero server.dll (GameServer) para activar spawns en vivo.".to_string();
                                    } else {
                                        match state.send_game_command("SPAWN_BOSSES") {
                                            Ok(()) => {
                                                self.spawn_ok = true;
                                                self.spawn_msg = "Bosses activados en todos los mapas del mundo.".to_string();
                                            }
                                            Err(e) => {
                                                self.spawn_ok = false;
                                                self.spawn_msg = e;
                                            }
                                        }
                                    }
                                }
                            });

                            ui.add_space(12.0);

                            // Card 2: Spawn Mobs near player
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("Spawnear criaturas cerca del jugador")
                                        .size(16.0)
                                        .strong(),
                                );
                                ui.add_space(8.0);

                                ui.horizontal(|ui| {
                                    ui.label("Jugador objetivo:");
                                    let selected_label = if self.spawn_target_player == "*" {
                                        if !state.game_up {
                                            "Todos los conectados (servidor apagado)".to_string()
                                        } else if !bridge_ready {
                                            "Esperando server.dll actualizado...".to_string()
                                        } else if online.is_empty() {
                                            "Todos los conectados (entra al mundo con tu PJ)".to_string()
                                        } else {
                                            format!("Todos los conectados ({})", online.len())
                                        }
                                    } else {
                                        self.spawn_target_player.clone()
                                    };
                                    egui::ComboBox::from_id_salt("spawn_player_combo")
                                        .selected_text(selected_label)
                                        .width(260.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut self.spawn_target_player,
                                                "*".to_string(),
                                                "Todos los jugadores conectados",
                                            );
                                            for (name, _map, lvl) in &online {
                                                ui.selectable_value(
                                                    &mut self.spawn_target_player,
                                                    name.clone(),
                                                    format!("{name} (Nv.{lvl})"),
                                                );
                                            }
                                        });
                                });

                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label("Criatura elegida:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.spawn_mob_name)
                                            .desired_width(210.0),
                                    );
                                    ui.label("Cantidad:");
                                    ui.add(
                                        egui::DragValue::new(&mut self.spawn_count).range(1..=20),
                                    );
                                    if ui
                                        .add_enabled(
                                            state.game_up && !self.spawn_mob_name.trim().is_empty(),
                                            primary_button("Spawnear cerca"),
                                        )
                                        .clicked()
                                    {
                                        let safe_mob = self.spawn_mob_name.trim().replace('|', " ");
                                        let target = if self.spawn_target_player.trim().is_empty() {
                                            "*"
                                        } else {
                                            self.spawn_target_player.trim()
                                        };
                                        let cmd = format!(
                                            "SPAWN_MOB|{safe_mob}|{}|{target}",
                                            self.spawn_count.clamp(1, 20)
                                        );
                                        if !bridge_ready {
                                            self.spawn_ok = false;
                                            self.spawn_msg = "No se ejecutó: primero compila y copia el nuevo server.dll a game-server\\.".to_string();
                                        } else {
                                            match state.send_game_command(&cmd) {
                                                Ok(()) => {
                                                    self.spawn_ok = true;
                                                    self.spawn_msg = format!(
                                                        "Orden enviada: {} x '{}'. Aparecerán en 1 segundo cerca del jugador.",
                                                        self.spawn_count, safe_mob
                                                    );
                                                }
                                                Err(e) => {
                                                    self.spawn_ok = false;
                                                    self.spawn_msg = e;
                                                }
                                            }
                                        }
                                    }
                                });

                                ui.add_space(8.0);
                                ui.label(RichText::new("Accesos rápidos:").small().color(TEXT_MUTED));
                                ui.horizontal_wrapped(|ui| {
                                    for preset in [
                                        "Santa Goblin",
                                        "Santa Mighty Goblin",
                                        "Santa Super Goblin",
                                        "Babel",
                                        "Valento",
                                        "Kelvezu",
                                        "Mokova",
                                        "Fury",
                                        "Tulla",
                                    ] {
                                        if ui.small_button(preset).clicked() {
                                            self.spawn_mob_name = preset.to_string();
                                        }
                                    }
                                });

                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.label("Buscar en la lista:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.spawn_search)
                                            .desired_width(210.0)
                                            .hint_text("Ej: Goblin, Hopi, Skeleton..."),
                                    );
                                    if ui.button("Buscar").clicked() {
                                        if let Ok(rows) = search_monsters(&db_path, &self.spawn_search)
                                        {
                                            self.spawn_catalog = rows;
                                        }
                                    }
                                });

                                if !self.spawn_catalog.is_empty() {
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        for m in self.spawn_catalog.iter().take(24) {
                                            if ui
                                                .small_button(format!("{} (Nv.{})", m.name, m.level))
                                                .clicked()
                                            {
                                                self.spawn_mob_name = m.name.clone();
                                            }
                                        }
                                    });
                                }

                                if !self.spawn_msg.is_empty() {
                                    ui.add_space(8.0);
                                    let col = if self.spawn_ok { STATUS_GREEN } else { STATUS_RED };
                                    ui.label(RichText::new(&self.spawn_msg).color(col).small());
                                }
                            });
                        }

                        ActiveTab::Admin => {
                            let db_path = state.sqlite_path();
                            ui.label(RichText::new("Ajustes del mundo").size(22.0).strong());
                            ui.label(
                                RichText::new(
                                    "Cambia experiencia, eventos de temporada, personajes, monstruos y drops.",
                                )
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(12.0);

                            ui.horizontal(|ui| {
                                for (tab, label) in [
                                    (AdminSubTab::Rates, "Rates y Eventos"),
                                    (AdminSubTab::Characters, "Personajes"),
                                    (AdminSubTab::Monsters, "Monstruos"),
                                    (AdminSubTab::Drops, "Drops"),
                                ] {
                                    if ui.selectable_label(self.admin_tab == tab, label).clicked() {
                                        self.admin_tab = tab;
                                    }
                                }
                            });
                            ui.separator();
                            ui.add_space(6.0);

                            if !self.admin_msg.is_empty() {
                                let col = if self.admin_ok { STATUS_GREEN } else { STATUS_RED };
                                ui.label(RichText::new(&self.admin_msg).color(col).small());
                                ui.add_space(4.0);
                            }

                            match self.admin_tab {
                                AdminSubTab::Rates => {
                                    notion_card(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(RichText::new("Multiplicadores de experiencia").strong());
                                        ui.add_space(6.0);
                                        egui::Grid::new("rates_grid")
                                            .num_columns(4)
                                            .spacing([14.0, 6.0])
                                            .show(ui, |ui| {
                                                ui.label("Rate EXP:");
                                                ui.add(
                                                    egui::DragValue::new(&mut self.rates.rate_exp)
                                                        .range(1..=1000),
                                                );
                                                ui.label("Bonus evento (%):");
                                                ui.add(
                                                    egui::DragValue::new(&mut self.rates.event_exp)
                                                        .range(0..=1000),
                                                );
                                                ui.end_row();
                                            });

                                        ui.add_space(12.0);
                                        ui.label(RichText::new("Eventos y facilidades").strong());
                                        ui.add_space(6.0);

                                        let prev_christmas = self.rates.christmas;
                                        let prev_easter = self.rates.easter;

                                        egui::Grid::new("events_grid")
                                            .num_columns(3)
                                            .spacing([18.0, 6.0])
                                            .show(ui, |ui| {
                                                ui.checkbox(&mut self.rates.christmas, "Navidad (Santa Goblin)");
                                                ui.checkbox(&mut self.rates.halloween, "Halloween");
                                                ui.checkbox(&mut self.rates.easter, "Pascua");
                                                ui.end_row();
                                                ui.checkbox(&mut self.rates.aging_free, "Aging gratis");
                                                ui.checkbox(&mut self.rates.event_girl_free, "Event Girl gratis");
                                                ui.checkbox(&mut self.rates.bellatra, "Bellatra");
                                                ui.end_row();
                                                ui.checkbox(&mut self.rates.siege_war, "Bless Castle (Siege)");
                                                ui.checkbox(&mut self.rates.wanted_moriph, "Wanted Moriph");
                                                ui.checkbox(&mut self.rates.wanted_wolf, "Wanted Wolf");
                                                ui.end_row();
                                                ui.checkbox(&mut self.rates.mimic, "Mimic");
                                                ui.checkbox(&mut self.rates.star_wars, "Star Wars");
                                                ui.checkbox(&mut self.rates.bee, "Abejas");
                                                ui.end_row();
                                                ui.checkbox(&mut self.rates.monster_damage_reduce, "Reducir daño mobs");
                                                ui.label("");
                                                ui.label("");
                                                ui.end_row();
                                            });

                                        // Keep Christmas & Easter mutually exclusive so Easter doesn't silently turn off Christmas
                                        if self.rates.christmas && !prev_christmas {
                                            self.rates.easter = false;
                                        } else if self.rates.easter && !prev_easter {
                                            self.rates.christmas = false;
                                        }

                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new("Nota: Navidad y Pascua no se activan juntos; el servidor ya aumenta los Santa Goblins para que aparezcan seguido.")
                                                .small()
                                                .color(TEXT_MUTED),
                                        );

                                        ui.add_space(10.0);
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add(primary_button("Guardar y aplicar ahora"))
                                                .clicked()
                                            {
                                                let g_ini =
                                                    state.game_srv_dir().join("server.ini");
                                                let l_ini = state.login_dir().join("server.ini");
                                                let res_g = save_rates_config(&g_ini, &self.rates);
                                                let res_l = if l_ini.exists() {
                                                    save_rates_config(&l_ini, &self.rates)
                                                } else {
                                                    Ok(())
                                                };
                                                match res_g.and(res_l) {
                                                    Ok(()) => {
                                                        if state.game_up {
                                                            let cmds = [
                                                                format!("SET_EVENT|RateExp|{}", self.rates.rate_exp),
                                                                format!("SET_EVENT|EventExp|{}", self.rates.event_exp),
                                                                format!("SET_EVENT|Christmas|{}", if self.rates.christmas { 1 } else { 0 }),
                                                                format!("SET_EVENT|Halloween|{}", if self.rates.halloween { 1 } else { 0 }),
                                                                format!("SET_EVENT|Easter|{}", if self.rates.easter { 1 } else { 0 }),
                                                                format!("SET_EVENT|StarWars|{}", if self.rates.star_wars { 1 } else { 0 }),
                                                                format!("SET_EVENT|Bee|{}", if self.rates.bee { 1 } else { 0 }),
                                                                format!("SET_EVENT|AgingFree|{}", if self.rates.aging_free { 1 } else { 0 }),
                                                                format!("SET_EVENT|EventGirlFree|{}", if self.rates.event_girl_free { 1 } else { 0 }),
                                                                format!("SET_EVENT|MonsterDamageReduce|{}", if self.rates.monster_damage_reduce { 1 } else { 0 }),
                                                            ];
                                                            let _ = state.send_game_command(&cmds.join("\n"));
                                                            self.admin_msg = "Cambios guardados y aplicados en vivo al servidor.".to_string();
                                                        } else {
                                                            self.admin_msg = "Cambios guardados en server.ini.".to_string();
                                                        }
                                                        self.admin_ok = true;
                                                    }
                                                    Err(e) => {
                                                        self.admin_ok = false;
                                                        self.admin_msg = e;
                                                    }
                                                }
                                            }
                                            if ui.button("Recargar").clicked() {
                                                self.rates = read_rates_config(
                                                    &state.game_srv_dir().join("server.ini"),
                                                );
                                                self.admin_ok = true;
                                                self.admin_msg = "Valores recargados.".to_string();
                                            }
                                        });
                                    });
                                }

                                AdminSubTab::Characters => {
                                    notion_card(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label("Buscar:");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.admin_char_filter,
                                                )
                                                .desired_width(200.0)
                                                .hint_text("personaje o cuenta..."),
                                            );
                                            if ui.button("Buscar").clicked() {
                                                match list_characters(
                                                    &db_path,
                                                    &self.admin_char_filter,
                                                ) {
                                                    Ok(rows) => {
                                                        self.admin_chars = rows;
                                                        self.admin_ok = true;
                                                        self.admin_msg = format!(
                                                            "{} personaje(s).",
                                                            self.admin_chars.len()
                                                        );
                                                    }
                                                    Err(e) => {
                                                        self.admin_ok = false;
                                                        self.admin_msg = e;
                                                    }
                                                }
                                            }
                                        });
                                        ui.add_space(6.0);
                                        let mut pending: Option<(i64, String, i64, i64)> = None;
                                        for row in &mut self.admin_chars {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} ({})",
                                                        row.name, row.account_name
                                                    ))
                                                    .strong(),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.level)
                                                        .range(1..=200)
                                                        .prefix("Nivel "),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.gold)
                                                        .range(0..=2_000_000_000)
                                                        .prefix("Oro "),
                                                );
                                                if ui.small_button("Guardar").clicked() {
                                                    pending = Some((
                                                        row.id,
                                                        row.name.clone(),
                                                        row.level,
                                                        row.gold,
                                                    ));
                                                }
                                            });
                                        }
                                        if let Some((id, name, level, gold)) = pending {
                                            match update_character(&db_path, id, level, gold) {
                                                Ok(()) => {
                                                    self.admin_ok = true;
                                                    self.admin_msg =
                                                        format!("Personaje '{name}' actualizado.");
                                                }
                                                Err(e) => {
                                                    self.admin_ok = false;
                                                    self.admin_msg = e;
                                                }
                                            }
                                        }
                                    });
                                }

                                AdminSubTab::Monsters => {
                                    notion_card(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label("Buscar monstruo:");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.admin_mob_filter,
                                                )
                                                .desired_width(200.0)
                                                .hint_text("ej. Goblin, Babel..."),
                                            );
                                            if ui.button("Buscar").clicked() {
                                                match search_monsters(
                                                    &db_path,
                                                    &self.admin_mob_filter,
                                                ) {
                                                    Ok(rows) => {
                                                        self.admin_mobs = rows;
                                                        self.admin_ok = true;
                                                        self.admin_msg = format!(
                                                            "{} monstruo(s).",
                                                            self.admin_mobs.len()
                                                        );
                                                    }
                                                    Err(e) => {
                                                        self.admin_ok = false;
                                                        self.admin_msg = e;
                                                    }
                                                }
                                            }
                                        });
                                        ui.add_space(6.0);
                                        let mut pending: Option<(i64, String, i64, i64, i64)> =
                                            None;
                                        for row in &mut self.admin_mobs {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} (Nv.{})",
                                                        row.name, row.level
                                                    ))
                                                    .strong(),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.hp)
                                                        .range(1..=50_000_000)
                                                        .prefix("HP "),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.exp)
                                                        .range(0..=100_000_000)
                                                        .prefix("EXP "),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.drop_qty)
                                                        .range(0..=20)
                                                        .prefix("Drops "),
                                                );
                                                if ui.small_button("Guardar").clicked() {
                                                    pending = Some((
                                                        row.monster_id,
                                                        row.name.clone(),
                                                        row.hp,
                                                        row.exp,
                                                        row.drop_qty,
                                                    ));
                                                }
                                            });
                                        }
                                        if let Some((mid, name, hp, exp, dq)) = pending {
                                            match update_monster(&db_path, mid, &name, hp, exp, dq)
                                            {
                                                Ok(()) => {
                                                    self.admin_ok = true;
                                                    self.admin_msg = format!(
                                                        "'{name}' guardado (reinicia el servidor para recargar monstruos)."
                                                    );
                                                }
                                                Err(e) => {
                                                    self.admin_ok = false;
                                                    self.admin_msg = e;
                                                }
                                            }
                                        }
                                    });
                                }

                                AdminSubTab::Drops => {
                                    notion_card(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label("Buscar drop:");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.admin_drop_filter,
                                                )
                                                .desired_width(200.0)
                                                .hint_text("DropID o ítem (ej. WA101)..."),
                                            );
                                            if ui.button("Buscar").clicked() {
                                                match search_drops(
                                                    &db_path,
                                                    &self.admin_drop_filter,
                                                ) {
                                                    Ok(rows) => {
                                                        self.admin_drops = rows;
                                                        self.admin_ok = true;
                                                        self.admin_msg = format!(
                                                            "{} drop(s).",
                                                            self.admin_drops.len()
                                                        );
                                                    }
                                                    Err(e) => {
                                                        self.admin_ok = false;
                                                        self.admin_msg = e;
                                                    }
                                                }
                                            }
                                        });
                                        ui.add_space(6.0);
                                        let mut pending: Option<DropRow> = None;
                                        for row in &mut self.admin_drops {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(format!("Drop #{}", row.drop_id))
                                                        .strong(),
                                                );
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut row.items)
                                                        .desired_width(150.0),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.chance)
                                                        .range(0..=1_000_000)
                                                        .prefix("Prob. "),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.gold_min)
                                                        .range(0..=1_000_000_000)
                                                        .prefix("Oro min "),
                                                );
                                                ui.add(
                                                    egui::DragValue::new(&mut row.gold_max)
                                                        .range(0..=1_000_000_000)
                                                        .prefix("Oro max "),
                                                );
                                                if ui.small_button("Guardar").clicked() {
                                                    pending = Some(row.clone());
                                                }
                                            });
                                        }
                                        if let Some(row) = pending {
                                            match update_drop(&db_path, &row) {
                                                Ok(()) => {
                                                    self.admin_ok = true;
                                                    self.admin_msg = format!(
                                                        "Drop #{} guardado (reinicia el servidor para recargar drops).",
                                                        row.drop_id
                                                    );
                                                }
                                                Err(e) => {
                                                    self.admin_ok = false;
                                                    self.admin_msg = e;
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                        }

                        ActiveTab::Logs => {
                            ui.label(RichText::new("Registros de actividad").size(22.0).strong());
                            ui.label(
                                RichText::new("Historial técnico del launcher y de los servidores.")
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(10.0);

                            ui.horizontal(|ui| {
                                for (f, label) in [
                                    (LogFilter::All, "Todos"),
                                    (LogFilter::Launcher, "Launcher"),
                                    (LogFilter::Login, "Login"),
                                    (LogFilter::Game, "Mundo"),
                                ] {
                                    if ui.selectable_label(self.log_filter == f, label).clicked() {
                                        self.log_filter = f;
                                    }
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Limpiar").clicked() {
                                            let target = match self.log_filter {
                                                LogFilter::All => None,
                                                LogFilter::Launcher => Some(LogSource::Launcher),
                                                LogFilter::Login => Some(LogSource::Login),
                                                LogFilter::Game => Some(LogSource::Game),
                                            };
                                            state.clear_logs(target);
                                        }
                                        if ui.small_button("Abrir archivo").clicked() {
                                            let src = match self.log_filter {
                                                LogFilter::Login => LogSource::Login,
                                                LogFilter::Game | LogFilter::All => LogSource::Game,
                                                LogFilter::Launcher => LogSource::Launcher,
                                            };
                                            state.open_log_file(src);
                                        }
                                    },
                                );
                            });

                            ui.add_space(6.0);
                            notion_card(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::ScrollArea::vertical()
                                    .id_salt("logs_page_scroll")
                                    .stick_to_bottom(true)
                                    .max_height(430.0)
                                    .show(ui, |ui| {
                                        let mut shown = 0usize;
                                        for entry in &state.logs {
                                            let visible = match self.log_filter {
                                                LogFilter::All => true,
                                                LogFilter::Launcher => {
                                                    entry.source == LogSource::Launcher
                                                }
                                                LogFilter::Login => {
                                                    entry.source == LogSource::Login
                                                }
                                                LogFilter::Game => entry.source == LogSource::Game,
                                            };
                                            if !visible {
                                                continue;
                                            }
                                            shown += 1;
                                            ui.label(
                                                RichText::new(&entry.line)
                                                    .monospace()
                                                    .small()
                                                    .color(Self::log_color(&entry.line)),
                                            );
                                        }
                                        if shown == 0 {
                                            ui.label(
                                                RichText::new("Sin registros todavía.")
                                                    .small()
                                                    .color(TEXT_MUTED),
                                            );
                                        }
                                    });
                            });
                        }
                    });

                if let Some(err) = state.last_error.clone() {
                    ui.add_space(10.0);
                    egui::Frame::none()
                        .fill(Color32::from_rgb(56, 36, 36))
                        .stroke(Stroke::new(1.0_f32, STATUS_RED))
                        .rounding(Rounding::same(6.0))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).color(Color32::from_rgb(255, 195, 195)));
                        });
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(mut s) = self.shared.lock() {
            if s.stop_on_exit {
                s.stop_servers();
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let shared = Arc::new(Mutex::new(AppState::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    start_control_server(Arc::clone(&shared));

    if args.iter().any(|a| a == "--check-only") {
        let (login_up, game_up, sql_up, sql_msg) = {
            let s = shared.lock().unwrap();
            let (l, g) = if s.mode == RunMode::Join {
                (
                    check_tcp(&s.host_ip, s.login_port, 180),
                    check_tcp(&s.host_ip, s.game_port, 180),
                )
            } else {
                (
                    network::is_local_port_listening(s.login_port),
                    network::is_local_port_listening(s.game_port),
                )
            };
            let (ok, msg) = network::check_sql_server_available();
            (l, g, ok, msg)
        };
        let mut s = shared.lock().unwrap();
        s.apply_status_update(login_up, game_up, sql_up, sql_msg);
        println!("{}", serde_json::to_string_pretty(&s.snapshot()).unwrap());
        return;
    }

    start_status_monitor(Arc::clone(&shared), Arc::clone(&shutdown));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 680.0])
            .with_min_inner_size([780.0, 580.0])
            .with_icon(Arc::new(build_app_icon()))
            .with_title("Priston Tale"),
        ..Default::default()
    };

    let shared_for_app = Arc::clone(&shared);
    let shutdown_for_app = Arc::clone(&shutdown);
    if let Err(e) = eframe::run_native(
        "Priston Tale",
        options,
        Box::new(|_cc| Ok(Box::new(LauncherApp::new(shared_for_app, shutdown_for_app)))),
    ) {
        shutdown.store(true, Ordering::Release);
        eprintln!("No se pudo abrir la interfaz gráfica: {e}");
    }
}
