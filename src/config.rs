//! Runtime options from the command line (each flag can also be set by its
//! environment variable, see `--help`). Set once at startup; code that runs
//! without `main` (unit tests) sees the defaults.
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Config {
    /// Opt into the consented RemoteDesktop/ScreenCast portal (GNOME, KDE).
    pub portal: bool,
    /// How long portal establishment waits for the consent dialog.
    pub portal_timeout_ms: u64,
    /// Verified uinput touchscreen mapping, `/dev/input/eventN:WIDTHxHEIGHT@OUTPUT`.
    pub touch_uinput: Option<String>,
    /// OCR model directory override.
    pub ocr_dir: Option<PathBuf>,
    /// Draw the activity indicator overlay.
    pub indicator: bool,
    /// Actions listed on the indicator, newest first.
    pub indicator_history: usize,
    /// How long each action stays on the indicator.
    pub indicator_ttl_ms: u64,
    pub sandbox_compositor: Option<crate::compositor::Kind>,
    /// Host monitor the sandbox window is moved to (niri hosts).
    pub sandbox_output: Option<String>,
    pub sandbox_window: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { portal: false, portal_timeout_ms: 150_000, touch_uinput: None, ocr_dir: None, indicator: true, indicator_history: 5, indicator_ttl_ms: 5000, sandbox_compositor: None, sandbox_output: None, sandbox_window: false }
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();

pub fn init(config: Config) {
    CONFIG.set(config).expect("config initialised twice");
}

pub fn get() -> &'static Config {
    CONFIG.get_or_init(Config::default)
}
