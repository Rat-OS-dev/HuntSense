use std::{
    io::Write,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use sysinfo::{Pid, System};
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
                        match record_game_window(game_pid, window) {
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

fn find_game_window(pid: Pid) -> Option<Window> {
    // XCap supports per-window capture on X11 and Windows. Its current Wayland
    // implementation does not support window capture, so never fall back to a monitor.
    #[cfg(target_os = "linux")]
    if std::env::var("XDG_SESSION_TYPE")
        .map(|value| value.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
    {
        return None;
    }

    let target_pid = pid.as_u32();
    Window::all().ok()?.into_iter().find(|window| {
        window.pid().map(|window_pid| window_pid == target_pid).unwrap_or(false)
            && !window.is_minimized().unwrap_or(true)
            && window.width().map(|width| width > 0).unwrap_or(false)
            && window.height().map(|height| height > 0).unwrap_or(false)
    })
}

fn record_game_window(pid: Pid, window: Window) -> Result<std::path::PathBuf, String> {
    #[cfg(target_os = "linux")]
    if std::env::var("XDG_SESSION_TYPE")
        .map(|value| value.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
    {
        return Err("Window-only recording is not supported by the current Wayland capture backend. Use an X11 session for now.".into());
    }

    let first_frame = window.capture_image().map_err(|e| format!("Could not capture the Hunt: Showdown window: {e}"))?;
    let width = first_frame.width();
    let height = first_frame.height();
    if width == 0 || height == 0 {
        return Err("The game window has no capturable size.".into());
    }

    let output_dir = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("HuntSense Recordings");
    std::fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Could not create recording folder: {e}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let output = output_dir.join(format!("hunt-showdown-{timestamp}.mp4"));

    // FFmpeg reads only frames captured from the matched game window.
    let mut encoder = Command::new("ffmpeg")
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
        .map_err(|e| format!("FFmpeg was not found or could not start ({e}). Install FFmpeg and make sure it is on PATH."))?;

    let result = stream_window_frames(pid, &window, &mut encoder, first_frame.as_raw(), width, height);
    // Closing stdin lets FFmpeg finalize the MP4 container cleanly.
    drop(encoder.stdin.take());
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
    let stdin = encoder.stdin.as_mut().ok_or("Could not open FFmpeg input stream.")?;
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
    Ok(())
}

#[tauri::command]
fn hunt_game_running() -> bool {
    hunt_game_pid().is_some()
}
