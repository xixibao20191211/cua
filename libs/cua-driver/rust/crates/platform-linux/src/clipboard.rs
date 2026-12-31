// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use clipboard_rs::{common::RustImage, Clipboard, ClipboardContext, ContentFormat};
use cua_driver_core::clipboard::ClipboardBackend;

const WL_CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(1500);
const WL_POLL_INTERVAL: Duration = Duration::from_millis(5);
const PROC_READ_CAP: u64 = 64 * 1024;

const SESSION_COMMS: &[&str] = &[
    "gnome-shell",
    "kwin_wayland",
    "sway",
    "Hyprland",
    "hyprland",
    "niri",
    "labwc",
    "xdg-desktop-portal",
    "Xwayland",
];

const PREFERRED_TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClipboardEnv {
    xdg_runtime_dir: Option<String>,
    wayland_display: Option<String>,
    display: Option<String>,
    xauthority: Option<String>,
}

impl ClipboardEnv {
    fn wayland_socket_path(&self) -> Option<PathBuf> {
        let wayland_display = self.wayland_display.as_deref().map(OsStr::new);
        let xdg_runtime_dir = self.xdg_runtime_dir.as_deref().map(OsStr::new);
        let path =
            crate::wayland_display::resolve_socket_path(false, wayland_display, xdg_runtime_dir)
                .ok()?;
        is_unix_socket(&path).then_some(path)
    }

    /// True only when the Wayland compositor advertises a headless clipboard
    /// protocol (`ext-data-control-v1` or `wlr-data-control-unstable-v1`).
    /// Compositors without `data-control` (such as GNOME Shell / Mutter) block
    /// `wl-copy`/`wl-paste` waiting for keyboard focus on a popup surface and
    /// bridge the session clipboard through Xwayland instead.
    fn has_wayland_data_control(&self) -> bool {
        self.wayland_socket_path()
            .is_some_and(|socket| wayland_supports_data_control(&socket))
    }
}

struct DataControlProbe {
    supported: bool,
}

impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()>
    for DataControlProbe
{
    fn event(
        state: &mut Self,
        _proxy: &wayland_client::protocol::wl_registry::WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global { interface, .. } = event {
            if matches!(
                interface.as_str(),
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1"
            ) {
                state.supported = true;
            }
        }
    }
}

fn wayland_supports_data_control(socket_path: &Path) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(socket_path)
    {
        return cached;
    }
    let path_owned = socket_path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = (|| -> Option<bool> {
            let stream = UnixStream::connect(&path_owned).ok()?;
            let conn = wayland_client::Connection::from_socket(stream).ok()?;
            let mut queue = conn.new_event_queue();
            conn.display().get_registry(&queue.handle(), ());
            let mut probe = DataControlProbe { supported: false };
            queue.roundtrip(&mut probe).ok()?;
            Some(probe.supported)
        })()
        .unwrap_or(false);
        let _ = tx.send(res);
    });
    let supported = rx
        .recv_timeout(Duration::from_millis(250))
        .unwrap_or(false);
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(socket_path.to_path_buf(), supported);
    supported
}

#[derive(Debug, PartialEq, Eq)]
enum WlOutcome<T> {
    Ok(T),
    Empty,
    Unsupported,
    Err(String),
}

pub struct LinuxClipboard {
    context: Mutex<Option<ClipboardContext>>,
}

impl Default for LinuxClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self {
            context: Mutex::new(None),
        }
    }

    fn with_x11_context<T>(
        &self,
        env: &ClipboardEnv,
        op: impl FnOnce(&mut ClipboardContext) -> Result<T, String>,
    ) -> Result<T, String> {
        export_missing_x11_env(env);
        let mut guard = self
            .context
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())?;
        if guard.is_none() {
            let ctx = ClipboardContext::new().map_err(|error| error.to_string())?;
            *guard = Some(ctx);
        }
        let result = op(guard.as_mut().expect("initialized clipboard context"));
        if result.is_err() {
            // Never poison future operations with a stale or disconnected X11 context.
            *guard = None;
        }
        result
    }
}

fn non_empty_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

fn current_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

fn is_unix_socket(path: &Path) -> bool {
    std::fs::metadata(path)
        .ok()
        .is_some_and(|meta| meta.file_type().is_socket())
}

fn read_proc_capped(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(PROC_READ_CAP).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn is_x_display_token(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix(':') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    rest.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn parse_xserver_cmdline(cmdline: &[u8]) -> (Option<String>, Option<String>) {
    let args: Vec<&str> = cmdline
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .filter_map(|part| std::str::from_utf8(part).ok())
        .collect();
    let mut display = None;
    let mut xauth = None;
    let mut idx = 1;
    while idx < args.len() {
        let arg = args[idx];
        if arg == "-auth" {
            if let Some(&next) = args.get(idx + 1) {
                if !next.is_empty() {
                    xauth = Some(next.to_owned());
                }
                idx += 2;
                continue;
            }
        } else if display.is_none() && is_x_display_token(arg) {
            display = Some(arg.to_owned());
        }
        idx += 1;
    }
    (display, xauth)
}

fn x11_socket_path(display: &str) -> Option<PathBuf> {
    let trimmed = display.strip_prefix("unix").unwrap_or(display);
    let rest = trimmed.strip_prefix(':')?;
    let number = rest.split('.').next()?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(PathBuf::from(format!("/tmp/.X11-unix/X{number}")))
}

fn extract_env_vars(environ: &[u8]) -> ClipboardEnv {
    let mut out = ClipboardEnv::default();
    for entry in environ.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = &entry[..eq];
        let Ok(val) = std::str::from_utf8(&entry[eq + 1..]) else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        match key {
            b"XDG_RUNTIME_DIR" if out.xdg_runtime_dir.is_none() => {
                out.xdg_runtime_dir = Some(val.to_owned());
            }
            b"WAYLAND_DISPLAY" if out.wayland_display.is_none() => {
                out.wayland_display = Some(val.to_owned());
            }
            b"DISPLAY" if out.display.is_none() => {
                out.display = Some(val.to_owned());
            }
            b"XAUTHORITY" if out.xauthority.is_none() => {
                out.xauthority = Some(val.to_owned());
            }
            _ => {}
        }
    }
    out
}

fn discover_wayland_socket_in_dir(runtime_dir: &Path) -> Option<String> {
    let preferred = runtime_dir.join("wayland-0");
    if is_unix_socket(&preferred) {
        return Some("wayland-0".to_owned());
    }
    let mut candidates: Vec<(u32, String)> = std::fs::read_dir(runtime_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_socket() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            let suffix = name.strip_prefix("wayland-")?;
            let index = suffix.parse::<u32>().ok()?;
            Some((index, name))
        })
        .collect();
    candidates.sort_by_key(|(index, _)| *index);
    candidates.into_iter().next().map(|(_, name)| name)
}

fn discover_clipboard_env() -> ClipboardEnv {
    let mut env = ClipboardEnv {
        xdg_runtime_dir: non_empty_var("XDG_RUNTIME_DIR"),
        wayland_display: non_empty_var("WAYLAND_DISPLAY"),
        display: non_empty_var("DISPLAY"),
        xauthority: non_empty_var("XAUTHORITY"),
    };
    let uid = current_uid();
    if env.xdg_runtime_dir.is_none() {
        if let Some(uid) = uid {
            let candidate = PathBuf::from(format!("/run/user/{uid}"));
            if std::fs::metadata(&candidate)
                .ok()
                .is_some_and(|meta| meta.is_dir() && meta.uid() == uid)
            {
                env.xdg_runtime_dir = Some(candidate.to_string_lossy().into_owned());
            }
        }
    }

    if env.wayland_display.is_none() || env.display.is_none() || env.xauthority.is_none() {
        if let Ok(proc_dir) = std::fs::read_dir("/proc") {
            for entry in proc_dir.flatten() {
                let pid_dir = entry.path();
                let Ok(comm_raw) = std::fs::read_to_string(pid_dir.join("comm")) else {
                    continue;
                };
                let comm = comm_raw.trim();
                let proc_uid = std::fs::metadata(&pid_dir).ok().map(|meta| meta.uid());

                if matches!(comm, "Xwayland" | "Xorg" | "X")
                    && (comm != "Xwayland" || proc_uid == uid)
                {
                    if let Some(cmdline) = read_proc_capped(&pid_dir.join("cmdline")) {
                        let (disp, auth) = parse_xserver_cmdline(&cmdline);
                        if env.display.is_none() {
                            if let Some(d) = disp {
                                if x11_socket_path(&d).is_some_and(|sock| sock.exists()) {
                                    env.display = Some(d);
                                }
                            }
                        }
                        if env.xauthority.is_none() {
                            if let Some(a) = auth {
                                if Path::new(&a).is_file() {
                                    env.xauthority = Some(a);
                                }
                            }
                        }
                    }
                }

                if proc_uid == uid && SESSION_COMMS.contains(&comm) {
                    if let Some(raw_env) = read_proc_capped(&pid_dir.join("environ")) {
                        let found = extract_env_vars(&raw_env);
                        if env.xdg_runtime_dir.is_none() {
                            if let Some(dir) = found.xdg_runtime_dir {
                                if Path::new(&dir).is_dir() {
                                    env.xdg_runtime_dir = Some(dir);
                                }
                            }
                        }
                        if env.wayland_display.is_none() {
                            env.wayland_display = found.wayland_display;
                        }
                        if env.display.is_none() {
                            if let Some(d) = found.display {
                                if x11_socket_path(&d).is_some_and(|sock| sock.exists()) {
                                    env.display = Some(d);
                                }
                            }
                        }
                        if env.xauthority.is_none() {
                            if let Some(a) = found.xauthority {
                                if Path::new(&a).is_file() {
                                    env.xauthority = Some(a);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if env.wayland_display.is_none() {
        if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
            env.wayland_display = discover_wayland_socket_in_dir(Path::new(runtime_dir));
        }
    }

    if env.display.is_none() && Path::new("/tmp/.X11-unix/X0").exists() {
        env.display = Some(":0".to_owned());
    }

    if env.xauthority.is_none() {
        if let Some(runtime_dir) = env.xdg_runtime_dir.as_deref() {
            env.xauthority = discover_runtime_xauthority(Path::new(runtime_dir), uid);
        }
    }

    if env.xauthority.is_none() {
        if let Some(home) = non_empty_var("HOME") {
            let fallback = Path::new(&home).join(".Xauthority");
            if fallback.is_file() {
                env.xauthority = Some(fallback.to_string_lossy().into_owned());
            }
        }
    }

    env
}

fn discover_runtime_xauthority(runtime_dir: &Path, uid: Option<u32>) -> Option<String> {
    let entries = std::fs::read_dir(runtime_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with(".mutter-Xwaylandauth.") || name_str.starts_with("xauth_")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || uid.is_some_and(|u| meta.uid() != u) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(prev, _)| mtime >= *prev) {
            best = Some((mtime, entry.path()));
        }
    }
    best.map(|(_, path)| path.to_string_lossy().into_owned())
}

fn export_missing_x11_env(env: &ClipboardEnv) {
    let Ok(_guard) = ENV_LOCK.lock() else {
        return;
    };
    if non_empty_var("XDG_RUNTIME_DIR").is_none() {
        if let Some(dir) = &env.xdg_runtime_dir {
            std::env::set_var("XDG_RUNTIME_DIR", dir);
        }
    }
    if non_empty_var("DISPLAY").is_none() {
        if let Some(display) = &env.display {
            std::env::set_var("DISPLAY", display);
        }
    }
    if non_empty_var("XAUTHORITY").is_none() {
        if let Some(xauth) = &env.xauthority {
            std::env::set_var("XAUTHORITY", xauth);
        }
    }
}

fn apply_wayland_env(cmd: &mut Command, env: &ClipboardEnv) {
    if let Some(dir) = &env.xdg_runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    if let Some(wayland) = &env.wayland_display {
        cmd.env("WAYLAND_DISPLAY", wayland);
    }
}

fn kill_process_group(child: &mut Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 1 {
            // SAFETY: `cmd.process_group(0)` placed `child` as leader of `pgid`;
            // negative pid sends SIGKILL to the entire isolated process group.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_bounded(
    child: &mut Child,
    timeout: Duration,
) -> Result<Option<std::process::ExitStatus>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_group(child);
                    return Ok(None);
                }
                std::thread::sleep(WL_POLL_INTERVAL);
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Write bytes to the Wayland clipboard using `wl-copy` with completely
/// detached `stdout`/`stderr` (`Stdio::null()`) and its own process group.
///
/// `wl-copy` forks a resident background process to serve Wayland selection
/// requests until another client takes ownership; detaching stdout/stderr
/// ensures neither `cua-driver`'s MCP stdio transport nor a pipe wait can hang
/// on the background selection owner, and keeps `cua-driver` off the Xwayland
/// clipboard bridge so concurrent `wl-copy` invocations never contend.
fn wl_copy_with(
    program: &str,
    mime: &str,
    payload: &[u8],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<()> {
    let mut cmd = Command::new(program);
    cmd.args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    apply_wayland_env(&mut cmd, env);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return WlOutcome::Unsupported;
        }
        Err(error) => return WlOutcome::Err(format!("failed to spawn wl-copy: {error}")),
    };

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(payload) {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return WlOutcome::Err(format!("failed writing to wl-copy stdin: {error}"));
            }
        }
        // Drop stdin immediately so wl-copy sees EOF, binds selection, forks, and exits.
    }

    match wait_bounded(&mut child, timeout) {
        Ok(Some(status)) if status.success() => WlOutcome::Ok(()),
        Ok(Some(_)) => WlOutcome::Unsupported,
        Ok(None) => WlOutcome::Err("wl-copy timed out waiting for Wayland selection".to_owned()),
        Err(error) => WlOutcome::Err(error),
    }
}

fn classify_wl_paste_failure(stderr: &str) -> WlOutcome<Vec<u8>> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("clipboard is empty")
    {
        return WlOutcome::Empty;
    }
    if lower.contains("not support")
        || lower.contains("data-control")
        || lower.contains("data_control")
        || lower.contains("failed to connect to a wayland server")
    {
        return WlOutcome::Unsupported;
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        WlOutcome::Unsupported
    } else {
        WlOutcome::Err(trimmed.to_owned())
    }
}

fn wl_paste_with(
    program: &str,
    args: &[&str],
    env: &ClipboardEnv,
    timeout: Duration,
) -> WlOutcome<Vec<u8>> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    apply_wayland_env(&mut cmd, env);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return WlOutcome::Unsupported;
        }
        Err(error) => return WlOutcome::Err(format!("failed to spawn wl-paste: {error}")),
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });

    let waited = wait_bounded(&mut child, timeout);
    match waited {
        Ok(Some(status)) => {
            let stdout = out_reader.join().unwrap_or_default();
            let stderr = err_reader.join().unwrap_or_default();
            if status.success() {
                WlOutcome::Ok(stdout)
            } else {
                classify_wl_paste_failure(&stderr)
            }
        }
        Ok(None) => WlOutcome::Err("wl-paste timed out reading Wayland selection".to_owned()),
        Err(error) => WlOutcome::Err(error),
    }
}

fn deduplicate_formats(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut formats = Vec::new();
    for line in raw.lines() {
        let item = line.trim();
        if !item.is_empty() && seen.insert(item.to_owned()) {
            formats.push(item.to_owned());
        }
    }
    formats
}

fn select_text_mime(formats: &[String]) -> Option<&str> {
    for &preferred in PREFERRED_TEXT_MIMES {
        if let Some(found) = formats.iter().find(|item| item.as_str() == preferred) {
            return Some(found.as_str());
        }
    }
    formats
        .iter()
        .find(|item| item.starts_with("text/plain"))
        .map(String::as_str)
}

fn wl_available_formats(env: &ClipboardEnv) -> WlOutcome<Vec<String>> {
    match wl_paste_with("wl-paste", &["--list-types"], env, WL_CLIPBOARD_TIMEOUT) {
        WlOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            WlOutcome::Ok(deduplicate_formats(&text))
        }
        WlOutcome::Empty => WlOutcome::Ok(Vec::new()),
        WlOutcome::Unsupported => WlOutcome::Unsupported,
        WlOutcome::Err(err) => WlOutcome::Err(err),
    }
}

fn absolute_existing_file(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("clipboard file paths must be absolute".into());
    }
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !canonical.is_file() {
        return Err("clipboard path must identify an existing file".into());
    }
    Ok(canonical.to_string_lossy().into_owned())
}

fn encode_image_as_png(path: &str) -> Result<Vec<u8>, String> {
    let decoded = image::open(path).map_err(|error| error.to_string())?;
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png)
}

impl ClipboardBackend for LinuxClipboard {
    fn available_formats(&self) -> Result<Vec<String>, String> {
        let env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_available_formats(&env) {
                WlOutcome::Ok(formats) => return Ok(formats),
                WlOutcome::Empty => return Ok(Vec::new()),
                WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                WlOutcome::Err(_) | WlOutcome::Unsupported => {}
            }
        }
        self.with_x11_context(&env, |ctx| {
            ctx.available_formats().map_err(|e| e.to_string())
        })
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        let env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_available_formats(&env) {
                WlOutcome::Ok(formats) => {
                    let Some(mime) = select_text_mime(&formats) else {
                        return Ok(None);
                    };
                    match wl_paste_with(
                        "wl-paste",
                        &["--no-newline", "--type", mime],
                        &env,
                        WL_CLIPBOARD_TIMEOUT,
                    ) {
                        WlOutcome::Ok(bytes) => {
                            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                        }
                        WlOutcome::Empty => return Ok(None),
                        WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                        WlOutcome::Err(_) | WlOutcome::Unsupported => {}
                    }
                }
                WlOutcome::Empty => return Ok(None),
                WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                WlOutcome::Err(_) | WlOutcome::Unsupported => {}
            }
        }
        self.with_x11_context(&env, |ctx| {
            if ctx.has(ContentFormat::Text) {
                ctx.get_text().map(Some).map_err(|e| e.to_string())
            } else {
                Ok(None)
            }
        })
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        let env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            match wl_copy_with(
                "wl-copy",
                "text/plain;charset=utf-8",
                text.as_bytes(),
                &env,
                WL_CLIPBOARD_TIMEOUT,
            ) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                WlOutcome::Err(_) | WlOutcome::Unsupported => {}
            }
        }
        self.with_x11_context(&env, |ctx| ctx.set_text(text).map_err(|e| e.to_string()))
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            let png = encode_image_as_png(&path)?;
            match wl_copy_with("wl-copy", "image/png", &png, &env, WL_CLIPBOARD_TIMEOUT) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                WlOutcome::Err(_) | WlOutcome::Unsupported => {}
            }
        }
        let image = clipboard_rs::RustImageData::from_path(&path).map_err(|e| e.to_string())?;
        self.with_x11_context(&env, |ctx| ctx.set_image(image).map_err(|e| e.to_string()))
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let env = discover_clipboard_env();
        if env.has_wayland_data_control() {
            let uri = url::Url::from_file_path(&path)
                .map_err(|()| "failed to format clipboard file URL".to_owned())?;
            let payload = format!("{uri}\r\n");
            match wl_copy_with(
                "wl-copy",
                "text/uri-list",
                payload.as_bytes(),
                &env,
                WL_CLIPBOARD_TIMEOUT,
            ) {
                WlOutcome::Ok(()) | WlOutcome::Empty => return Ok(()),
                WlOutcome::Err(error) if env.display.is_none() => return Err(error),
                WlOutcome::Err(_) | WlOutcome::Unsupported => {}
            }
        }
        self.with_x11_context(&env, |ctx| {
            ctx.set_files(vec![path]).map_err(|e| e.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    #[test]
    fn construction_does_not_start_native_clipboard() {
        let backend = LinuxClipboard::new();
        assert!(backend.context.lock().unwrap().is_none());
    }

    #[test]
    fn rejects_relative_local_paths_before_clipboard_access() {
        let backend = LinuxClipboard::new();
        assert!(backend
            .write_file_url("relative.txt")
            .unwrap_err()
            .contains("absolute"));
        assert!(backend
            .write_image("relative.png")
            .unwrap_err()
            .contains("absolute"));
    }

    #[test]
    fn parses_xwayland_and_xorg_display_and_xauthority_from_cmdline() {
        let xwayland =
            b"/usr/bin/Xwayland\0:0\0-rootless\0-noreset\0-auth\0/run/user/1000/.mutter-Xwaylandauth.XYZ\0";
        assert_eq!(
            parse_xserver_cmdline(xwayland),
            (
                Some(":0".to_owned()),
                Some("/run/user/1000/.mutter-Xwaylandauth.XYZ".to_owned()),
            )
        );

        let xorg = b"/usr/lib/xorg/Xorg\0vt2\0-displayfd\x003\0-auth\0/var/run/xauth/A:1\0:1.0\0";
        assert_eq!(
            parse_xserver_cmdline(xorg),
            (
                Some(":1.0".to_owned()),
                Some("/var/run/xauth/A:1".to_owned()),
            )
        );

        assert_eq!(
            x11_socket_path(":0"),
            Some(PathBuf::from("/tmp/.X11-unix/X0"))
        );
        assert_eq!(
            x11_socket_path(":12.0"),
            Some(PathBuf::from("/tmp/.X11-unix/X12"))
        );
        assert_eq!(x11_socket_path("invalid"), None);
    }

    #[test]
    fn extracts_session_display_vars_from_proc_environ() {
        let raw = b"PATH=/usr/bin\0XDG_RUNTIME_DIR=/run/user/1000\0WAYLAND_DISPLAY=wayland-0\0DISPLAY=:0\0XAUTHORITY=/run/user/1000/.mutter-Xwaylandauth.1\0";
        let env = extract_env_vars(raw);
        assert_eq!(env.xdg_runtime_dir.as_deref(), Some("/run/user/1000"));
        assert_eq!(env.wayland_display.as_deref(), Some("wayland-0"));
        assert_eq!(env.display.as_deref(), Some(":0"));
        assert_eq!(
            env.xauthority.as_deref(),
            Some("/run/user/1000/.mutter-Xwaylandauth.1")
        );
    }

    #[test]
    fn discovers_preferred_wayland_socket_in_runtime_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wayland-0.lock"), b"lock").unwrap();
        assert_eq!(discover_wayland_socket_in_dir(dir.path()), None);

        let _sock2 = UnixListener::bind(dir.path().join("wayland-2")).unwrap();
        assert_eq!(
            discover_wayland_socket_in_dir(dir.path()).as_deref(),
            Some("wayland-2")
        );

        let _sock0 = UnixListener::bind(dir.path().join("wayland-0")).unwrap();
        assert_eq!(
            discover_wayland_socket_in_dir(dir.path()).as_deref(),
            Some("wayland-0")
        );
    }

    #[test]
    fn selects_preferred_text_mime_and_deduplicates_formats() {
        let raw =
            "UTF8_STRING\nSTRING\ntext/plain;charset=utf-8\ntext/plain\ntext/plain;charset=utf-8\n";
        let formats = deduplicate_formats(raw);
        assert_eq!(
            formats,
            vec![
                "UTF8_STRING",
                "STRING",
                "text/plain;charset=utf-8",
                "text/plain"
            ]
        );
        assert_eq!(select_text_mime(&formats), Some("text/plain;charset=utf-8"));
        assert_eq!(select_text_mime(&["image/png".to_owned()]), None);
    }

    #[test]
    fn detached_wl_copy_returns_immediately_when_resident_daemon_forks() {
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let script = dir.path().join("fake-wl-copy.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat > \"{}\"\n# Simulate wl-copy resident selection owner keeping inherited FDs open\n(sleep 5) &\nexit 0\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = Instant::now();
        let outcome = wl_copy_with(
            script.to_str().unwrap(),
            "text/plain;charset=utf-8",
            "Hello 剪贴板".as_bytes(),
            &ClipboardEnv::default(),
            Duration::from_secs(1),
        );
        assert_eq!(outcome, WlOutcome::Ok(()));
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "detached wl-copy waited on background child: {:?}",
            start.elapsed()
        );
        assert_eq!(std::fs::read_to_string(&captured).unwrap(), "Hello 剪贴板");
    }

    #[test]
    fn stalled_wl_paste_times_out_and_classifies_empty_or_unsupported() {
        assert_eq!(
            classify_wl_paste_failure("Nothing is copied\n"),
            WlOutcome::Empty
        );
        assert_eq!(
            classify_wl_paste_failure("Compositor does not support wlr-data-control\n"),
            WlOutcome::Unsupported
        );

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stalled-wl-paste.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = Instant::now();
        let outcome = wl_paste_with(
            script.to_str().unwrap(),
            &["--list-types"],
            &ClipboardEnv::default(),
            Duration::from_millis(120),
        );
        assert!(matches!(outcome, WlOutcome::Err(msg) if msg.contains("timed out")));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn discovers_mutter_runtime_xauthority_and_bounds_data_control_probe() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join(".mutter-Xwaylandauth.ABC123");
        std::fs::write(&auth, b"cookie").unwrap();
        let found = discover_runtime_xauthority(dir.path(), current_uid());
        assert_eq!(found.as_deref(), auth.to_str());

        let sock_path = dir.path().join("wayland-inert");
        let _listener = UnixListener::bind(&sock_path).unwrap();
        let start = Instant::now();
        assert!(!wayland_supports_data_control(&sock_path));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// Needs an active X11 or Wayland desktop session; CI runs it under `xvfb-run`.
    #[test]
    #[ignore = "requires an X11 or Wayland display"]
    fn native_clipboard_round_trips_text_on_x11() {
        let backend = LinuxClipboard::new();
        backend
            .write_text("cua-driver clipboard test 中文".into())
            .unwrap();
        assert_eq!(
            backend.read_text().unwrap().as_deref(),
            Some("cua-driver clipboard test 中文")
        );
        assert!(!backend.available_formats().unwrap().is_empty());
    }
}
