//! # Web Server, Router, and API Handlers
//!
//! This module implements the HTTP web server and REST API for EV3 robot control.
//! It serves single-page application assets, dispatches motor and sensor commands, and delivers telemetry.
//!
//! Consolidates HTTP routing, JSON payload parsing, and web asset delivery into a single cohesive file.
//! Route handlers and router dispatching are tightly coupled, each handler being called only from `handle_request`.
//! Merging them into `web.rs` eliminates unnecessary file hopping and removes an inverted dependency where sysfs
//! drivers previously imported from the web module.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, StatusCode};
use crate::controller::MotorController;

pub use crate::sysfs::SensorStatus;

/// Incoming JSON payload for single-port commands.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PortCommandPayload {
    pub command: Option<String>,
    pub speed: Option<i32>,
    pub degrees: Option<i32>,
    pub stop_action: Option<String>,
    pub mode: Option<String>,
    pub seq: Option<u64>,
}

/// Single item within a multi-port batch command payload.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BatchItemPayload {
    pub port: String,
    #[serde(flatten)]
    pub payload: PortCommandPayload,
}

/// Incoming JSON payload for synchronized batch operations.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct BatchCommandPayload {
    pub heartbeat_ms: Option<u64>,
    pub seq: Option<u64>,
    pub commands: Vec<BatchItemPayload>,
}

/// Strongly-typed hardware command variants evaluated from JSON inputs.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedPortCommand {
    RunForever { speed: i32 },
    RunToRelPos { speed: i32, position_sp: i32, stop_action: String },
    Stop { stop_action: String },
    Reset,
    SetMode { mode: String },
}

impl PortCommandPayload {
    /// Maps input JSON fields to an executable hardware command variant.
    ///
    /// 1. Checks explicit `command` string: "stop", "reset", "run-forever", "run-to-rel-pos", or "mode".
    /// 2. If `command` is omitted, infers command from present fields:
    ///    - `mode` -> `SetMode`
    ///    - `degrees` -> `RunToRelPos`
    ///    - `speed == 0` -> `Stop`
    ///    - `speed != 0` -> `RunForever`
    ///    - `stop_action` -> `Stop`
    ///
    /// Pure resolution logic testable with unit tests without running an HTTP server or hardware.
    pub fn resolve(&self, max_speed: i32) -> Result<ResolvedPortCommand, String> {
        let stop_act = self.stop_action.clone().unwrap_or_else(|| "brake".into());
        let clamped_speed = self.speed.unwrap_or(max_speed / 2).clamp(-max_speed, max_speed);
        let rel_pos = |deg: i32, stop_action: String| ResolvedPortCommand::RunToRelPos {
            speed: clamped_speed,
            position_sp: deg,
            stop_action,
        };

        if let Some(ref cmd) = self.command {
            return match cmd.to_ascii_lowercase().as_str() {
                "stop" => Ok(ResolvedPortCommand::Stop { stop_action: stop_act }),
                "reset" => Ok(ResolvedPortCommand::Reset),
                "run-forever" => Ok(ResolvedPortCommand::RunForever { speed: clamped_speed }),
                "run-to-rel-pos" | "step" => Ok(rel_pos(self.degrees.unwrap_or(90), stop_act)),
                "mode" => self
                    .mode
                    .clone()
                    .map(|mode| ResolvedPortCommand::SetMode { mode })
                    .ok_or_else(|| "Mode command requires 'mode' parameter".into()),
                other => Err(format!("Unrecognized command: '{}'", other)),
            };
        }

        // Inferred commands when 'command' parameter is omitted
        if let Some(ref m) = self.mode {
            return Ok(ResolvedPortCommand::SetMode { mode: m.clone() });
        }
        if let Some(deg) = self.degrees {
            return Ok(rel_pos(deg, stop_act));
        }
        if let Some(sp) = self.speed {
            if sp == 0 {
                return Ok(ResolvedPortCommand::Stop { stop_action: stop_act });
            }
            return Ok(ResolvedPortCommand::RunForever { speed: clamped_speed });
        }
        if self.stop_action.is_some() {
            return Ok(ResolvedPortCommand::Stop { stop_action: stop_act });
        }

        Err("Could not infer command from payload (specify 'command', 'speed', or 'degrees')".into())
    }
}

pub const MOTOR_PORTS: [&str; 4] = ["A", "B", "C", "D"];
pub const SENSOR_PORTS: [&str; 4] = ["1", "2", "3", "4"];

/// Checks whether an identifier denotes a motor output port.
///
/// Compares port string case-insensitively against ["A", "B", "C", "D"].
///
/// Shared by router command dispatch and controller max speed lookups.
pub fn is_motor_port(port: &str) -> bool {
    MOTOR_PORTS.iter().any(|p| p.eq_ignore_ascii_case(port))
}

/// Checks whether an identifier denotes a sensor input port.
///
/// Compares port string case-insensitively against ["1", "2", "3", "4"].
///
/// Shared by router command dispatch and controller mode lookups.
pub fn is_sensor_port(port: &str) -> bool {
    SENSOR_PORTS.iter().any(|p| p.eq_ignore_ascii_case(port))
}

/// Converts common socket aliases into canonical uppercase port tokens.
///
/// Maps strings like "outA", "PortB", or "in1" to "A", "B", or "1".
///
/// Normalizes port tokens from URL paths and batch JSON payloads before processing.
pub fn normalize_port_name(port: &str) -> Option<String> {
    let clean = port.trim().to_ascii_uppercase();
    match clean.as_str() {
        "A" | "OUTA" | "PORTA" => Some("A".into()),
        "B" | "OUTB" | "PORTB" => Some("B".into()),
        "C" | "OUTC" | "PORTC" => Some("C".into()),
        "D" | "OUTD" | "PORTD" => Some("D".into()),
        "1" | "IN1" | "PORT1" => Some("1".into()),
        "2" | "IN2" | "PORT2" => Some("2".into()),
        "3" | "IN3" | "PORT3" => Some("3".into()),
        "4" | "IN4" | "PORT4" => Some("4".into()),
        _ => None,
    }
}

/// Standard JSON transport envelope for all REST API endpoints.
#[derive(Debug, Serialize)]
pub struct ApiResponse<T: Serialize> {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl<T: Serialize> ApiResponse<T> {
    /// Wraps successful results into the standard response envelope.
    pub fn ok(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    /// Wraps error diagnostics into the standard response envelope.
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(message.into()),
        }
    }
}

/// Trims default port suffixes (:80 and :443) from origin and host headers.
///
/// Removes trailing ":80" or ":443" to enable accurate cross-origin comparison.
///
/// Browsers often omit port 80 in Origin headers while Host includes ":80".
pub(crate) fn strip_default_port(host: &str) -> &str {
    let trimmed = host.trim();
    if let Some(stripped) = trimmed.strip_suffix(":80") {
        stripped
    } else if let Some(stripped) = trimmed.strip_suffix(":443") {
        stripped
    } else {
        trimmed
    }
}

/// HTTP request router dispatching API calls and serving web assets.
pub struct Router {
    controller: Arc<MotorController>,
    assets_dir: PathBuf,
    widgets_dir: PathBuf,
    start_time: Instant,
    last_status_ms: AtomicU64,
    last_cmd_ms: AtomicU64,
}

impl Router {
    /// Creates a router with default asset paths.
    ///
    /// Checks `WEB_ASSETS_DIR` environment variable, defaulting to `/home/robot/web_assets`
    /// or `web_assets` in mock simulation mode.
    ///
    /// Production entry point called in `main.rs`.
    pub fn new(controller: Arc<MotorController>) -> Self {
        let is_mock = controller.is_mock();
        let assets_dir: PathBuf = std::env::var("WEB_ASSETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                if is_mock && !Path::new("/home/robot/web_assets").exists() {
                    PathBuf::from("web_assets")
                } else {
                    PathBuf::from("/home/robot/web_assets")
                }
            });
        Self::new_with_dir(controller, &assets_dir)
    }

    /// Creates a router with an explicit assets directory path.
    ///
    /// Sets `widgets_dir = assets_dir.join("widgets")` and logs asset paths.
    ///
    /// Allows unit tests to provide a temporary directory for widget asset resolution.
    pub fn new_with_dir(controller: Arc<MotorController>, assets_dir: &Path) -> Self {
        let widgets_dir = assets_dir.join("widgets");
        println!("[ROUTER] Serving web assets from {:?} (widgets: {:?})", assets_dir, widgets_dir);
        Self {
            controller,
            assets_dir: assets_dir.to_path_buf(),
            widgets_dir,
            start_time: Instant::now(),
            last_status_ms: AtomicU64::new(0),
            last_cmd_ms: AtomicU64::new(0),
        }
    }

    /// Records the current millisecond timestamp in `slot` and returns the gap since the previous call.
    ///
    /// Stores `elapsed_ms + 1` in the atomic slot so zero represents "no prior request yet".
    /// Shared by `/api/status`, `/api/batch`, `/api/port/*`, and `/api/estop` to measure idle gaps
    /// across worker threads without taking a mutex.
    fn swap_gap_ms(&self, slot: &AtomicU64) -> Option<u64> {
        let now = self.start_time.elapsed().as_millis() as u64 + 1;
        let prev = slot.swap(now, Ordering::Relaxed);
        (prev > 0).then(|| now.saturating_sub(prev))
    }

    /// Evaluates incoming HTTP verb and path to execute endpoint logic.
    ///
    /// 1. Rejects cross-origin POST requests by verifying that Origin matches Host.
    /// 2. Returns 405 Method Not Allowed for OPTIONS preflight requests.
    /// 3. Serves core SPA files (`/`, `/run`, `/design`, `/style.css`, `/app.js`) from `assets_dir`.
    /// 4. Serves `/widgets/*` files from `widgets_dir`.
    /// 5. Routes API endpoints:
    ///    - `GET /api/widgets`: Lists available widget scripts in `widgets_dir`.
    ///    - `GET /api/status`: Returns cached telemetry in <0.05 ms without sysfs I/O.
    ///    - `POST /api/shutdown`: Triggers system poweroff.
    ///    - `POST /api/estop`: Halts all motors immediately.
    ///    - `POST /api/rescan`: Re-enumerates connected hardware.
    ///    - `POST /api/batch`: Executes synchronized multi-port motor actions.
    ///    - `POST /api/port/{port}`: Executes single-port motor or sensor commands.
    ///
    /// Primary HTTP entry point called by each worker thread in the thread pool.
    pub fn handle_request(&self, mut request: Request) {
        let t_start = Instant::now();
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or("/");
        let method = request.method().clone();

        // Reject cross-origin requests to prevent unauthorized actuation
        if method == Method::Post {
            let headers = request.headers().to_vec();
            let host_hdr = headers.iter().find(|h| h.field.equiv("Host")).map(|h| h.value.as_str());
            let origin_hdr = headers.iter().find(|h| h.field.equiv("Origin")).map(|h| h.value.as_str());

            if let (Some(origin), Some(host)) = (origin_hdr, host_hdr) {
                let clean_origin = origin.trim_start_matches("http://").trim_start_matches("https://");
                let clean_origin_host = clean_origin.split('/').next().unwrap_or("");
                let norm_origin = strip_default_port(clean_origin_host);
                let norm_host = strip_default_port(host);
                if !norm_origin.eq_ignore_ascii_case(norm_host) {
                    eprintln!("[SECURITY] Rejected cross-origin POST from Origin '{}' targeting Host '{}'", origin, host);
                    self.respond_json(request, StatusCode(403), &ApiResponse::<()>::err("Cross-origin requests forbidden"), t_start);
                    return;
                }
            }
        }

        // Return 405 for preflight OPTIONS requests (CORS is disabled)
        if method == Method::Options {
            let res = Response::empty(StatusCode(405));
            if let Err(e) = request.respond(res) {
                eprintln!("[HTTP WARN] Failed sending OPTIONS response: {}", e);
            }
            return;
        }

        let is_head = method == Method::Head;
        match (method, path) {
            // Static Web Assets (supporting GET and HEAD) served from assets_dir on disk
            (Method::Get, "/") | (Method::Head, "/") | (Method::Get, "/run") | (Method::Head, "/run") | (Method::Get, "/design") | (Method::Head, "/design") => {
                self.serve_asset_file(request, "index.html", "text/html; charset=utf-8", is_head, t_start);
            }
            (Method::Get, "/style.css") | (Method::Head, "/style.css") => {
                self.serve_asset_file(request, "style.css", "text/css; charset=utf-8", is_head, t_start);
            }
            (Method::Get, "/app.js") | (Method::Head, "/app.js") => {
                self.serve_asset_file(request, "app.js", "application/javascript; charset=utf-8", is_head, t_start);
            }
            (Method::Get, "/favicon.ico") | (Method::Head, "/favicon.ico") => {
                let res = Response::empty(StatusCode(204));
                let _ = request.respond(res);
            }

            // Modular Widget Assets (supporting GET and HEAD)
            (Method::Get, p) if p.starts_with("/widgets/") => {
                self.handle_widget_request(request, p, false, t_start);
            }
            (Method::Head, p) if p.starts_with("/widgets/") => {
                self.handle_widget_request(request, p, true, t_start);
            }

            // Available Widgets Discovery Endpoint
            (Method::Get, "/api/widgets") => {
                self.handle_list_widgets(request, t_start);
            }

            // Telemetry Endpoint (reads in <0.05ms from RAM cache)
            (Method::Get, "/api/status") => {
                if let Some(gap_ms) = self.swap_gap_ms(&self.last_status_ms) {
                    if gap_ms >= 1500 {
                        eprintln!("[DIAG HTTP GAP] GET /api/status arrived after {}ms", gap_ms);
                    }
                }
                let status = self.controller.get_system_status();
                let resp_ms = self.respond_json(request, StatusCode(200), &ApiResponse::ok(status), t_start);
                let total_ms = t_start.elapsed().as_millis();
                if total_ms >= 50 {
                    eprintln!("[DIAG SLOW HTTP] GET /api/status total={}ms resp={}ms", total_ms, resp_ms);
                }
            }

            // Clean System Shutdown
            (Method::Post, "/api/shutdown") => {
                println!("[SYSTEM] System poweroff requested via Web API.");
                self.respond_json(request, StatusCode(200), &ApiResponse::ok("System is powering off..."), t_start);
                let is_mock = self.controller.is_mock();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    if is_mock {
                        println!("[MOCK] Simulation poweroff completed.");
                    } else {
                        if let Err(e) = std::process::Command::new("systemctl").arg("poweroff").status() {
                            eprintln!("[SYSTEM ERROR] Failed executing systemctl poweroff: {}", e);
                        }
                    }
                });
            }

            // Global Emergency Stop
            (Method::Post, "/api/estop") => {
                let idle_ms = self.swap_gap_ms(&self.last_cmd_ms).unwrap_or(0);
                let resp_ms = match self.controller.emergency_stop() {
                    Ok(_) => self.respond_json(request, StatusCode(200), &ApiResponse::ok("All motors stopped"), t_start),
                    Err(e) => self.respond_json(request, StatusCode(500), &ApiResponse::<()>::err(e), t_start),
                };
                let total_ms = t_start.elapsed().as_millis();
                if total_ms >= 50 {
                    eprintln!("[DIAG SLOW HTTP] POST /api/estop total={}ms resp={}ms idle={}ms", total_ms, resp_ms, idle_ms);
                }
            }

            // Rescan Hardware Devices Endpoint
            (Method::Post, "/api/rescan") => {
                match self.controller.rescan() {
                    Ok(ports) => self.respond_json(request, StatusCode(200), &ApiResponse::ok(ports), t_start),
                    Err(e) => self.respond_json(request, StatusCode(500), &ApiResponse::<()>::err(e), t_start),
                };
            }

            // Explicit On-Demand Widget Updater Endpoint
            (Method::Post, "/update") | (Method::Post, "/api/update") => {
                let api_url = std::env::var("WIDGET_UPDATE_URL").unwrap_or_else(|_| {
                    "https://api.github.com/repos/salamanders/ev3_next/contents/web_assets/widgets".to_string()
                });
                match crate::updater::check_and_update_widgets(&api_url, &self.widgets_dir, 10) {
                    Ok(summary) => self.respond_json(request, StatusCode(200), &ApiResponse::ok(summary), t_start),
                    Err(e) => self.respond_json(request, StatusCode(500), &ApiResponse::<()>::err(e), t_start),
                };
            }

            // Batch Port Commands: POST /api/batch
            (Method::Post, "/api/batch") => {
                let idle_ms = self.swap_gap_ms(&self.last_cmd_ms).unwrap_or(0);
                let body_start = Instant::now();
                let parsed = self.read_json_body::<BatchCommandPayload>(&mut request);
                let body_ms = body_start.elapsed().as_millis();
                let (exec_ms, resp_ms) = match parsed {
                    Ok(batch) => {
                        let exec_start = Instant::now();
                        let res = self.controller.execute_batch(&batch);
                        let ems = exec_start.elapsed().as_millis();
                        let rms = match res {
                            Ok(results) => self.respond_json(request, StatusCode(200), &ApiResponse::ok(results), t_start),
                            Err(e) => self.respond_json(request, StatusCode(500), &ApiResponse::<()>::err(e), t_start),
                        };
                        (ems, rms)
                    }
                    Err(e) => (0, self.respond_json(request, StatusCode(400), &ApiResponse::<()>::err(e), t_start)),
                };
                let total_ms = t_start.elapsed().as_millis();
                if total_ms >= 50 {
                    eprintln!(
                        "[DIAG SLOW HTTP] POST /api/batch body={}ms exec={}ms resp={}ms total={}ms idle={}ms",
                        body_ms, exec_ms, resp_ms, total_ms, idle_ms
                    );
                }
            }

            // Unified Port Command Endpoint: POST /api/port/{port}
            (Method::Post, p) if p.starts_with("/api/port/") => {
                self.handle_port_post(request, p, t_start);
            }

            _ => {
                self.respond_json(request, StatusCode(404), &ApiResponse::<()>::err("Endpoint not found"), t_start);
            }
        }
    }

    /// Handles single port commands (`POST /api/port/{port}`).
    ///
    /// Normalizes port name, reads JSON payload, resolves commands, and executes on controller.
    ///
    /// Sub-handler keeping `handle_request` clean and structured.
    fn handle_port_post(&self, mut request: Request, path: &str, t_start: Instant) {
        let idle_ms = self.swap_gap_ms(&self.last_cmd_ms).unwrap_or(0);
        let raw_port = path.trim_start_matches("/api/port/");
        let normalized = match normalize_port_name(raw_port) {
            Some(p) => p,
            None => {
                self.respond_json(request, StatusCode(400), &ApiResponse::<()>::err(format!("Invalid port: '{}'", raw_port)), t_start);
                return;
            }
        };

        let body_start = Instant::now();
        let payload = match self.read_json_body::<PortCommandPayload>(&mut request) {
            Ok(p) => p,
            Err(e) => {
                let body_ms = body_start.elapsed().as_millis();
                let resp_ms = self.respond_json(request, StatusCode(400), &ApiResponse::<()>::err(e), t_start);
                let total_ms = t_start.elapsed().as_millis();
                if total_ms >= 50 {
                    eprintln!(
                        "[DIAG SLOW HTTP] POST {} body={}ms resp={}ms total={}ms idle={}ms",
                        path, body_ms, resp_ms, total_ms, idle_ms
                    );
                }
                return;
            }
        };
        let body_ms = body_start.elapsed().as_millis();

        let max_speed = self.controller.resolve_max_speed(&normalized);
        let exec_start = Instant::now();
        let (exec_ms, resp_ms) = match payload.resolve(max_speed) {
            Ok(cmd) => {
                let res = self.controller.execute_port_command(&normalized, &cmd, payload.seq);
                let ems = exec_start.elapsed().as_millis();
                let rms = match res {
                    Ok(msg) => self.respond_json(request, StatusCode(200), &ApiResponse::ok(msg), t_start),
                    Err(e) => self.respond_json(request, StatusCode(500), &ApiResponse::<()>::err(e), t_start),
                };
                (ems, rms)
            }
            Err(e) => (0, self.respond_json(request, StatusCode(400), &ApiResponse::<()>::err(e), t_start)),
        };

        let total_ms = t_start.elapsed().as_millis();
        if total_ms >= 50 {
            eprintln!(
                "[DIAG SLOW HTTP] POST {} body={}ms exec={}ms resp={}ms total={}ms idle={}ms",
                path, body_ms, exec_ms, resp_ms, total_ms, idle_ms
            );
        }
    }

    /// Reads and deserializes JSON request body with a 4 KB size limit.
    ///
    /// Verifies `body_length <= 4096`, reads stream content into a string, and deserializes using serde.
    ///
    /// Prevents denial of service by rejecting payloads larger than 4 KB on the 64 MB EV3.
    fn read_json_body<T: serde::de::DeserializeOwned>(&self, request: &mut Request) -> Result<T, String> {
        if let Some(len) = request.body_length() {
            if len > 4096 {
                return Err("Request body exceeds 4KB limit".into());
            }
        }
        let mut body = String::new();
        request.as_reader().take(4096).read_to_string(&mut body).map_err(|e| {
            eprintln!("[HTTP WARN] Failed to read request body: {}", e);
            format!("Failed to read request body: {}", e)
        })?;
        serde_json::from_str::<T>(&body).map_err(|e| format!("Invalid JSON payload: {}", e))
    }

    /// Lists all `*.js` widget names present in `widgets_dir` on disk.
    ///
    /// Scans `self.widgets_dir`, extracts the stem of each `.js` file, sorts the list alphabetically,
    /// and returns it as a JSON array via `GET /api/widgets`.
    fn handle_list_widgets(&self, request: Request, t_start: Instant) {
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.widgets_dir) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().to_string();
                if let Some(stem) = file_name.strip_suffix(".js") {
                    if !stem.is_empty() && !stem.starts_with('.') {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        self.respond_json(request, StatusCode(200), &ApiResponse::ok(names), t_start);
    }

    /// Resolves and serves widget assets directly from `widgets_dir` on disk.
    ///
    /// Rejects path traversal characters (`..`, null bytes, URL encoded `%2e`), determines Content-Type,
    /// and serves the requested file from `self.widgets_dir`.
    fn handle_widget_request(&self, request: Request, full_path: &str, is_head: bool, t_start: Instant) {
        let subpath = &full_path["/widgets/".len()..];
        if subpath.is_empty() {
            self.respond_json(request, StatusCode(404), &ApiResponse::<()>::err("Widget file not found"), t_start);
            return;
        }

        let subpath_lower = subpath.to_ascii_lowercase();
        if subpath.contains("..")
            || subpath.starts_with('/')
            || subpath.starts_with('\\')
            || subpath.contains('\0')
            || subpath_lower.contains("%2e")
            || subpath_lower.contains("%2f")
            || subpath_lower.contains("%5c")
        {
            self.respond_json(request, StatusCode(400), &ApiResponse::<()>::err("Invalid path traversal"), t_start);
            return;
        }

        let mime = if subpath.ends_with(".js") {
            "application/javascript; charset=utf-8"
        } else if subpath.ends_with(".json") {
            "application/json; charset=utf-8"
        } else if subpath.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if subpath.ends_with(".html") {
            "text/html; charset=utf-8"
        } else {
            "application/octet-stream"
        };

        let file_path = self.widgets_dir.join(subpath);
        if let Ok(bytes) = std::fs::read(&file_path) {
            if !bytes.is_empty() {
                self.respond_static_plain_slice(request, &bytes, mime, is_head);
                return;
            }
        }

        self.respond_json(request, StatusCode(404), &ApiResponse::<()>::err("Widget file not found"), t_start);
    }

    /// Reads and serves a static file from `assets_dir` on disk.
    ///
    /// Reads `self.assets_dir.join(file_name)` and responds with `200 OK` or `404 Not Found`.
    fn serve_asset_file(&self, request: Request, file_name: &str, content_type: &str, is_head: bool, t_start: Instant) {
        let path = self.assets_dir.join(file_name);
        if let Ok(bytes) = std::fs::read(&path) {
            self.respond_static_plain_slice(request, &bytes, content_type, is_head);
        } else {
            self.respond_json(request, StatusCode(404), &ApiResponse::<()>::err("Asset file not found"), t_start);
        }
    }

    /// Serves static bytes with strict zero-cache policy headers.
    ///
    /// Sends HTTP 200 response with `Content-Type` and `Cache-Control: no-cache`.
    ///
    /// Core static asset delivery helper. For HEAD requests, body bytes are omitted.
    fn respond_static_plain_slice(&self, request: Request, content: &[u8], content_type: &str, is_head: bool) {
        let len = content.len();
        let body = if is_head { Vec::new() } else { content.to_vec() };
        let res = Response::new(
            StatusCode(200),
            vec![
                Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()).unwrap(),
                Header::from_bytes(&b"Cache-Control"[..], &b"no-cache"[..]).unwrap(),
            ],
            Cursor::new(body),
            Some(len),
            None,
        );
        if let Err(e) = request.respond(res) {
            eprintln!("[HTTP WARN] Failed to send static response: {}", e);
        }
    }

    /// Serializes a struct into a JSON HTTP response and returns socket write time in milliseconds.
    ///
    /// Serializes `data` to JSON, attaches `Cache-Control: no-store` and `X-Proc-Us` (handler time
    /// before socket write in microseconds), and sends the response. Shared by all REST API endpoints
    /// so the browser can compare client round-trip time against server processing time.
    fn respond_json<T: serde::Serialize>(&self, request: Request, status: StatusCode, data: &T, t_start: Instant) -> u128 {
        let json_str = serde_json::to_string(data).unwrap_or_else(|_| "{\"success\":false,\"error\":\"JSON serialization error\"}".into());
        let proc_us = t_start.elapsed().as_micros().to_string();
        let res = Response::new(
            status,
            vec![
                Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap(),
                Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap(),
                Header::from_bytes(&b"X-Proc-Us"[..], proc_us.as_bytes()).unwrap(),
            ],
            Cursor::new(json_str.into_bytes()),
            None,
            None,
        );
        let resp_start = Instant::now();
        if let Err(e) = request.respond(res) {
            eprintln!("[HTTP WARN] Failed to send JSON response ({}ms): {}", resp_start.elapsed().as_millis(), e);
        }
        resp_start.elapsed().as_millis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    /// Sends a raw HTTP/1.1 request to `127.0.0.1:port` and returns the full response string.
    fn send_raw_http(port: u16, raw_req: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw_req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// Sends a JSON POST request to `path` on `127.0.0.1:port` and returns the full response string.
    fn post_json_http(port: u16, path: &str, body: &str) -> String {
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            path,
            body.len(),
            body
        );
        send_raw_http(port, &req)
    }

    #[test]
    fn test_normalize_port_name() {
        assert_eq!(normalize_port_name("a"), Some("A".into()));
        assert_eq!(normalize_port_name("outB"), Some("B".into()));
        assert_eq!(normalize_port_name("PortC"), Some("C".into()));
        assert_eq!(normalize_port_name("D"), Some("D".into()));
        assert_eq!(normalize_port_name("1"), Some("1".into()));
        assert_eq!(normalize_port_name("in2"), Some("2".into()));
        assert_eq!(normalize_port_name("PORT3"), Some("3".into()));
        assert_eq!(normalize_port_name("4"), Some("4".into()));
        assert_eq!(normalize_port_name("5"), None);
        assert_eq!(normalize_port_name("outE"), None);
    }

    #[test]
    fn test_resolve_inferred_commands() {
        // 1. Inferred RunForever from integer speed
        let payload1: PortCommandPayload = serde_json::from_str(r#"{"speed": 500}"#).unwrap();
        assert_eq!(
            payload1.resolve(1050).unwrap(),
            ResolvedPortCommand::RunForever { speed: 500 }
        );

        // 2. Inferred RunToRelPos from degrees
        let payload2: PortCommandPayload = serde_json::from_str(r#"{"degrees": 180, "speed": 400}"#).unwrap();
        assert_eq!(
            payload2.resolve(1050).unwrap(),
            ResolvedPortCommand::RunToRelPos {
                speed: 400,
                position_sp: 180,
                stop_action: "brake".into()
            }
        );

        // 3. Inferred Stop from speed 0
        let payload3: PortCommandPayload = serde_json::from_str(r#"{"speed": 0}"#).unwrap();
        assert_eq!(
            payload3.resolve(1050).unwrap(),
            ResolvedPortCommand::Stop { stop_action: "brake".into() }
        );

        // 4. Inferred SetMode for sensors
        let payload4: PortCommandPayload = serde_json::from_str(r#"{"mode": "COL-COLOR"}"#).unwrap();
        assert_eq!(
            payload4.resolve(1050).unwrap(),
            ResolvedPortCommand::SetMode { mode: "COL-COLOR".into() }
        );
    }

    #[test]
    fn test_web_assets_on_disk_valid_plain() {
        let html = std::fs::read_to_string("web_assets/index.html").unwrap();
        assert!(html.contains("<!DOCTYPE html>") || html.contains("<html"));

        let css = std::fs::read_to_string("web_assets/style.css").unwrap();
        assert!(css.contains("body") || css.contains("margin"));

        let js = std::fs::read_to_string("web_assets/app.js").unwrap();
        assert!(js.contains("function") || js.contains("const") || js.contains("let") || js.contains("class"));
    }

    #[test]
    fn test_http_routes_serve_plain_assets_and_headers() {
        let controller = MotorController::new(true, 50);
        let router = Arc::new(Router::new(controller));

        let server = tiny_http::Server::http("127.0.0.1:0").expect("Failed to bind ephemeral test server");
        let port = server.server_addr().to_ip().unwrap().port();

        let router_clone = router.clone();
        let thread_handle = std::thread::spawn(move || {
            for _ in 0..16 {
                if let Ok(req) = server.recv() {
                    router_clone.handle_request(req);
                }
            }
        });

        // 1-4 & GET /design, GET /run: static assets with Content-Type and Cache-Control: no-cache
        for (verb, path, expected_mime) in [
            ("GET", "/", "text/html; charset=utf-8"),
            ("HEAD", "/", "text/html; charset=utf-8"),
            ("GET", "/style.css", "text/css; charset=utf-8"),
            ("GET", "/app.js", "application/javascript; charset=utf-8"),
            ("GET", "/design", "text/html; charset=utf-8"),
            ("GET", "/run", "text/html; charset=utf-8"),
        ] {
            let req = format!("{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", verb, path);
            let resp_str = send_raw_http(port, &req);
            assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
            assert!(resp_str.contains(&format!("Content-Type: {}", expected_mime)));
            assert!(!resp_str.contains("Content-Encoding: gzip"));
            assert!(resp_str.contains("Cache-Control: no-cache"));
        }

        // 5-6. GET and HEAD /favicon.ico -> 204 No Content
        for verb in ["GET", "HEAD"] {
            let req = format!("{} /favicon.ico HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", verb);
            let resp_str = send_raw_http(port, &req);
            assert!(resp_str.starts_with("HTTP/1.1 204 No Content"));
        }

        // 7. GET /api/status (Cache-Control: no-store)
        let resp_str = send_raw_http(port, "GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("Cache-Control: no-store"));
        assert!(resp_str.contains("Content-Type: application/json"));
        assert!(resp_str.contains("X-Proc-Us:"));

        // 8. POST /api/rescan
        let resp_str = post_json_http(port, "/api/rescan", "");
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("Content-Type: application/json"));
        assert!(resp_str.contains("\"success\":true"));

        // 9. POST /api/port/outA
        let resp_str = post_json_http(port, "/api/port/outA", r#"{"speed": 500}"#);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("X-Proc-Us:"));
        assert!(resp_str.contains("\"success\":true"));

        // 10. POST /api/port/2 (Change sensor mode)
        let resp_str = post_json_http(port, "/api/port/2", r#"{"mode": "COL-REFLECT"}"#);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("\"success\":true"));

        // 11. POST /api/estop
        let resp_str = post_json_http(port, "/api/estop", "");
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("\"success\":true"));
        assert!(resp_str.contains("All motors stopped"));

        // 12. POST /api/batch
        let resp_str = post_json_http(port, "/api/batch", r#"{"heartbeat_ms": 2000, "commands": [{"port": "A", "speed": 200}]}"#);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("\"success\":true"));

        // 13. Cross-origin POST with port 80 in Host omitted in Origin
        let resp_str = send_raw_http(
            port,
            "POST /api/estop HTTP/1.1\r\nHost: localhost:80\r\nOrigin: http://localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));

        // 14. Genuine cross-origin POST rejected with 403 Forbidden
        let resp_str = send_raw_http(
            port,
            "POST /api/estop HTTP/1.1\r\nHost: localhost\r\nOrigin: http://attacker.com\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp_str.starts_with("HTTP/1.1 403 Forbidden"));

        thread_handle.join().unwrap();
    }

    #[test]
    fn test_strip_default_port() {
        assert_eq!(strip_default_port("localhost:80"), "localhost");
        assert_eq!(strip_default_port("localhost"), "localhost");
        assert_eq!(strip_default_port("ev3dev.local:80"), "ev3dev.local");
        assert_eq!(strip_default_port("ev3dev.local:443"), "ev3dev.local");
        assert_eq!(strip_default_port("localhost:8080"), "localhost:8080");
        assert_eq!(strip_default_port("localhost:1080"), "localhost:1080");
        assert_eq!(strip_default_port("[::1]:80"), "[::1]");
    }

    #[test]
    fn test_widget_static_routes_headers_and_security() {
        let controller = MotorController::new(true, 50);
        let router = Arc::new(Router::new(controller));

        let server = tiny_http::Server::http("127.0.0.1:0").expect("Failed to bind test server");
        let port = server.server_addr().to_ip().unwrap().port();

        let router_clone = router.clone();
        let thread_handle = std::thread::spawn(move || {
            for _ in 0..7 {
                if let Ok(req) = server.recv() {
                    router_clone.handle_request(req);
                }
            }
        });

        // 1. GET /api/widgets
        let resp_str = send_raw_http(port, "GET /api/widgets HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_str.contains("Content-Type: application/json"));
        assert!(resp_str.contains("\"joystick\""));
        assert!(resp_str.contains("\"slider\""));

        // 2-3. GET and HEAD /widgets/joystick.js
        for verb in ["GET", "HEAD"] {
            let req = format!("{} /widgets/joystick.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", verb);
            let resp_str = send_raw_http(port, &req);
            assert!(resp_str.starts_with("HTTP/1.1 200 OK"));
            assert!(resp_str.contains("Content-Type: application/javascript; charset=utf-8"));
            assert!(resp_str.contains("Cache-Control: no-cache"));
        }

        // 4 & 6. Path traversal attempts (raw and URL-encoded)
        for bad_path in ["/widgets/../../etc/passwd", "/widgets/%2e%2e/passwd"] {
            let req = format!("GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", bad_path);
            let resp_str = send_raw_http(port, &req);
            assert!(resp_str.starts_with("HTTP/1.1 400 Bad Request"));
            assert!(resp_str.contains("Invalid path traversal"));
        }

        // 5 & 7. Non-existent widget file and empty subpath -> 404 Not Found
        for missing_path in ["/widgets/missing_file.js", "/widgets/"] {
            let req = format!("GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", missing_path);
            let resp_str = send_raw_http(port, &req);
            assert!(resp_str.starts_with("HTTP/1.1 404 Not Found"));
        }

        thread_handle.join().unwrap();
    }
}
