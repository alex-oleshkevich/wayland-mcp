use std::{ffi::OsString, path::{Path, PathBuf}, process::Command};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind { Sway, Labwc, Niri, Hyprland, River }

pub const ALL: [Kind; 5] = [Kind::Sway, Kind::Labwc, Kind::Niri, Kind::Hyprland, Kind::River];

const REQUIRED: [&str; 3] = ["zwlr_virtual_pointer_manager_v1", "zwp_virtual_keyboard_manager_v1", "zxdg_output_manager_v1"];

impl Kind {
    pub fn name(self) -> &'static str {
        match self { Kind::Sway => "sway", Kind::Labwc => "labwc", Kind::Niri => "niri", Kind::Hyprland => "hyprland", Kind::River => "river" }
    }
    pub fn binary(self) -> &'static str {
        match self { Kind::Hyprland => "Hyprland", k => k.name() }
    }
}

pub fn on_path(bin: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).map(|d| d.join(bin))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

pub fn installed(kind: Kind) -> bool { usable(kind, |bin| on_path(bin).is_some()) }

/// river 0.5+ dropped its built-in layout: without `rivertile` (river-classic) app windows never appear.
fn usable(kind: Kind, has: impl Fn(&str) -> bool) -> bool {
    has(kind.binary()) && (kind != Kind::River || has("rivertile"))
}

fn requirement(kind: Kind) -> String {
    match kind { Kind::River => "`river` and `rivertile` (river 0.5+ needs an external window manager, which is not supported)".into(), k => format!("`{}`", k.binary()) }
}

pub fn detect_host(env: impl Fn(&str) -> Option<String>) -> Option<Kind> {
    let set = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    if set("NIRI_SOCKET") { return Some(Kind::Niri); }
    if set("SWAYSOCK") { return Some(Kind::Sway); }
    if set("HYPRLAND_INSTANCE_SIGNATURE") { return Some(Kind::Hyprland); }
    if set("LABWC_PID") { return Some(Kind::Labwc); }
    let desktop = env("XDG_CURRENT_DESKTOP")?.to_lowercase();
    ALL.into_iter().find(|k| desktop.split(':').any(|d| d == k.name()))
}

fn headless_capable(kind: Kind) -> bool { matches!(kind, Kind::Sway | Kind::Labwc | Kind::River) }

pub fn select(explicit: Option<Kind>, host: Option<Kind>, window: bool, installed: impl Fn(Kind) -> bool) -> Result<(Kind, String, bool), String> {
    if let Some(k) = explicit {
        if !installed(k) { return Err(format!("sandbox compositor `{}` was requested (--sandbox-compositor / WAYLAND_MCP_SANDBOX_COMPOSITOR) but it needs {} on PATH; no other compositor is substituted", k.name(), requirement(k))); }
        let headless = !window && headless_capable(k);
        let reason = if window || headless { "requested by --sandbox-compositor / WAYLAND_MCP_SANDBOX_COMPOSITOR".into() } else { format!("requested by --sandbox-compositor / WAYLAND_MCP_SANDBOX_COMPOSITOR; {} cannot run headless, so it runs as a window on the desktop", k.name()) };
        return Ok((k, reason, headless));
    }
    if !window {
        if let Some(k) = host.filter(|k| headless_capable(*k) && installed(*k)) { return Ok((k, "same as the host compositor, headless".into(), true)); }
        if let Some(k) = ALL.into_iter().find(|k| headless_capable(*k) && installed(*k)) { return Ok((k, "first installed of sway, labwc, river, headless".into(), true)); }
    }
    let note = if window { "" } else { "; no headless-capable compositor (sway, labwc, river with rivertile) is installed, so it runs as a window on the desktop" };
    if let Some(k) = host.filter(|k| installed(*k)) { return Ok((k, format!("same as the host compositor{note}"), false)); }
    ALL.into_iter().find(|k| installed(*k)).map(|k| (k, format!("first installed of sway, labwc, niri, hyprland, river{note}"), false))
        .ok_or_else(|| "a sandbox needs one of these compositors on PATH: sway, labwc, niri, Hyprland, river with rivertile (choose one with --sandbox-compositor NAME)".into())
}

pub fn config_files(kind: Kind, width: u32, height: u32) -> Vec<(&'static str, String)> {
    match kind {
        Kind::Niri => vec![("niri-config.kdl", format!("output \"winit\" {{\n    mode \"{width}x{height}@60\"\n    scale 1\n    position x=0 y=0\n}}\n"))],
        Kind::Sway => vec![("sway.conf", format!("output * mode --custom {width}x{height} scale 1 position 0 0\nxwayland disable\ndefault_border none\ndefault_floating_border none\n"))],
        Kind::Hyprland => vec![("hyprland.lua", format!("hl.monitor({{ output = \"\", mode = \"{width}x{height}\", position = \"0x0\", scale = 1 }})\nhl.config({{ misc = {{ disable_hyprland_logo = true, force_default_wallpaper = 0 }}, ecosystem = {{ no_update_news = true, no_donation_nag = true }} }})\n"))],
        Kind::Labwc => vec![("labwc/rc.xml", "<?xml version=\"1.0\"?>\n<labwc_config><core><decoration>client</decoration></core><windowRules><windowRule identifier=\"*\"><action name=\"Maximize\"/></windowRule></windowRules></labwc_config>\n".into())],
        Kind::River => vec![("river-init", "if command -v rivertile >/dev/null; then riverctl default-layout rivertile; exec rivertile; fi\n".into())],
    }
}

pub fn launch(kind: Kind, dir: &Path, headless: bool) -> Command {
    let mut cmd = Command::new(kind.binary());
    if headless { cmd.env("WLR_BACKENDS", "headless").env("WLR_LIBINPUT_NO_DEVICES", "1"); }
    match kind {
        Kind::Niri => { cmd.env("NIRI_CONFIG", dir.join("niri-config.kdl")); }
        Kind::Sway => { cmd.arg("-c").arg(dir.join("sway.conf")); }
        Kind::Hyprland => { cmd.arg("--config").arg(dir.join("hyprland.lua")); }
        Kind::Labwc => { cmd.arg("-C").arg(dir.join("labwc")); }
        Kind::River => { cmd.arg("-no-xwayland").arg("-c").arg(format!("sh {}", dir.join("river-init").display())); }
    }
    cmd
}

pub fn ipc_endpoints(kind: Kind, runtime: &Path) -> Vec<(&'static str, OsString)> {
    let names = |dir: &Path| -> Vec<(String, PathBuf)> {
        std::fs::read_dir(dir).map(|it| it.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect()).unwrap_or_default()
    };
    match kind {
        Kind::Niri => names(runtime).into_iter().filter(|(n, _)| n.starts_with("niri.") && n.ends_with(".sock")).map(|(_, p)| ("NIRI_SOCKET", p.into_os_string())).collect(),
        Kind::Sway => names(runtime).into_iter().filter(|(n, _)| n.starts_with("sway-ipc.") && n.ends_with(".sock")).map(|(_, p)| ("SWAYSOCK", p.into_os_string())).collect(),
        Kind::Hyprland => names(&runtime.join("hypr")).into_iter().filter(|(_, p)| p.join(".socket.sock").exists()).map(|(n, _)| ("HYPRLAND_INSTANCE_SIGNATURE", n.into())).collect(),
        Kind::Labwc | Kind::River => Vec::new(),
    }
}

fn ipc_command(kind: Kind, runtime: &Path, endpoint: &(&'static str, OsString), args: &[&str]) -> Option<Command> {
    let (bin, prefix): (&str, &[&str]) = match kind { Kind::Niri => ("niri", &["msg"]), Kind::Sway => ("swaymsg", &[]), Kind::Hyprland => ("hyprctl", &[]), _ => return None };
    let mut cmd = Command::new(bin);
    cmd.args(prefix).args(args).env(endpoint.0, &endpoint.1).env("XDG_RUNTIME_DIR", runtime);
    Some(cmd)
}

pub fn request_size(kind: Kind, runtime: &Path, guest_socket: &Path, output: &str, width: u32, height: u32) {
    let size = format!("{width}x{height}");
    let mut cmd = match kind {
        Kind::Labwc | Kind::River => {
            if on_path("wlr-randr").is_none() { return; }
            let mut c = Command::new("wlr-randr");
            c.args(["--output", output, "--custom-mode", &size]).env("WAYLAND_DISPLAY", guest_socket);
            c
        }
        _ => {
            let Some(endpoint) = ipc_endpoints(kind, runtime).into_iter().next() else { return };
            let args: Vec<String> = match kind {
                Kind::Niri => vec!["output".into(), output.into(), "custom-mode".into(), width.to_string(), height.to_string(), "60000".into()],
                Kind::Sway => vec!["output".into(), output.into(), "mode".into(), "--custom".into(), size],
                _ => vec!["keyword".into(), "monitor".into(), format!("{output},{size},0x0,1")],
            };
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let Some(c) = ipc_command(kind, runtime, &endpoint, &args) else { return };
            c
        }
    };
    let _ = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
}

fn query(kind: Kind, runtime: &Path, args: &[&str]) -> Option<serde_json::Value> {
    ipc_endpoints(kind, runtime).iter().find_map(|endpoint| {
        let out = ipc_command(kind, runtime, endpoint, args)?.output().ok().filter(|o| o.status.success())?;
        serde_json::from_slice(&out.stdout).ok()
    })
}

pub fn windows(kind: Kind, runtime: &Path) -> Option<serde_json::Value> {
    match kind {
        Kind::Niri => query(kind, runtime, &["-j", "windows"]),
        Kind::Sway => query(kind, runtime, &["-r", "-t", "get_tree"]),
        Kind::Hyprland => query(kind, runtime, &["-j", "clients"]),
        Kind::Labwc | Kind::River => None,
    }
}

pub fn focused_window(kind: Kind, runtime: &Path) -> Option<serde_json::Value> {
    match kind { Kind::Niri => query(kind, runtime, &["-j", "focused-window"]), _ => None }
}

pub struct Protocols { pub clipboard: bool, pub indicator: bool }

pub fn check_protocols(kind: Kind, globals: &[(String, String, u32)]) -> Result<Protocols, String> {
    let has = |iface: &str| globals.iter().any(|(_, i, _)| i == iface);
    let mut missing: Vec<&str> = REQUIRED.into_iter().filter(|i| !has(i)).collect();
    if crate::wayland::capture_protocol(has).is_none() { missing.push("zwlr_screencopy_manager_v1 (or ext_image_copy_capture_manager_v1 + ext_output_image_capture_source_manager_v1)"); }
    if !missing.is_empty() { return Err(format!("sandbox compositor {} lacks required Wayland globals: {}", kind.name(), missing.join(", "))); }
    Ok(Protocols { clipboard: has("ext_data_control_manager_v1") || has("zwlr_data_control_manager_v1"), indicator: has("zwlr_layer_shell_v1") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_choice_wins_and_never_falls_back() {
        assert_eq!(select(Some(Kind::River), Some(Kind::Niri), true, |_| true).unwrap().0, Kind::River);
        let e = select(Some(Kind::Sway), Some(Kind::Niri), true, |k| k != Kind::Sway).unwrap_err();
        assert!(e.contains("`sway`") && e.contains("on PATH") && e.contains("no other compositor"), "{e}");
    }

    #[test]
    fn host_compositor_is_preferred_when_installed() {
        assert_eq!(select(None, Some(Kind::Hyprland), true, |_| true).unwrap().0, Kind::Hyprland);
        assert_eq!(select(None, Some(Kind::Hyprland), true, |k| k != Kind::Hyprland).unwrap().0, Kind::Sway);
    }

    #[test]
    fn fallback_follows_fixed_order() {
        assert_eq!(select(None, None, true, |k| matches!(k, Kind::Niri | Kind::River)).unwrap().0, Kind::Niri);
        assert_eq!(select(None, None, true, |k| k == Kind::River).unwrap().0, Kind::River);
        let e = select(None, None, true, |_| false).unwrap_err();
        assert!(["sway", "labwc", "niri", "Hyprland", "river", "--sandbox-compositor"].iter().all(|n| e.contains(n)), "{e}");
    }

    #[test]
    fn headless_by_default_window_when_needed() {
        let pick = |explicit, host, window, inst: fn(Kind) -> bool| { let (k, r, h) = select(explicit, host, window, inst).unwrap(); (k, h, r) };
        assert_eq!(pick(None, Some(Kind::Niri), false, |_| true).0, Kind::Sway);
        assert!(pick(None, Some(Kind::Niri), false, |_| true).1);
        assert_eq!((pick(None, Some(Kind::River), false, |_| true).0, pick(None, Some(Kind::River), false, |_| true).1), (Kind::River, true));
        assert_eq!(pick(None, Some(Kind::Niri), false, |k| matches!(k, Kind::Niri | Kind::Labwc)).0, Kind::Labwc);
        let (k, h, r) = pick(None, Some(Kind::Niri), false, |k| matches!(k, Kind::Niri | Kind::Hyprland));
        assert!(k == Kind::Niri && !h && r.contains("runs as a window"), "{r}");
        let (k, h, r) = pick(Some(Kind::Hyprland), None, false, |_| true);
        assert!(k == Kind::Hyprland && !h && r.contains("cannot run headless"), "{r}");
        assert_eq!((pick(Some(Kind::Labwc), None, false, |_| true).1, pick(Some(Kind::Labwc), None, true, |_| true).1), (true, false));
        assert_eq!((pick(None, Some(Kind::Niri), true, |_| true).0, pick(None, Some(Kind::Niri), true, |_| true).1), (Kind::Niri, false));
    }

    #[test]
    fn host_detected_from_env() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert_eq!(detect_host(env(&[("NIRI_SOCKET", "/run/niri.sock")])), Some(Kind::Niri));
        assert_eq!(detect_host(env(&[("SWAYSOCK", "/s")])), Some(Kind::Sway));
        assert_eq!(detect_host(env(&[("HYPRLAND_INSTANCE_SIGNATURE", "x")])), Some(Kind::Hyprland));
        assert_eq!(detect_host(env(&[("LABWC_PID", "12")])), Some(Kind::Labwc));
        assert_eq!(detect_host(env(&[("XDG_CURRENT_DESKTOP", "river")])), Some(Kind::River));
        assert_eq!(detect_host(env(&[("XDG_CURRENT_DESKTOP", "GNOME")])), None);
        assert_eq!(detect_host(env(&[])), None);
    }

    #[test]
    fn config_carries_requested_size() {
        for kind in [Kind::Niri, Kind::Sway, Kind::Hyprland] {
            assert!(config_files(kind, 1234, 567).iter().any(|(_, text)| text.contains("1234x567")), "{kind:?}");
        }
        assert!(config_files(Kind::River, 1, 1)[0].1.contains("rivertile"));
    }

    #[test]
    fn river_needs_rivertile() {
        assert!(!usable(Kind::River, |b| b == "river"));
        assert!(usable(Kind::River, |b| b == "river" || b == "rivertile"));
        assert!(usable(Kind::Sway, |b| b == "sway"));
    }

    #[test]
    fn protocol_check() {
        let globals = |names: &[&str]| names.iter().enumerate().map(|(i, n)| (i.to_string(), n.to_string(), 1)).collect::<Vec<_>>();
        let base = [&REQUIRED[..], &["zwlr_screencopy_manager_v1"]].concat();
        let p = check_protocols(Kind::Sway, &globals(&base)).unwrap();
        assert!(!p.clipboard && !p.indicator);
        let mut all = base.clone();
        all.extend(["ext_data_control_manager_v1", "zwlr_layer_shell_v1"]);
        let p = check_protocols(Kind::Sway, &globals(&all)).unwrap();
        assert!(p.clipboard && p.indicator);
        assert!(check_protocols(Kind::Sway, &globals(&[&base[..], &["zwlr_data_control_manager_v1"]].concat())).unwrap().clipboard);
        for missing in base.clone() {
            let present: Vec<&str> = base.iter().copied().filter(|i| *i != missing).collect();
            let e = check_protocols(Kind::Labwc, &globals(&present)).err().unwrap();
            assert!(e.contains("labwc") && e.contains(missing), "{e}");
        }
        assert!(check_protocols(Kind::Niri, &globals(&[&REQUIRED[..], &["ext_image_copy_capture_manager_v1", "ext_output_image_capture_source_manager_v1"]].concat())).is_ok());
        assert!(check_protocols(Kind::Niri, &globals(&[&REQUIRED[..], &["ext_image_copy_capture_manager_v1"]].concat())).is_err());
    }

    #[test]
    fn ipc_endpoints_per_kind() {
        let rt = std::env::temp_dir().join(format!("wmcp-ipc-{}", std::process::id()));
        std::fs::create_dir_all(rt.join("hypr/sig123")).unwrap();
        std::fs::create_dir_all(rt.join("hypr/stale")).unwrap();
        for f in ["niri.wayland-1.9.sock", "sway-ipc.1000.9.sock", "hypr/sig123/.socket.sock", "wayland-1"] { std::fs::write(rt.join(f), "").unwrap(); }
        let got = |k| ipc_endpoints(k, &rt);
        assert_eq!(got(Kind::Niri), vec![("NIRI_SOCKET", rt.join("niri.wayland-1.9.sock").into_os_string())]);
        assert_eq!(got(Kind::Sway), vec![("SWAYSOCK", rt.join("sway-ipc.1000.9.sock").into_os_string())]);
        assert_eq!(got(Kind::Hyprland), vec![("HYPRLAND_INSTANCE_SIGNATURE", OsString::from("sig123"))]);
        assert!(got(Kind::Labwc).is_empty() && got(Kind::River).is_empty());
        std::fs::remove_dir_all(&rt).unwrap();
    }
}
