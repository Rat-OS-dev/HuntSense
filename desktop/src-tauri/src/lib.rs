use std::{
    io::Write,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use sysinfo::{Pid, System};
use tauri::Manager;
use tauri_plugin_notification::NotificationExt;
use xcap::Window;

const GAME_POLL: Duration = Duration::from_secs(2);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let app_handle = app.handle().clone();

            // Detection and recording continue while the website is open.
            thread::spawn(move || loop {
                if let Some(game_pid) = hunt_game_pid() {
                    notify(&app_handle, "Hunt: Showdown detected", "Looking for the game window to start window-only recording.");

                    #[cfg(target_os = "linux")]
                    if is_wayland() {
                        notify(&app_handle, "Window-only recording unavailable", "Wayland window capture is not supported by this build. No screen recording has been started.");
                        while is_pid_running(game_pid) {
                            thread::sleep(GAME_POLL);
                        }
                        continue;
                    }

                    // Wait briefly for the game's window to appear after its process starts.
                    let deadline = Instant::now() + Duration::from_secs(90);
                    let window = loop {
                        if !is_pid_running(game_pid) || Instant::now() >= deadline {
                            break None;
                        }
                        match find_game_window(game_pid) {
                            Some(window) => break Some(window),
                            None => thread::sleep(GAME_POLL),
                        }
                    };

                    if let Some(window) = window {
                        let recording_dir = app_handle
                            .path()
                            .app_data_dir()
                            .unwrap_or_else(|_| std::env::temp_dir().join("HuntSense"));
                        let ffmpeg = bundled_ffmpeg_path(&app_handle);
                        match record_game_window(game_pid, window, &recording_dir, &ffmpeg) {
                            Ok(path) => notify(
                                &app_handle,
                                "HuntSense recording saved",
                                &format!("Saved locally: {}", path.display()),
                            ),
                            Err(error) => notify(
                                &app_handle,
                                "HuntSense recording could not start",
                                &error,
                            ),
                        }
                    }

                    // Avoid repeatedly starting a session while the same game process is open.
                    while is_pid_running(game_pid) {
                        thread::sleep(GAME_POLL);
                    }
                    notify(&app_handle, "Hunt: Showdown closed", "The recording session has ended.");
                }
                thread::sleep(GAME_POLL);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hunt_game_running])
        .run(tauri::generate_context!())
        .expect("error while running HuntSense Desktop");
}


fn bundled_ffmpeg_path(app: &tauri::AppHandle) -> std::path::PathBuf {
    let executable = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Ok(resource_dir) = app.path().resource_dir() {
        let bundled = resource_dir.join("resources").join(executable);
        if bundled.is_file() {
            return bundled;
        }
    }
    // Development fallback; release installers include the static binary.
    std::path::PathBuf::from(executable)
}

fn notify(app: &tauri::AppHandle, title: &str, body: &str) {
    let _ = app
        .notification()
        .builder()
        .title(title)
        .body(body)
        .show();
}

fn hunt_game_pid() -> Option<Pid> {
    let mut system = System::new_all();
    system.refresh_processes();
    system.processes().iter().find_map(|(pid, process)| {
        let name = process.name().to_ascii_lowercase();
        if name == "huntgame.exe" || name == "huntgame" || name.contains("huntgame") {
            Some(*pid)
        } else {
            None
        }
    })
}

fn is_pid_running(pid: Pid) -> bool {
    let mut system = System::new_all();
    system.refresh_processes();
    system.process(pid).is_some()
}

#[cfg(target_os = "linux")]
fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE")
        .map(|value| value.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
}

fn find_game_window(pid: Pid) -> Option<Window> {
    let target_pid = pid.as_u32();
    Window::all().ok()?.into_iter().find(|window| {
        window.pid().map(|window_pid| window_pid == target_pid).unwrap_or(false)
            && !window.is_minimized().unwrap_or(true)
            && window.width().map(|width| width > 0).unwrap_or(false)
            && window.height().map(|height| height > 0).unwrap_or(false)
    })
}

fn record_game_window(
    pid: Pid,
    window: Window,
    recording_dir: &std::path::Path,
    ffmpeg_path: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let first_frame = window.capture_image().map_err(|e| format!("Could not capture the Hunt: Showdown window: {e}"))?;
    let width = first_frame.width();
    let height = first_frame.height();
    if width == 0 || height == 0 {
        return Err("The game window has no capturable size.".into());
    }

    let output_dir = recording_dir.join("recordings");
    std::fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Could not create recording folder: {e}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let output = output_dir.join(format!("hunt-showdown-{timestamp}.mp4"));

    // FFmpeg reads only frames captured from the matched game window.
    let mut encoder = Command::new(ffmpeg_path)
        .args([
            "-y", "-hide_banner", "-loglevel", "error",
            "-f", "rawvideo", "-pixel_format", "rgba",
            "-video_size", &format!("{width}x{height}"),
            "-framerate", "30", "-i", "pipe:0",
            "-an", "-c:v", "libx264", "-preset", "ultrafast",
            "-pix_fmt", "yuv420p",
        ])
        .arg(&output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("The bundled FFmpeg could not start ({e}). Reinstall HuntSense or check the application files."))?;

    let result = stream_window_frames(pid, &window, &mut encoder, first_frame.as_raw(), width, height);
    // stream_window_frames closes FFmpeg stdin so the MP4 can be finalized.
    let status = encoder.wait().map_err(|e| format!("Could not finish recording: {e}"))?;
    result?;
    if !status.success() {
        return Err("FFmpeg stopped unexpectedly while encoding the recording.".into());
    }
    Ok(output)
}

fn stream_window_frames(
    pid: Pid,
    window: &Window,
    encoder: &mut Child,
    first_pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<(), String> {
    let mut stdin = encoder.stdin.take().ok_or("Could not open FFmpeg input stream.")?;
    stdin.write_all(first_pixels).map_err(|e| format!("Could not write video frame: {e}"))?;

    while is_pid_running(pid) {
        let started = Instant::now();
        let frame = match window.capture_image() {
            Ok(frame) => frame,
            Err(_) => break, // The game window closed; finalize the clip.
        };
        if frame.width() != width || frame.height() != height {
            break; // Avoid corrupting a fixed-size video if the game changes resolution.
        }
        if stdin.write_all(frame.as_raw()).is_err() {
            break;
        }
        if let Some(status) = encoder.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err("FFmpeg exited before the game window closed.".into());
            }
            break;
        }
        if let Some(remaining) = FRAME_INTERVAL.checked_sub(started.elapsed()) {
            thread::sleep(remaining);
        }
    }
    drop(stdin);
    Ok(())
}

#[tauri::command]
fn hunt_game_running() -> bool {
    hunt_game_pid().is_some()
}
