use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use serde::{Deserialize, Serialize};
use sysinfo::{Pid, System};
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;
use xcap::Window;

const GAME_POLL: Duration = Duration::from_secs(2);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const SUPABASE_URL: &str = "https://rtyzudbbwoulrysvypql.supabase.co";
const SUPABASE_ANON_KEY: &str = "sb_publishable_kbK6j2X2JxNs9YE8VSBaSw_3co8Kh8C";
const VIDEO_BUCKET: &str = "huntsense-videos";
const SESSION_FILE: &str = "supabase_session.json";

#[derive(Default)]
struct AuthState {
    access_token: Mutex<Option<String>>,
    user_id: Mutex<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionPayload {
    access_token: String,
    user_id: String,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(AuthState::default())
        .setup(|app| {
            // Restore a previously saved session so uploads still work after relaunch.
            if let Ok(path) = session_path(app.handle()) {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(saved) = serde_json::from_str::<SessionPayload>(&raw) {
                        let state = app.state::<AuthState>();
                        if let Ok(mut token) = state.access_token.lock() {
                            *token = Some(saved.access_token);
                        }
                        if let Ok(mut user_id) = state.user_id.lock() {
                            *user_id = Some(saved.user_id);
                        }
                    }
                }
            }

            let app_handle = app.handle().clone();
            thread::spawn(move || loop {
                if let Some(game_pid) = hunt_game_pid() {
                    notify(
                        &app_handle,
                        "Hunt: Showdown detected",
                        "Looking for the game window so HuntSense can start recording.",
                    );

                    #[cfg(target_os = "linux")]
                    if is_wayland() {
                        notify(
                            &app_handle,
                            "Wayland is not supported",
                            "Window recording does not work on Wayland. Use an X11 session, or record on Windows.",
                        );
                        while is_pid_running(game_pid) {
                            thread::sleep(GAME_POLL);
                        }
                        continue;
                    }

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
                            Ok(path) => {
                                notify(
                                    &app_handle,
                                    "Recording finished",
                                    "Uploading this session to your HuntSense videos…",
                                );
                                match upload_and_cleanup(&app_handle, &path) {
                                    Ok(title) => notify(
                                        &app_handle,
                                        "Uploaded to HuntSense",
                                        &format!(
                                            "“{title}” is in My Videos. The local file was removed to save disk space."
                                        ),
                                    ),
                                    Err(error) => notify(
                                        &app_handle,
                                        "Upload failed — local file kept",
                                        &error,
                                    ),
                                }
                            }
                            Err(error) => notify(
                                &app_handle,
                                "Recording could not start",
                                &error,
                            ),
                        }
                    }

                    while is_pid_running(game_pid) {
                        thread::sleep(GAME_POLL);
                    }
                    notify(
                        &app_handle,
                        "Hunt: Showdown closed",
                        "Recording stopped because the game exited.",
                    );
                }
                thread::sleep(GAME_POLL);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hunt_game_running, set_supabase_session])
        .run(tauri::generate_context!())
        .expect("error while running HuntSense Desktop");
}

fn session_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Could not resolve app data dir: {e}"))?;
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create app data dir: {e}"))?;
    Ok(dir.join(SESSION_FILE))
}

#[tauri::command]
fn set_supabase_session(
    app: tauri::AppHandle,
    state: State<AuthState>,
    payload: SessionPayload,
) -> Result<(), String> {
    if payload.access_token.is_empty() || payload.user_id.is_empty() {
        return Err("Missing session token or user id.".into());
    }

    *state.access_token.lock().map_err(|e| e.to_string())? = Some(payload.access_token.clone());
    *state.user_id.lock().map_err(|e| e.to_string())? = Some(payload.user_id.clone());

    // Persist so later recordings can upload even if the page does not re-bridge.
    let path = session_path(&app)?;
    let raw = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| format!("Could not save session: {e}"))?;
    Ok(())
}

fn upload_and_cleanup(app: &tauri::AppHandle, path: &Path) -> Result<String, String> {
    let state = app.state::<AuthState>();
    let token = state
        .access_token
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or_else(|| {
            "Not signed in to the desktop backend. Open HuntSense in this app, sign in, wait a few seconds, then try again. Your recording was kept locally."
                .to_string()
        })?;
    let user_id = state
        .user_id
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or_else(|| {
            "Not signed in to the desktop backend. Open HuntSense in this app, sign in, then try again."
                .to_string()
        })?;

    let bytes = std::fs::read(path).map_err(|e| format!("Could not read the recording: {e}"))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hunt-showdown.mp4");
    let title = file_name.trim_end_matches(".mp4").replace('-', " ");
    let object_name = format!("{user_id}/recordings/{}.mp4", uuid::Uuid::new_v4());

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60 * 30))
        .build()
        .map_err(|e| format!("Could not start the uploader: {e}"))?;

    let upload_url = format!("{SUPABASE_URL}/storage/v1/object/{VIDEO_BUCKET}/{object_name}");
    let response = client
        .post(&upload_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("apikey", SUPABASE_ANON_KEY)
        .header("Content-Type", "video/mp4")
        .header("x-upsert", "true")
        .body(bytes)
        .send()
        .map_err(|e| format!("Upload request failed: {e}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();
        return Err(format!(
            "HuntSense storage rejected the upload ({status}): {body}"
        ));
    }

    let job_url = format!("{SUPABASE_URL}/rest/v1/video_processing_jobs");
    let job_body = serde_json::json!({
        "user_id": user_id,
        "source_path": object_name,
        "source_title": title,
        "status": "queued"
    });
    let job_response = client
        .post(&job_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("apikey", SUPABASE_ANON_KEY)
        .header("Content-Type", "application/json")
        .header("Prefer", "return=minimal")
        .json(&job_body)
        .send()
        .map_err(|e| format!("Uploaded, but queueing failed: {e}"))?;

    if !job_response.status().is_success() {
        let status = job_response.status();
        let body = job_response.text().unwrap_or_default();
        return Err(format!(
            "Uploaded, but could not queue processing ({status}): {body}"
        ));
    }

    if let Err(error) = std::fs::remove_file(path) {
        return Err(format!(
            "Uploaded to HuntSense, but the local file could not be deleted: {error}"
        ));
    }

    Ok(title)
}

fn bundled_ffmpeg_path(app: &tauri::AppHandle) -> PathBuf {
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
    PathBuf::from(executable)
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
        window
            .pid()
            .map(|window_pid| window_pid == target_pid)
            .unwrap_or(false)
            && !window.is_minimized().unwrap_or(true)
            && window.width().map(|width| width > 0).unwrap_or(false)
            && window.height().map(|height| height > 0).unwrap_or(false)
    })
}

fn record_game_window(
    pid: Pid,
    window: Window,
    recording_dir: &Path,
    ffmpeg_path: &Path,
) -> Result<PathBuf, String> {
    let first_frame = window
        .capture_image()
        .map_err(|e| format!("Could not capture the Hunt: Showdown window: {e}"))?;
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

    let mut encoder = Command::new(ffmpeg_path)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgba",
            "-video_size",
            &format!("{width}x{height}"),
            "-framerate",
            "30",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "The bundled FFmpeg could not start ({e}). Reinstall HuntSense or check the application files."
            )
        })?;

    let result =
        stream_window_frames(pid, &window, &mut encoder, first_frame.as_raw(), width, height);
    let status = encoder
        .wait()
        .map_err(|e| format!("Could not finish recording: {e}"))?;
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
    let mut stdin = encoder
        .stdin
        .take()
        .ok_or("Could not open FFmpeg input stream.")?;
    stdin
        .write_all(first_pixels)
        .map_err(|e| format!("Could not write video frame: {e}"))?;

    while is_pid_running(pid) {
        let started = Instant::now();
        let frame = match window.capture_image() {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if frame.width() != width || frame.height() != height {
            break;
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
