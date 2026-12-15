//! Private nested-compositor targets and server-owned application processes.
//! A sandbox isolates desktop interaction (own Wayland socket, D-Bus session,
//! accessibility bus and clipboard) — it is NOT a filesystem/network sandbox.
use crate::{server::data_dir, wayland::TargetSpec};
use std::{collections::{HashMap, VecDeque}, io::{BufRead, BufReader}, os::unix::process::CommandExt, path::{Path, PathBuf}, process::{Child, Command, Stdio}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}};

/// On drop unless disarmed (successful start): stops anything on the private
/// bus, stops and reaps the started daemons, removes the sandbox dir.
struct PidGuard { children: Vec<Child>, dir: PathBuf, armed: bool }
impl Drop for PidGuard {
    fn drop(&mut self) {
        if !self.armed { return; }
        let bus = self.dir.join("bus");
        stop_bus_clients(&bus);
        reap_children(std::mem::take(&mut self.children));
        LIVE_SANDBOX_BUSES.lock().unwrap_or_else(|e| e.into_inner()).retain(|b| *b != bus);
        remove_sandbox_dir(&self.dir);
    }
}

/// SIGTERM, wait up to 1 s, SIGKILL, then reap each child and deregister its
/// pid. Never signals a child already reaped, so a recycled pid is safe.
fn reap_children(mut children: Vec<Child>) {
    for c in children.iter_mut() { if still_running(c) { unsafe { libc::kill(c.id() as i32, libc::SIGTERM); } } }
    for _ in 0..20 {
        if children.iter_mut().map(still_running).filter(|r| *r).count() == 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for c in children.iter_mut() {
        if still_running(c) { let _ = c.kill(); }
        let _ = c.wait();
        deregister_sandbox_pid(c.id());
    }
}

/// try_wait reaps the pid, so it leaves the shutdown kill list at once (pid reuse).
fn still_running(c: &mut Child) -> bool {
    if matches!(c.try_wait(), Ok(None)) { return true; }
    deregister_sandbox_pid(c.id());
    false
}

fn deregister_sandbox_pid(pid: u32) {
    LIVE_SANDBOX_PIDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| *p != pid);
}

fn remove_sandbox_dir(dir: &Path) {
    unmount_fuse_under(dir);
    let _ = std::fs::remove_dir_all(dir);
}

/// Server pid of a `sandbox-<serverpid>-<n>` dir name.
fn sandbox_dir_server_pid(name: &str) -> Option<u32> {
    let (pid, n) = name.strip_prefix("sandbox-")?.split_once('-')?;
    n.parse::<u64>().ok()?;
    pid.parse().ok()
}

// Environment first: every sandbox process carries its runtime dir or bus; argv covers compositors with file caps, whose environ is unreadable.
fn sandbox_pids(dir: &Path) -> Vec<u32> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let runtime = [b"XDG_RUNTIME_DIR=".as_slice(), dir.join("runtime").as_os_str().as_bytes()].concat();
    let bus = dir.join("bus");
    let prefix = [dir.as_os_str().as_bytes(), b"/"].concat();
    let (me, uid) = (std::process::id(), unsafe { libc::getuid() });
    let Ok(dirs) = std::fs::read_dir("/proc") else { return Vec::new() };
    dirs.flatten().filter_map(|d| {
        let pid: u32 = d.file_name().to_str()?.parse().ok()?;
        if pid == me || d.metadata().ok()?.uid() != uid { return None; }
        let environ = std::fs::read(d.path().join("environ")).unwrap_or_default();
        let cmdline = std::fs::read(d.path().join("cmdline")).unwrap_or_default();
        (environ.split(|b| *b == 0).any(|e| e == runtime.as_slice()
            || e.strip_prefix(b"DBUS_SESSION_BUS_ADDRESS=").and_then(|a| std::str::from_utf8(a).ok()).is_some_and(|a| bus_address_names_socket(a, &bus)))
            || cmdline.windows(prefix.len()).any(|w| w == prefix.as_slice()))
            .then_some(pid)
    }).collect()
}

pub fn sweep_stale_sandboxes() { sweep_sandboxes_in(&data_dir().join("sandboxes")); }

fn sweep_sandboxes_in(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(sandbox_dir_server_pid) else { continue };
        let dir = e.path();
        if Path::new(&format!("/proc/{pid}")).exists() { continue; }
        let pids = sandbox_pids(&dir);
        // Nothing visible yet the bus answers: the owner lives in another pid namespace.
        if pids.is_empty() && std::os::unix::net::UnixStream::connect(dir.join("bus")).is_ok() { continue; }
        terminate_matching(|| sandbox_pids(&dir));
        remove_sandbox_dir(&dir);
    }
}

/// Pids of every live sandbox daemon (niri, bus, a11y) this process started,
/// so a forced exit (second termination signal) can kill them without
/// walking the server's maps or sleeping.
static LIVE_SANDBOX_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Socket paths of every live private sandbox bus. Processes the bus
/// D-Bus-activated are not our children; they are found by the bus address
/// in their environment (see `pids_on_buses`).
static LIVE_SANDBOX_BUSES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn register_sandbox_pid(pid: u32) {
    let mut live = LIVE_SANDBOX_PIDS.lock().unwrap_or_else(|e| e.into_inner());
    if !live.contains(&pid) { live.push(pid); }
}

fn register_sandbox_bus(bus: &Path) {
    let mut live = LIVE_SANDBOX_BUSES.lock().unwrap_or_else(|e| e.into_inner());
    if !live.iter().any(|b| b == bus) { live.push(bus.to_path_buf()); }
}

/// Set once shutdown begins: in-flight sandbox starts abort at their next
/// checkpoint (their PidGuard kills what they already spawned) and no new
/// start begins. Set by begin_sandbox_shutdown from the server's cleanup.
static SANDBOX_START_CLOSED: AtomicBool = AtomicBool::new(false);

fn sandbox_start_closed() -> bool { SANDBOX_START_CLOSED.load(Ordering::SeqCst) }

/// Begin sandbox shutdown: refuse/abort in-flight starts and SIGKILL every
/// registered sandbox daemon, including daemons of a start that has not
/// returned yet (they register at spawn time, not at start success).
/// Called from the server's shutdown cleanup (server.rs/main.rs).
pub fn begin_sandbox_shutdown() {
    SANDBOX_START_CLOSED.store(true, Ordering::SeqCst);
    kill_live_sandboxes_now();
}

/// SIGKILL every registered sandbox daemon and every process on a registered
/// sandbox bus immediately (no waiting, no cleanup).
pub fn kill_live_sandboxes_now() {
    // Find bus clients before the buses die, while they are still connected.
    let buses: Vec<PathBuf> = LIVE_SANDBOX_BUSES.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    let clients = pids_on_buses(&buses);
    for pid in LIVE_SANDBOX_PIDS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) { unsafe { libc::kill(pid as i32, libc::SIGKILL); } }
    for pid in clients { unsafe { libc::kill(pid as i32, libc::SIGKILL); } }
}

/// Decode D-Bus address value escaping (`%xx`; other bytes are literal).
fn unescape_bus_value(value: &str) -> Vec<u8> {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) { out.push(hi << 4 | lo); i += 3; continue; }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Whether a D-Bus address (`;`-separated list of `transport:k=v,…`) names
/// the unix socket `bus` exactly: path equality, never a prefix match.
fn bus_address_names_socket(address: &str, bus: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    address.split(';').filter_map(|a| a.strip_prefix("unix:"))
        .flat_map(|params| params.split(','))
        .filter_map(|kv| kv.strip_prefix("path="))
        .any(|p| unescape_bus_value(p) == bus.as_os_str().as_bytes())
}

/// Live pids (never this process) whose initial environment has a
/// `DBUS_SESSION_BUS_ADDRESS` naming one of `buses`.
fn pids_on_buses(buses: &[PathBuf]) -> Vec<u32> {
    if buses.is_empty() { return Vec::new(); }
    let me = std::process::id();
    let Ok(dirs) = std::fs::read_dir("/proc") else { return Vec::new() };
    dirs.flatten().filter_map(|d| {
        let pid: u32 = d.file_name().to_str()?.parse().ok()?;
        if pid == me { return None; }
        let environ = std::fs::read(d.path().join("environ")).ok()?;
        let addr = environ.split(|b| *b == 0).find_map(|e| e.strip_prefix(b"DBUS_SESSION_BUS_ADDRESS="))?;
        let addr = std::str::from_utf8(addr).ok()?;
        buses.iter().any(|b| bus_address_names_socket(addr, b)).then_some(pid)
    }).collect()
}

fn stop_bus_clients(bus: &Path) {
    let buses = [bus.to_path_buf()];
    terminate_matching(|| pids_on_buses(&buses));
}

// Re-scan survivors so a recycled pid is signalled only if it still matches.
fn terminate_matching(scan: impl Fn() -> Vec<u32>) {
    let pids = scan();
    if pids.is_empty() { return; }
    for pid in &pids { unsafe { libc::kill(*pid as i32, libc::SIGTERM); } }
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if scan().is_empty() { return; }
    }
    for pid in scan() { unsafe { libc::kill(pid as i32, libc::SIGKILL); } }
    for _ in 0..20 { if scan().is_empty() { break; } std::thread::sleep(std::time::Duration::from_millis(50)); }
}

type SpawnRequest = (Command, std::sync::mpsc::Sender<std::io::Result<Child>>);

// PDEATHSIG fires when the forking thread exits, and start_sandbox runs on tokio blocking threads that exit after 10 s idle.
fn spawn_tied(mut cmd: Command) -> std::io::Result<Child> {
    static SPAWNER: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<SpawnRequest>>> = std::sync::OnceLock::new();
    let parent = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 { return Err(std::io::Error::last_os_error()); }
            if libc::getppid() != parent { libc::_exit(1); }
            Ok(())
        });
    }
    let spawner = SPAWNER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SpawnRequest>();
        std::thread::Builder::new().name("sandbox-spawner".into()).spawn(move || {
            for (mut cmd, reply) in rx { let _ = reply.send(cmd.spawn()); }
        }).expect("start sandbox spawner thread");
        Mutex::new(tx)
    });
    let (reply, result) = std::sync::mpsc::channel();
    spawner.lock().unwrap_or_else(|e| e.into_inner()).send((cmd, reply)).map_err(|_| std::io::Error::other("sandbox spawner thread is gone"))?;
    result.recv().map_err(|_| std::io::Error::other("sandbox spawner thread is gone"))?
}

pub struct Sandbox {
    pub target_id: String,
    pub dir: std::path::PathBuf,
    pub compositor_pid: u32,
    pub compositor: crate::compositor::Kind,
    pub compositor_info: serde_json::Value,
    pub socket_name: String,
    pub host_window: HostWindowOutcome,
    children: Mutex<Vec<Child>>,
}

#[derive(Clone, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HostWindowOutcome {
    Headless,
    NotNiriHost,
    WindowNotFound { error: String },
    Resized { window_id: u64, host_scale: f64, host_logical: [u32; 2], scale_note: Option<String> },
    ResizeFailed { window_id: u64, error: String },
}

pub struct LogStore { pub lines: VecDeque<(u64, String, String)>, pub next_seq: u64 }
impl LogStore { fn new() -> Self { Self { lines: VecDeque::new(), next_seq: 1 } } }

pub struct AppEntry {
    pub id: String,
    pub target_id: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub wayland_debug: bool,
    pub child: Mutex<Child>,
    pub logs: Arc<Mutex<LogStore>>,
    pub started_ms: u128,
}

fn spawn_log_reader<R: std::io::Read + Send + 'static>(reader: R, stream: &str, logs: Arc<Mutex<LogStore>>) {
    let stream = stream.to_string();
    std::thread::spawn(move || {
        let mut br = BufReader::new(reader);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            // Lossy decode: one non-UTF-8 byte must neither stop capture nor
            // close the pipe (which would SIGPIPE the app).
            match read_capped_line(&mut br, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let mut store = logs.lock().unwrap();
                    let seq = store.next_seq; store.next_seq += 1;
                    store.lines.push_back((seq, stream.clone(), line.trim_end().to_string()));
                    while store.lines.len() > 10_000 { store.lines.pop_front(); }
                }
            }
        }
    });
}

const MAX_LOG_LINE: u64 = 64 * 1024;

/// One line, or the next MAX_LOG_LINE bytes of a longer one.
fn read_capped_line<R: BufRead>(br: &mut R, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    std::io::Read::take(br, MAX_LOG_LINE).read_until(b'\n', buf)
}

/// Candidate locations of the distribution's session bus config.
const SESSION_BUS_CONFIGS: &[&str] = &["/usr/share/dbus-1/session.conf", "/etc/dbus-1/session.conf"];

fn xml_escape(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") }

/// Write `<dir>/bus.conf`: the standard session config (service dirs,
/// policy, limits) plus `<dir>/services` as an extra service dir, so a
/// sandbox-local `.service` file can be activated on the private bus.
fn write_bus_config(dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let session = SESSION_BUS_CONFIGS.iter().find(|p| std::path::Path::new(p).exists())
        .ok_or_else(|| format!("no D-Bus session config found (looked in {SESSION_BUS_CONFIGS:?})"))?;
    let services = dir.join("services");
    std::fs::create_dir_all(&services).map_err(|e| format!("create sandbox service dir: {e}"))?;
    let path = dir.join("bus.conf");
    let body = format!(
        "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\"\n \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n<busconfig>\n  <include>{}</include>\n  <servicedir>{}</servicedir>\n</busconfig>\n",
        xml_escape(session), xml_escape(&services.to_string_lossy()));
    std::fs::write(&path, body).map_err(|e| format!("write sandbox bus config: {e}"))?;
    Ok(path)
}

/// True when the host session is niri: NIRI_SOCKET names an existing socket
/// in this server's own environment, so `niri msg` without overrides reaches
/// the host compositor.
fn host_niri_socket() -> Option<PathBuf> {
    let sock = std::env::var_os("NIRI_SOCKET").map(PathBuf::from)?;
    sock.exists().then_some(sock)
}

/// Window id of the sandbox compositor on the host, from `niri msg -j windows`
/// output. Matched strictly by pid: the caller must never act on a window it
/// did not spawn.
fn window_id_with_pid(windows: &serde_json::Value, pid: u32) -> Option<u64> {
    windows.as_array()?.iter().find(|w| w["pid"].as_u64() == Some(pid as u64))?.get("id")?.as_u64()
}

/// Convert the nested winit output's physical pixels to the host window's logical pixels.
fn host_window_size(windows: &serde_json::Value, workspaces: &serde_json::Value, outputs: &serde_json::Value, window_id: u64, width: u32, height: u32) -> (f64, [u32; 2], Option<String>) {
    let scale = (|| {
        let window = windows.as_array().and_then(|windows| windows.iter().find(|w| w["id"].as_u64() == Some(window_id))).ok_or("host window missing from windows")?;
        let workspace_id = window["workspace_id"].as_u64().ok_or("host window has no workspace_id")?;
        let workspace = workspaces.as_array().and_then(|workspaces| workspaces.iter().find(|w| w["id"].as_u64() == Some(workspace_id))).ok_or("host window workspace missing from workspaces")?;
        let output_name = workspace["output"].as_str().ok_or("host window workspace has no output")?;
        let output = outputs.as_object().and_then(|outputs| outputs.get(output_name)).ok_or("host workspace output missing from outputs")?;
        output["logical"]["scale"].as_f64().filter(|scale| scale.is_finite() && *scale > 0.0).ok_or("host output has no positive logical scale")
    })();
    let (scale, note) = match scale { Ok(scale) => (scale, None), Err(e) => (1.0, Some(format!("Host scale lookup failed; using 1.0: {e}"))) };
    (scale, [(f64::from(width) / scale).round() as u32, (f64::from(height) / scale).round() as u32], note)
}

/// On a niri host, the nested compositor runs as an ordinary window on the
/// host and the host's layout decides its size: a tiling host stretches the
/// window, and the nested winit output follows it, so the nested config
/// `mode` and the nested custom-mode call do not control the geometry. Find
/// the nested compositor's window on the host (strictly by pid; the window
/// maps shortly after the nested Wayland socket appears, so poll briefly,
/// bounded ~3 s) and float it at exactly `width`x`height`. Report unsupported
/// hosts, lookup failures and action failures rather than claiming a resize.
fn host_focused_window() -> Option<u64> {
    host_niri_socket()?;
    let out = Command::new("niri").args(["msg", "-j", "focused-window"]).output().ok().filter(|o| o.status.success())?;
    serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()?.get("id")?.as_u64()
}

fn size_host_window(compositor_pid: u32, width: u32, height: u32, physical: bool) -> HostWindowOutcome {
    if host_niri_socket().is_none() { return HostWindowOutcome::NotNiriHost; }
    let mut win_id = None;
    let mut lookup_error = None;
    for _ in 0..30 {
        match Command::new("niri").args(["msg", "-j", "windows"]).output() {
            Ok(out) if out.status.success() => match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                Ok(v) => { win_id = window_id_with_pid(&v, compositor_pid); lookup_error = None; }
                Err(e) => lookup_error = Some(format!("parse host niri windows: {e}")),
            },
            Ok(out) => lookup_error = Some(format!("host niri windows exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())),
            Err(e) => lookup_error = Some(format!("query host niri windows: {e}")),
        }
        if win_id.is_some() { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let Some(window_id) = win_id else { return HostWindowOutcome::WindowNotFound { error: lookup_error.unwrap_or_else(|| format!("no host window matched nested compositor pid {compositor_pid} within 3 seconds")) }; };
    let id = window_id.to_string();
    let action = |name: &str, arg: Option<String>| -> Result<(), String> {
        let mut cmd = Command::new("niri");
        cmd.args(["msg", "action", name, "--id", &id]);
        if let Some(arg) = arg { cmd.arg(arg); }
        match cmd.output() {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(format!("niri msg action {name} exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())),
            Err(e) => Err(format!("niri msg action {name}: {e}")),
        }
    };
    // Move before sizing: the scale lookup below must see the destination monitor.
    if let Some(output) = &crate::config::get().sandbox_output {
        if let Err(error) = action("move-window-to-monitor", Some(output.clone())) { return HostWindowOutcome::ResizeFailed { window_id, error }; }
    }
    if let Err(error) = action("move-window-to-floating", None) { return HostWindowOutcome::ResizeFailed { window_id, error }; }
    // Float first, then re-read the window's workspace and its host output scale.
    let query = |name: &str| -> Result<serde_json::Value, String> {
        let out = Command::new("niri").args(["msg", "-j", name]).output().map_err(|e| format!("query host niri {name}: {e}"))?;
        if !out.status.success() { return Err(format!("host niri {name} exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())); }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("parse host niri {name}: {e}"))
    };
    let geometry = (|| {
        let windows = query("windows")?;
        let workspaces = query("workspaces")?;
        let outputs = query("outputs")?;
        Ok::<_, String>(host_window_size(&windows, &workspaces, &outputs, window_id, width, height))
    })();
    let (host_scale, host_logical, scale_note) = match geometry { Ok(size) => size, Err(e) => (1.0, [width, height], Some(format!("Host scale lookup failed; using 1.0: {e}"))) };
    // SizeChange parses a bare number as SetFixed in HOST logical pixels; nested niri (winit) sizes in physical pixels, wlroots/aquamarine guests in host logical pixels.
    let host_logical = if physical { host_logical } else { [width, height] };
    for (name, size) in [("set-window-width", host_logical[0]), ("set-window-height", host_logical[1])] {
        if let Err(mut error) = action(name, Some(size.to_string())) {
            if let Some(note) = &scale_note { error.push_str("; "); error.push_str(note); }
            return HostWindowOutcome::ResizeFailed { window_id, error };
        }
    }
    HostWindowOutcome::Resized { window_id, host_scale, host_logical, scale_note }
}

pub fn start_sandbox(id: &str, width: u32, height: u32) -> Result<(Sandbox, TargetSpec, String), String> {
    if sandbox_start_closed() { return Err("server is shutting down; refusing to start a sandbox that would not be registered or cleaned up".into()); }
    let (kind, reason, headless) = crate::compositor::select(crate::config::get().sandbox_compositor, crate::compositor::detect_host(|k| std::env::var(k).ok()), crate::config::get().sandbox_window, crate::compositor::installed)?;
    let name = kind.name();
    let dir = data_dir().join("sandboxes").join(id);
    let runtime = dir.join("runtime");
    // Never reuse a previous run's directory: stale bus/wayland sockets would
    // satisfy the waits below before the new daemons are listening.
    if dir.exists() { let _ = std::fs::remove_dir_all(&dir); }
    let mut guard = PidGuard { children: Vec::new(), dir: dir.clone(), armed: true };
    std::fs::create_dir_all(&runtime).map_err(|e| format!("create sandbox dir: {e}"))?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)); }
    // Private D-Bus session: the standard session config plus a sandbox-owned
    // service dir (dbus-daemon --session is exactly --config-file=session.conf).
    // A session bus hands its own environment to every service it activates,
    // so the host routing variables are removed here; the sandbox display is
    // added via UpdateActivationEnvironment once the compositor is up. Until then an
    // activation finds no display instead of escaping to the host.
    let bus_path = dir.join("bus");
    let bus_addr = format!("unix:path={}", bus_path.display());
    let bus_config = write_bus_config(&dir)?;
    let mut bus_cmd = Command::new("dbus-daemon");
    bus_cmd.args(["--nofork", &format!("--config-file={}", bus_config.display()), &format!("--address={bus_addr}")])
        .stdout(Stdio::null()).stderr(Stdio::null());
    strip_sandbox_host_env(&mut bus_cmd);
    for var in HOST_SESSION_ROUTING_ENV { bus_cmd.env_remove(var); }
    // DBUS_SESSION_BUS_ADDRESS is removed, not set: dbus-daemon gives every
    // service it activates on a session-type bus its own address, and the
    // daemon must not match its own client sweep (stop_bus_clients), which
    // has to finish before the bus is signalled.
    bus_cmd.env("XDG_RUNTIME_DIR", &runtime).env_remove("DBUS_SESSION_BUS_ADDRESS");
    let bus_child = spawn_tied(bus_cmd).map_err(|e| format!("start private dbus-daemon: {e}"))?;
    let bus_pid = bus_child.id();
    // Register before anything else can fail or the process can exit: a
    // shutdown sweep (begin_sandbox_shutdown / kill_live_sandboxes_now)
    // must find this daemon (and what it activates) even though
    // start_sandbox has not returned.
    register_sandbox_pid(bus_pid);
    register_sandbox_bus(&bus_path);
    guard.children.push(bus_child);
    for _ in 0..50 {
        if sandbox_start_closed() { return Err("sandbox start aborted by server shutdown".into()); }
        if dir.join("bus").exists() { break; } std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !dir.join("bus").exists() { return Err("private D-Bus daemon did not create its socket".into()); }
    for (file, text) in crate::compositor::config_files(kind, width, height) {
        let path = dir.join(file);
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    let log_path = dir.join("compositor.log");
    let log_file = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let log_file2 = log_file.try_clone().map_err(|e| e.to_string())?;
    let host_focus = if headless { None } else { host_focused_window() };
    let mut cmd = crate::compositor::launch(kind, &dir, headless);
    for var in HOST_SESSION_ROUTING_ENV { cmd.env_remove(var); }
    if !headless {
        let host_display = std::env::var("WAYLAND_DISPLAY").map_err(|_| "WAYLAND_DISPLAY is not set; cannot locate the host Wayland socket for the nested compositor (no guessed socket name will be used)".to_string())?;
        let host_socket = if host_display.starts_with('/') { host_display.clone() } else {
            let host_runtime = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR is not set and WAYLAND_DISPLAY is not an absolute path; refusing to guess the host runtime directory".to_string())?;
            format!("{host_runtime}/{host_display}")
        };
        cmd.env("WAYLAND_DISPLAY", &host_socket);
    }
    cmd.env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .stdout(Stdio::from(log_file)).stderr(Stdio::from(log_file2));
    if sandbox_start_closed() { return Err("sandbox start aborted by server shutdown".into()); }
    let child = spawn_tied(cmd).map_err(|e| format!("start nested {name}: {e}"))?;
    let compositor_pid = child.id();
    register_sandbox_pid(compositor_pid);
    guard.children.push(child);
    // sway and labwc carry file caps, and exec of such a binary clears PDEATHSIG; this watcher kills the compositor when our pipe closes.
    let mut watcher = Command::new("sh");
    watcher.args(["-c", "read _; kill -KILL \"$1\"", "sh", &compositor_pid.to_string()]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let watcher = watcher.spawn().map_err(|e| format!("start compositor watcher: {e}"))?;
    register_sandbox_pid(watcher.id());
    guard.children.push(watcher);
    // Wait for the child's own socket (never guess the name).
    let mut socket_name: Option<String> = None;
    for _ in 0..100 {
        if sandbox_start_closed() { return Err("sandbox start aborted by server shutdown".into()); }
        if let Ok(entries) = std::fs::read_dir(&runtime) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("wayland-") && !name.ends_with(".lock") { socket_name = Some(name); break; }
            }
        }
        if socket_name.is_some() { break; }
        if guard.children.iter_mut().find(|c| c.id() == compositor_pid).is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            return Err(format!("nested {name} exited during startup. Log:\n{}", log.chars().take(3000).collect::<String>()));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let socket_name = socket_name.ok_or_else(|| {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        format!("nested {name} did not create a Wayland socket in {:?}. Log:\n{}", runtime, log.chars().take(3000).collect::<String>())
    })?;
    let wayland_socket = runtime.join(&socket_name);
    let spec = TargetSpec { id: id.to_string(), socket: wayland_socket.clone(), session_bus: Some(bus_addr.clone()), kind: "sandbox".into() };
    let mut protocols = Err(String::new());
    for _ in 0..20 {
        protocols = crate::wayland::discover(&spec).and_then(|d| crate::compositor::check_protocols(kind, &d.globals));
        if protocols.is_ok() { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let protocols = protocols?;
    let ipc = crate::compositor::ipc_endpoints(kind, &runtime).into_iter().next();
    // From now on every service the private bus activates runs inside the sandbox.
    let mut activation_env: Vec<(&str, &Path)> = vec![("WAYLAND_DISPLAY", &wayland_socket), ("XDG_RUNTIME_DIR", &runtime)];
    if let Some((var, value)) = &ipc { activation_env.push((var, Path::new(value))); }
    update_activation_environment(&bus_addr, &activation_env)?;
    let host_window = if headless { HostWindowOutcome::Headless } else { size_host_window(compositor_pid, width, height, kind == crate::compositor::Kind::Niri) };
    if let Some(id) = host_focus { let _ = Command::new("niri").args(["msg", "action", "focus-window", "--id", &id.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
    let has_size = |d: &crate::wayland::Discovery| d.outputs.iter().any(|o| i64::from(o.logical.width) == i64::from(width) && i64::from(o.logical.height) == i64::from(height));
    if let Ok(d) = crate::wayland::discover(&spec) {
        if let Some(o) = d.outputs.iter().find(|_| !has_size(&d)) { crate::compositor::request_size(kind, &runtime, &wayland_socket, &o.name, width, height); }
    }
    for _ in 0..30 {
        if crate::wayland::discover(&spec).is_ok_and(|d| has_size(&d)) { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Accessibility for the private bus: activating org.a11y.Bus only creates the
    // a11y bus; the registry (org.a11y.atspi root) is a separate daemon that a
    // private session does not autostart, so the sandbox owns one explicitly.
    let mut a11y_pid = None;
    let _ = Command::new("gdbus").args(["call", "--address", &bus_addr, "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress"]).output();
    for candidate in ["/usr/lib/at-spi2-registryd", "/usr/libexec/at-spi2-registryd", "/usr/lib/at-spi2/at-spi2-registryd"] {
        if std::path::Path::new(candidate).exists() {
            let mut registryd = Command::new(candidate);
            strip_sandbox_host_env(&mut registryd);
            for var in HOST_SESSION_ROUTING_ENV { registryd.env_remove(var); }
            registryd.env("DBUS_SESSION_BUS_ADDRESS", &bus_addr).env("WAYLAND_DISPLAY", &wayland_socket).env("XDG_RUNTIME_DIR", &runtime);
            if let Some((var, value)) = &ipc { registryd.env(var, value); }
            registryd
                .stdout(Stdio::null()).stderr(Stdio::null());
            if let Ok(child) = spawn_tied(registryd) {
                a11y_pid = Some(child.id());
                register_sandbox_pid(child.id());
                guard.children.push(child);
            }
            break;
        }
    }
    if a11y_pid.is_some() { std::thread::sleep(std::time::Duration::from_millis(400)); }
    if sandbox_start_closed() { return Err("sandbox start aborted by server shutdown".into()); }
    guard.armed = false;
    let children = Mutex::new(std::mem::take(&mut guard.children));
    Ok((Sandbox { target_id: id.to_string(), dir, compositor_pid, compositor: kind, compositor_info: serde_json::json!({"name": name, "reason": reason, "headless": headless, "clipboard": protocols.clipboard, "indicator": protocols.indicator}), socket_name, host_window, children }, spec, bus_addr))
}

pub fn stop_sandbox(sb: &Sandbox) {
    let mut children = std::mem::take(&mut *sb.children.lock().unwrap_or_else(|e| e.into_inner()));
    let (compositor, rest): (Vec<Child>, Vec<Child>) = children.drain(..).partition(|c| c.id() == sb.compositor_pid);
    reap_children(compositor);
    // Everything on this sandbox's bus (activated services, the a11y bus and
    // registry, leftover clients) before the bus itself goes away.
    let bus_path = sb.dir.join("bus");
    stop_bus_clients(&bus_path);
    reap_children(rest);
    LIVE_SANDBOX_BUSES.lock().unwrap_or_else(|e| e.into_inner()).retain(|b| *b != bus_path);
    remove_sandbox_dir(&sb.dir);
}

/// Decode a /proc/self/mountinfo path field (`\ooo` octal escapes).
fn unescape_mountinfo(field: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let oct = |c: u8| (b'0'..=b'7').contains(&c).then(|| c - b'0');
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            if let (Some(x), Some(y), Some(z)) = (oct(b[i + 1]), oct(b[i + 2]), oct(b[i + 3])) {
                out.push(x.wrapping_shl(6) | y << 3 | z);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// Lazily unmount FUSE mounts under `dir`, deepest first. Services the
/// sandbox bus activated mount into the sandbox runtime dir
/// (xdg-document-portal: runtime/doc, gvfsd-fuse: runtime/gvfs); when they
/// are SIGKILLed (shutdown sweep, unresponsive service) the mount stays
/// behind as a dead endpoint and would block removing the sandbox dir.
fn unmount_fuse_under(dir: &Path) {
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else { return };
    let mut mounts: Vec<PathBuf> = info.lines().filter_map(|line| {
        let (pre, post) = line.split_once(" - ")?;
        if !post.split(' ').next()?.starts_with("fuse") { return None; }
        let target = unescape_mountinfo(pre.split(' ').nth(4)?);
        target.starts_with(dir).then_some(target)
    }).collect();
    mounts.sort_by_key(|m| std::cmp::Reverse(m.components().count()));
    for target in mounts {
        for tool in ["fusermount3", "fusermount"] {
            if Command::new(tool).arg("-u").arg("-z").arg(&target).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() { break; }
        }
    }
}

/// Host session-routing variables (beyond SANDBOX_STRIPPED_ENV) that must not
/// reach anything the private bus activates: they point at the host
/// compositor and its IPC.
const HOST_SESSION_ROUTING_ENV: &[&str] = &["WAYLAND_DISPLAY", "NIRI_SOCKET", "HYPRLAND_INSTANCE_SIGNATURE", "SWAYSOCK"];

/// GVariant text-format string literal.
fn gvariant_string(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Add `vars` to the environment the bus at `bus_addr` gives activated services.
fn update_activation_environment(bus_addr: &str, vars: &[(&str, &Path)]) -> Result<(), String> {
    let mut entries = Vec::with_capacity(vars.len());
    for (k, v) in vars {
        let v = v.to_str().ok_or_else(|| format!("sandbox path for {k} is not UTF-8: {v:?}"))?;
        entries.push(format!("{}: {}", gvariant_string(k), gvariant_string(v)));
    }
    let out = Command::new("gdbus").args(["call", "--address", bus_addr, "--dest", "org.freedesktop.DBus", "--object-path", "/org/freedesktop/DBus", "--method", "org.freedesktop.DBus.UpdateActivationEnvironment", &format!("{{{}}}", entries.join(", "))])
        .output().map_err(|e| format!("run gdbus for UpdateActivationEnvironment: {e}"))?;
    if !out.status.success() { return Err(format!("set the sandbox bus activation environment (UpdateActivationEnvironment) failed: {}", String::from_utf8_lossy(&out.stderr).trim())); }
    Ok(())
}

/// Host display-routing variables stripped for sandbox launches. The nested
/// compositor provides no X server, so an inherited DISPLAY (host Xwayland)
/// or a toolkit backend override would open the app on the HOST desktop,
/// outside sandbox screenshot/input/clipboard. Choice: DISPLAY is *removed*
/// (not set empty — an empty DISPLAY is still an X11 display name some
/// toolkits parse), WAYLAND_DISPLAY is set to the sandbox socket below, and
/// backend overrides are removed so GTK/Qt/SDL fall back to Wayland. An
/// X11-only app then fails explicitly ("cannot open display") instead of
/// escaping. Caller-supplied extra_env is applied after this, so an explicit
/// caller value for any of these variables still wins.
const SANDBOX_STRIPPED_ENV: &[&str] = &["DISPLAY", "GDK_BACKEND", "QT_QPA_PLATFORM", "SDL_VIDEODRIVER", "SDL_VIDEO_DRIVER", "CLUTTER_BACKEND"];

fn strip_sandbox_host_env(cmd: &mut Command) {
    for var in SANDBOX_STRIPPED_ENV { cmd.env_remove(var); }
}

pub fn launch_app(id: &str, target: &TargetSpec, argv: &[String], cwd: &Option<String>, extra_env: &HashMap<String, String>, wayland_debug: bool, started_ms: u128) -> Result<AppEntry, String> {
    if argv.is_empty() { return Err("argv must not be empty (no shell is used)".into()); }
    let logs = Arc::new(Mutex::new(LogStore::new()));
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    if let Some(cwd) = cwd { cmd.current_dir(cwd); }
    if target.kind == "sandbox" { strip_sandbox_host_env(&mut cmd); }
    cmd.env("WAYLAND_DISPLAY", target.socket.to_string_lossy().to_string());
    if let Some(parent) = target.socket.parent() { cmd.env("XDG_RUNTIME_DIR", parent.to_string_lossy().to_string()); }
    if let Some(bus) = &target.session_bus { cmd.env("DBUS_SESSION_BUS_ADDRESS", bus); }
    if wayland_debug { cmd.env("WAYLAND_DEBUG", "client"); }
    for (k, v) in extra_env { cmd.env(k, v); }
    let mut child = cmd.spawn().map_err(|e| format!("launch {:?}: {e}", argv[0]))?;
    if let Some(out) = child.stdout.take() { spawn_log_reader(out, "stdout", logs.clone()); }
    if let Some(errp) = child.stderr.take() { spawn_log_reader(errp, "stderr", logs.clone()); }
    Ok(AppEntry { id: id.to_string(), target_id: target.id.clone(), argv: argv.to_vec(), cwd: cwd.clone(), env: extra_env.clone(), wayland_debug, child: Mutex::new(child), logs, started_ms })
}

/// Parse (state, pgrp) from a /proc/<pid>/stat body. comm may contain spaces
/// and parentheses, so fields are taken after the last ')'.
fn parse_proc_stat(content: &str) -> Option<(char, u32)> {
    let after = &content[content.rfind(')')? + 1..];
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

/// Live (non-zombie) members of `entries` belonging to process group `pgid`.
fn select_live_group_members(entries: &[(u32, char, u32)], pgid: u32) -> Vec<u32> {
    entries.iter().filter(|(_, state, grp)| *grp == pgid && !matches!(state, 'Z' | 'X' | 'x')).map(|(pid, _, _)| *pid).collect()
}

fn live_group_members(pgid: u32) -> Vec<u32> {
    let mut entries = Vec::new();
    if let Ok(dirs) = std::fs::read_dir("/proc") {
        for dir in dirs.flatten() {
            let Ok(pid) = dir.file_name().to_string_lossy().parse::<u32>() else { continue };
            if let Ok(stat) = std::fs::read_to_string(dir.path().join("stat")) {
                if let Some((state, grp)) = parse_proc_stat(&stat) { entries.push((pid, state, grp)); }
            }
        }
    }
    select_live_group_members(&entries, pgid)
}

pub fn app_status(entry: &AppEntry) -> (String, Option<i32>) {
    let mut child = entry.child.lock().unwrap();
    match child.try_wait() {
        Ok(Some(status)) => ("exited".into(), status.code()),
        Ok(None) => ("running".into(), None),
        Err(_) => ("unknown".into(), None),
    }
}
pub fn stop_app(entry: &AppEntry, timeout_ms: u64) -> Result<serde_json::Value, String> {
    let pid = entry.child.lock().unwrap().id();
    // Probe the process group BEFORE reaping the leader in this call.
    // Safety against pgid reuse: while the leader is unreaped (even as a
    // zombie) or any member remains, the group is non-empty and its pgid
    // cannot be recycled, so kill(-pgid) reaches exactly the processes this
    // server launched (apps are spawned with process_group(0)). We only
    // ever signal when live members are observed; if the leader was reaped
    // by an earlier app_status and the group has since emptied, we signal
    // nothing. The leader is reaped (via app_status) only once we know
    // whether group members survive it.
    let others_survive_leader = live_group_members(pid).iter().any(|m| *m != pid);
    let (status, code) = app_status(entry);
    if status == "exited" && !others_survive_leader { return Ok(serde_json::json!({"stopped": false, "already_exited": true, "exit_code": code, "escalated": false})); }
    let leader_already_exited = status == "exited";
    unsafe { libc::kill(-(pid as i32), libc::SIGTERM); }
    let started = std::time::Instant::now();
    loop {
        let (status, code) = app_status(entry);
        if status == "exited" && live_group_members(pid).is_empty() { return Ok(serde_json::json!({"stopped": true, "exit_code": code, "escalated": false, "leader_already_exited": leader_already_exited})); }
        if started.elapsed().as_millis() as u64 >= timeout_ms {
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
            // Give the group a bounded chance to actually die before reporting.
            for _ in 0..20 { if live_group_members(pid).is_empty() { break; } std::thread::sleep(std::time::Duration::from_millis(50)); }
            let (_, code) = app_status(entry);
            return Ok(serde_json::json!({"stopped": true, "exit_code": code, "escalated": true, "leader_already_exited": leader_already_exited}));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_id_with_pid_matches_only_that_pid() {
        let windows = serde_json::json!([{"id": 1, "pid": 111}, {"id": 42, "pid": 222, "is_floating": false}]);
        assert_eq!(window_id_with_pid(&windows, 222), Some(42));
        assert_eq!(window_id_with_pid(&windows, 333), None);
        assert_eq!(window_id_with_pid(&serde_json::json!({}), 222), None, "object instead of array");
    }

    #[test]
    fn host_window_size_accounts_for_host_scale_and_falls_back() {
        let windows = serde_json::json!([{"id": 1, "workspace_id": 10}, {"id": 42, "workspace_id": 20}]);
        let workspaces = serde_json::json!([{"id": 10, "output": "OTHER"}, {"id": 20, "output": "DP-1"}]);
        let outputs = serde_json::json!({"OTHER": {"logical": {"scale": 2.0}}, "DP-1": {"logical": {"scale": 1.25}}});
        assert_eq!(host_window_size(&windows, &workspaces, &outputs, 42, 800, 600), (1.25, [640, 480], None));
        let (scale, logical, note) = host_window_size(&windows, &workspaces, &serde_json::json!({}), 42, 800, 600);
        assert_eq!((scale, logical), (1.0, [800, 600]));
        assert!(note.unwrap().contains("output missing"), "fallback must be reported");
        let (_, rounded, _) = host_window_size(&windows, &workspaces, &outputs, 42, 801, 602);
        assert_eq!(rounded, [641, 482], "round host logical dimensions to the nearest pixel");
    }

    #[test]
    fn sandbox_env_strip_removes_host_display_routing() {
        let mut cmd = Command::new("true");
        cmd.env("DISPLAY", ":0").env("GDK_BACKEND", "x11").env("QT_QPA_PLATFORM", "xcb").env("SDL_VIDEODRIVER", "x11").env("KEEP_ME", "1");
        strip_sandbox_host_env(&mut cmd);
        let envs: Vec<(String, Option<String>)> = cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        for var in SANDBOX_STRIPPED_ENV { assert!(envs.contains(&(var.to_string(), None)), "{var} must be removed, got {envs:?}"); }
        assert!(envs.contains(&("KEEP_ME".to_string(), Some("1".to_string()))));
    }

    #[test]
    fn proc_stat_parses_pgrp_after_parenthesised_comm() {
        assert_eq!(parse_proc_stat("4321 (weird ) name) S 100 4321 4321 0 -1"), Some(('S', 4321)));
        assert_eq!(parse_proc_stat("4321 (sleep) Z 100 4321 4321 0 -1"), Some(('Z', 4321)));
        assert_eq!(parse_proc_stat("garbage"), None);
    }

    #[test]
    fn bus_address_matches_socket_path_exactly() {
        let bus = Path::new("/d/sandboxes/s 1/bus");
        assert!(bus_address_names_socket("unix:path=/d/sandboxes/s%201/bus,guid=abc", bus));
        assert!(bus_address_names_socket("tcp:host=x;unix:path=/d/sandboxes/s 1/bus", bus));
        assert!(!bus_address_names_socket("unix:path=/d/sandboxes/s 1/bus2", bus), "prefix must not match");
        assert!(!bus_address_names_socket("unix:path=/d/sandboxes/s 1", bus));
        assert!(!bus_address_names_socket("unix:abstract=/d/sandboxes/s 1/bus", bus));
        assert!(!bus_address_names_socket("unix:path=/d/sandboxes/s%2", bus), "truncated escape stays literal");
    }

    #[test]
    fn live_group_members_exclude_zombies_and_other_groups() {
        let entries = [(10, 'S', 10), (11, 'R', 10), (12, 'Z', 10), (13, 'S', 99)];
        assert_eq!(select_live_group_members(&entries, 10), vec![10, 11]);
        assert!(select_live_group_members(&entries, 42).is_empty());
    }

    /// Install `org.example.EnvProbe` on the sandbox's own service dir and
    /// activate it through the sandbox bus. The probe records its pid and
    /// environment, claims the name, and (like a real service that does not
    /// exit on bus disconnect) keeps running until signalled.
    fn activate_env_probe(sb: &Sandbox, bus_addr: &str) -> (u32, HashMap<String, String>) {
        let out = sb.dir.join("envprobe.env");
        let script = sb.dir.join("envprobe.sh");
        std::fs::write(&script, format!(
            "#!/bin/sh\n{{ echo \"PROBE_PID=$$\"; env; }} > '{out}.tmp' && mv '{out}.tmp' '{out}'\ndbus-test-tool black-hole --name=org.example.EnvProbe &\nexec sleep infinity\n",
            out = out.display())).unwrap();
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap(); }
        std::fs::write(sb.dir.join("services/org.example.EnvProbe.service"), format!("[D-BUS Service]\nName=org.example.EnvProbe\nExec={}\n", script.display())).unwrap();
        let bus_call = |method: &str, args: &[&str]| Command::new("gdbus").args(["call", "--address", bus_addr, "--dest", "org.freedesktop.DBus", "--object-path", "/org/freedesktop/DBus", "--method", method]).args(args).output().unwrap();
        let reload = bus_call("org.freedesktop.DBus.ReloadConfig", &[]);
        assert!(reload.status.success(), "ReloadConfig: {}", String::from_utf8_lossy(&reload.stderr));
        let started = bus_call("org.freedesktop.DBus.StartServiceByName", &["org.example.EnvProbe", "0"]);
        assert!(started.status.success(), "StartServiceByName: {}", String::from_utf8_lossy(&started.stderr));
        for _ in 0..50 { if out.exists() { break; } std::thread::sleep(std::time::Duration::from_millis(100)); }
        let env: HashMap<String, String> = std::fs::read_to_string(&out).expect("probe wrote its environment")
            .lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        (env["PROBE_PID"].parse().unwrap(), env)
    }

    /// Pids whose environment names exactly this bus socket (independent of
    /// the production matcher: plain `unix:path=<bus>` with an optional
    /// `,key=value` suffix).
    fn host_pids_on_bus(bus_addr: &str) -> Vec<u32> {
        let want = format!("DBUS_SESSION_BUS_ADDRESS={bus_addr}");
        std::fs::read_dir("/proc").unwrap().flatten().filter_map(|d| {
            let pid: u32 = d.file_name().to_str()?.parse().ok()?;
            let environ = std::fs::read(d.path().join("environ")).ok()?;
            environ.split(|b| *b == 0).map(String::from_utf8_lossy)
                .any(|e| e == want || e.starts_with(&format!("{want},"))).then_some(pid)
        }).collect()
    }

    #[test]
    fn sandbox_dir_server_pid_parses_only_server_dirs() {
        assert_eq!(sandbox_dir_server_pid("sandbox-1234-7"), Some(1234));
        for name in ["sandbox-1234", "envp-a-1", "sandbox-x-1", "sandbox-1-x", "other"] { assert_eq!(sandbox_dir_server_pid(name), None, "{name}"); }
    }

    #[test]
    fn sweep_kills_orphans_of_dead_servers_and_spares_live_ones() {
        let root = std::env::temp_dir().join(format!("wmcp-sweep-{}", std::process::id()));
        let mut dead = Command::new("true").spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        let start = |name: String| {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("runtime")).unwrap();
            (Command::new("sleep").arg("30").env("XDG_RUNTIME_DIR", dir.join("runtime")).spawn().unwrap(), dir)
        };
        let (mut orphan, orphan_dir) = start(format!("sandbox-{dead_pid}-1"));
        let (mut owned, owned_dir) = start(format!("sandbox-{}-1", std::process::id()));
        let empty_dir = root.join(format!("sandbox-{dead_pid}-2"));
        std::fs::create_dir_all(&empty_dir).unwrap();
        let bus = std::os::unix::net::UnixListener::bind(empty_dir.join("bus")).unwrap();
        assert_eq!(sandbox_pids(&orphan_dir), vec![orphan.id()]);
        sweep_sandboxes_in(&root);
        assert!(orphan.try_wait().unwrap().is_some() && !orphan_dir.exists());
        assert!(owned.try_wait().unwrap().is_none() && owned_dir.exists());
        assert!(empty_dir.exists(), "an answering bus with no visible owner is kept");
        drop(bus);
        sweep_sandboxes_in(&root);
        assert!(!empty_dir.exists());
        owned.kill().unwrap();
        owned.wait().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn log_lines_are_capped() {
        let mut data = vec![b'x'; 150 * 1024];
        data.extend_from_slice(b"\nok\n");
        let mut br = BufReader::new(&data[..]);
        let mut lens = Vec::new();
        let mut buf = Vec::new();
        loop { buf.clear(); match read_capped_line(&mut br, &mut buf).unwrap() { 0 => break, n => lens.push(n) } }
        assert_eq!(lens, [65536, 65536, 150 * 1024 - 131072 + 1, 3]);
    }

    #[test]
    fn guard_drop_reaps_children_and_removes_dir() {
        let dir = std::env::temp_dir().join(format!("wmcp-guard-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        register_sandbox_pid(pid);
        drop(PidGuard { children: vec![child], dir: dir.clone(), armed: true });
        assert!(!dir.exists());
        assert!(!Path::new(&format!("/proc/{pid}")).exists() || std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| parse_proc_stat(&s).is_some_and(|(st, _)| st != 'Z')), "child left as zombie");
        assert!(!LIVE_SANDBOX_PIDS.lock().unwrap().contains(&pid));
    }

    #[test]
    #[ignore = "needs a Wayland session and a sandbox compositor (TESTING.md)"]
    fn sandbox_bus_activates_services_inside_the_sandbox() {
        // Short ids: niri's IPC socket path under runtime/ must fit SUN_LEN.
        let (sb, spec, bus_addr) = start_sandbox(&format!("envp-a-{}", std::process::id()), 640, 480).unwrap();
        let (_pid, env) = activate_env_probe(&sb, &bus_addr);
        stop_sandbox(&sb);
        // Compare only the routing variables: the full environment holds secrets.
        let runtime = sb.dir.join("runtime");
        let routing = ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY"].map(|k| env.get(k).cloned());
        assert_eq!(routing, [Some(spec.socket.to_string_lossy().into_owned()), Some(runtime.to_string_lossy().into_owned()), None]);
        let niri_socket = env.get("NIRI_SOCKET").map(std::path::PathBuf::from);
        assert_eq!(niri_socket.as_deref().and_then(Path::parent), Some(runtime.as_path()), "NIRI_SOCKET must be the nested compositor's");
    }

    #[test]
    #[ignore = "needs a Wayland session and a sandbox compositor (TESTING.md)"]
    fn sandbox_stop_stops_bus_activated_services() {
        let (sb, _spec, bus_addr) = start_sandbox(&format!("envp-b-{}", std::process::id()), 640, 480).unwrap();
        let (pid, _env) = activate_env_probe(&sb, &bus_addr);
        assert!(host_pids_on_bus(&bus_addr).contains(&pid), "probe must be on the sandbox bus before stop");
        stop_sandbox(&sb);
        let survivors = host_pids_on_bus(&bus_addr);
        for p in &survivors { unsafe { libc::kill(*p as i32, libc::SIGKILL); } }
        assert!(survivors.is_empty(), "processes still on the stopped sandbox bus: {survivors:?}");
    }
}
