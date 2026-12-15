//! Screen recording: screencopy frames piped to ffmpeg (libx264/mp4). Runs
//! independently of any single tool response; stop reports actual frames,
//! duration and encoder errors. Artifacts live under the private data dir.
use crate::wayland::{capture_output, TargetSpec};
use std::{io::Write, process::{Child, Command, Stdio}, sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Mutex}, time::Instant};

pub struct Recording {
    pub id: String,
    pub path: std::path::PathBuf,
    pub target_id: String,
    pub started: Instant,
    pub frames: Arc<AtomicU64>,
    pub stop_flag: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
    pub handle: Option<std::thread::JoinHandle<()>>,
    pub fps: u32,
}

pub fn start(id: String, target: TargetSpec, path: std::path::PathBuf, fps: u32, max_duration_ms: u64, output: Option<String>) -> Result<Recording, String> {
    // Probe geometry with a first capture (also proves capture works before claiming to record).
    let first = capture_output(&target, output.as_deref())?;
    let (w, h) = (first.width, first.height);
    let mut child: Child = Command::new("ffmpeg")
        .args(["-y", "-nostats", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{w}x{h}"), "-r", &fps.to_string(), "-i", "-", "-an", "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "ultrafast"])
        .arg(&path).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("start ffmpeg (is ffmpeg installed?): {e}"))?;
    // Drain stderr continuously into a bounded buffer: an undrained pipe fills
    // after a few minutes, ffmpeg then blocks and the recording thread hangs.
    let stderr_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_thread = child.stderr.take().map(|mut err| {
        let tail = stderr_tail.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut chunk = [0u8; 8192];
            loop {
                match err.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut t = tail.lock().unwrap();
                        t.extend_from_slice(&chunk[..n]);
                        const CAP: usize = 8192;
                        if t.len() > CAP { let drop = t.len() - CAP; t.drain(..drop); }
                    }
                }
            }
        })
    });
    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin unavailable")?;
    let frames = Arc::new(AtomicU64::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let error = Arc::new(Mutex::new(None));
    let target_id = target.id.clone();
    let handle = {
        let frames = frames.clone(); let stop_flag = stop_flag.clone(); let error = error.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let interval_ns = 1_000_000_000u64 / fps.max(1) as u64;
            let mut last = first.rgba;
            let mut written = 0u64;
            'rec: loop {
                if stop_flag.load(Ordering::Relaxed) { break; }
                let elapsed_ns = started.elapsed().as_nanos() as u64;
                if elapsed_ns / 1_000_000 >= max_duration_ms { break; }
                // At most one second of duplicates per pass: an encoder slower than fps then falls behind instead of freezing the video.
                let due = due_frames(elapsed_ns, interval_ns).min(written + fps.max(1) as u64);
                while written < due {
                    if stop_flag.load(Ordering::Relaxed) { break 'rec; }
                    if stdin.write_all(&last).is_err() { *error.lock().unwrap() = Some("ffmpeg stdin closed unexpectedly".into()); break 'rec; }
                    written += 1;
                    frames.fetch_add(1, Ordering::Relaxed);
                }
                let wait_ns = (written * interval_ns).saturating_sub(elapsed_ns);
                let mut left = std::time::Duration::from_nanos(wait_ns);
                while !left.is_zero() && !stop_flag.load(Ordering::Relaxed) {
                    let step = left.min(std::time::Duration::from_millis(50));
                    std::thread::sleep(step);
                    left -= step;
                }
                if stop_flag.load(Ordering::Relaxed) { break; }
                match capture_output(&target, output.as_deref()) {
                    Ok(cap) => {
                        if cap.width != w || cap.height != h { *error.lock().unwrap() = Some(format!("output size changed mid-recording ({}x{} -> {}x{}); recording stopped", w, h, cap.width, cap.height)); break; }
                        last = cap.rgba;
                    }
                    Err(e) => { *error.lock().unwrap() = Some(format!("capture failed mid-recording: {e}")); break; }
                }
            }
            drop(stdin);
            let status = child.wait();
            if let Some(t) = stderr_thread { let _ = t.join(); }
            match status {
                Ok(s) if !s.success() => {
                    let tail = stderr_tail.lock().unwrap();
                    let stderr = String::from_utf8_lossy(tail.as_slice()).chars().take(1000).collect::<String>();
                    let mut slot = error.lock().unwrap();
                    *slot = Some(format!("ffmpeg exited {s}: {stderr}"));
                }
                Err(e) => { *error.lock().unwrap() = Some(format!("wait ffmpeg: {e}")); }
                _ => {}
            }
        })
    };
    Ok(Recording { id, path, target_id, started: Instant::now(), frames, stop_flag, error, handle: Some(handle), fps })
}

fn due_frames(elapsed_ns: u64, interval_ns: u64) -> u64 {
    elapsed_ns / interval_ns + 1
}

#[cfg(test)]
mod tests {
    use super::due_frames;

    #[test]
    fn slots_follow_wall_clock() {
        let i = 1_000_000_000 / 30;
        assert_eq!(due_frames(0, i), 1);
        assert_eq!(due_frames(i - 1, i), 1);
        assert_eq!(due_frames(i, i), 2);
        assert_eq!(due_frames(4_000_000_000, i), 121);
        assert_eq!(due_frames(10 * i + 5 * i / 2, i), 13);
    }
}
