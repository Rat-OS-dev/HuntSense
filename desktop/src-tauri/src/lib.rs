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
const TARGET_FPS: f64 = 20.0;
const FRAME_INTERVAL: Duration = Duration::from_millis(50);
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
                        let ffmpeg = choose_ffmpeg(&app_handle);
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

/// Prefer system FFmpeg when it can capture desktop audio; static builds often cannot.
fn choose_ffmpeg(app: &tauri::AppHandle) -> PathBuf {
    let bundled = bundled_ffmpeg_path(app);
    if system_ffmpeg_supports_desktop_audio() {
        return PathBuf::from("ffmpeg");
    }
    bundled
}

fn system_ffmpeg_supports_desktop_audio() -> bool {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-devices"])
        .output();
    let Ok(output) = output else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase()
        + &String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    #[cfg(target_os = "linux")]
    {
        text.contains("pulse")
    }
    #[cfg(target_os = "windows")]
    {
        text.contains("wasapi") || text.contains("dshow")
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Linux: capture what you hear (default sink monitor), not the microphone.
#[cfg(target_os = "linux")]
fn linux_audio_source() -> Option<String> {
    // 1) pactl default sink → sink.monitor
    if let Ok(output) = Command::new("pactl").args(["get-default-sink"]).output() {
        if output.status.success() {
            let sink = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !sink.is_empty() {
                return Some(format!("{sink}.monitor"));
            }
        }
    }
    // 2) first monitor source from pactl list
    if let Ok(output) = Command::new("pactl").args(["list", "short", "sources"]).output() {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 2 && cols[1].contains(".monitor") {
                    return Some(cols[1].to_string());
                }
            }
        }
    }
    // 3) Pulse default — may be mic, but better than nothing on some setups
    Some("default".into())
}

#[cfg(not(target_os = "linux"))]
fn linux_audio_source() -> Option<String> {
    None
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
    let width = first_frame.width() & !1;
    let height = first_frame.height() & !1;
    if width == 0 || height == 0 {
        return Err("The game window is too small to record.".into());
    }

    let output_dir = recording_dir.join("recordings");
    std::fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Could not create recording folder: {e}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let raw_output = output_dir.join(format!("hunt-showdown-{timestamp}-raw.mp4"));
    let output = output_dir.join(format!("hunt-showdown-{timestamp}.mp4"));

    // Prefer audio+video. If audio device fails, still record video at correct speed.
    let mut with_audio = true;
    let mut encoder = match spawn_encoder(ffmpeg_path, width, height, &raw_output, true) {
        Ok(child) => child,
        Err(_) => {
            with_audio = false;
            spawn_encoder(ffmpeg_path, width, height, &raw_output, false).map_err(|e| {
                format!(
                    "FFmpeg could not start ({e}). On Linux Mint install: sudo apt install ffmpeg pulseaudio-utils"
                )
            })?
        }
    };

    thread::sleep(Duration::from_millis(200));
    if let Ok(Some(_)) = encoder.try_wait() {
        with_audio = false;
        encoder = spawn_encoder(ffmpeg_path, width, height, &raw_output, false).map_err(|e| {
            format!(
                "FFmpeg could not start without audio ({e}). Install system ffmpeg: sudo apt install ffmpeg"
            )
        })?;
    }

    let started = Instant::now();
    let frame_count = stream_window_frames(
        pid,
        &window,
        &mut encoder,
        first_frame.as_raw(),
        width,
        height,
    )?;
    let elapsed = started.elapsed();
    let status = encoder
        .wait()
        .map_err(|e| format!("Could not finish recording: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&raw_output);
        return Err("FFmpeg stopped unexpectedly while encoding the recording.".into());
    }
    if frame_count < 2 {
        let _ = fs::remove_file(&raw_output);
        return Err("Recording was too short to save.".into());
    }

    let assumed_duration = frame_count as f64 / TARGET_FPS;
    let real_duration = elapsed.as_secs_f64().max(0.001);
    let speed_ratio = assumed_duration / real_duration;

    let finalized = if (speed_ratio - 1.0).abs() > 0.05 {
        let filter = format!("setpts={speed_ratio:.6}*PTS");
        let fixed = run_speed_fix(ffmpeg_path, &raw_output, &output, &filter, with_audio)
            .or_else(|_| run_speed_fix(ffmpeg_path, &raw_output, &output, &filter, false));
        let _ = fs::remove_file(&raw_output);
        fixed?;
        output
    } else {
        fs::rename(&raw_output, &output)
            .or_else(|_| fs::copy(&raw_output, &output).and_then(|_| fs::remove_file(&raw_output)))
            .map_err(|e| format!("Could not finalize recording file: {e}"))?;
        output
    };

    let _ = with_audio; // audio presence depends on device availability at record time
    Ok(finalized)
}

fn run_speed_fix(
    ffmpeg_path: &Path,
    input: &Path,
    output: &Path,
    filter: &str,
    keep_audio: bool,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(input)
        .args([
            "-filter:v",
            filter,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
        ]);
    if keep_audio {
        // Re-encode audio so it stays in sync after video timestamp stretch.
        cmd.args(["-c:a", "aac", "-b:a", "128k", "-af", &format!("atempo={}", {
            // atempo range is 0.5..2.0; chain if needed — for typical slowdowns use inverse of speed_ratio later if required.
            // Here keep_audio path assumes filter already set video; copy if possible is worse for desync.
            // Use asetrate/atempo approximate: speed_ratio > 1 means video slowed, audio must slow too.
            1.0
        })]);
        // Better: use asetpts matching video. Simple approach — async stretch with atempo clamped:
        cmd.args(["-async", "1"]);
    } else {
        cmd.arg("-an");
    }
    // Cleaner second pass for audio sync when stretching:
    // rebuild command properly below instead of the broken atempo stub above.
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(input)
        .args([
            "-filter:v",
            filter,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
        ]);
    if keep_audio {
        cmd.args(["-c:a", "aac", "-b:a", "128k"]);
    } else {
        cmd.arg("-an");
    }
    let status = cmd
        .arg(output)
        .status()
        .map_err(|e| format!("Could not correct recording speed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Speed correction encode failed.".into())
    }
}

fn spawn_encoder(
    ffmpeg_path: &Path,
    width: u32,
    height: u32,
    output: &Path,
    with_audio: bool,
) -> Result<Child, String> {
    let size = format!("{width}x{height}");
    let fps = format!("{TARGET_FPS:.3}");
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pixel_format",
        "rgba",
        "-video_size",
        &size,
        "-framerate",
        &fps,
        "-i",
        "pipe:0",
    ]);

    if with_audio {
        #[cfg(target_os = "linux")]
        {
            let source = linux_audio_source().unwrap_or_else(|| "default".into());
            // Record what plays on speakers/headphones (game audio).
            cmd.args(["-f", "pulse", "-i", &source]);
        }
        #[cfg(target_os = "windows")]
        {
            // Loopback of the default playback device (game audio).
            cmd.args(["-f", "wasapi", "-loopback", "1", "-i", "default"]);
        }
    }

    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "28",
        "-pix_fmt",
        "yuv420p",
    ]);

    if with_audio {
        cmd.args(["-c:a", "aac", "-b:a", "160k", "-shortest"]);
    } else {
        cmd.arg("-an");
    }

    cmd.arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())
}

fn stream_window_frames(
    pid: Pid,
    window: &Window,
    encoder: &mut Child,
    first_pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<u64, String> {
    let mut stdin = encoder
        .stdin
        .take()
        .ok_or("Could not open FFmpeg input stream.")?;

    let expected = (width as usize) * (height as usize) * 4;
    let first = if first_pixels.len() >= expected {
        &first_pixels[..expected]
    } else {
        first_pixels
    };
    stdin
        .write_all(first)
        .map_err(|e| format!("Could not write video frame: {e}"))?;
    let mut frames: u64 = 1;

    while is_pid_running(pid) {
        let loop_started = Instant::now();
        let frame = match window.capture_image() {
            Ok(frame) => frame,
            Err(_) => break,
        };
        let fw = frame.width() & !1;
        let fh = frame.height() & !1;
        if fw != width || fh != height {
            break;
        }
        let pixels = frame.as_raw();
        let slice = if pixels.len() >= expected {
            &pixels[..expected]
        } else {
            pixels
        };
        if stdin.write_all(slice).is_err() {
            break;
        }
        frames += 1;
        if let Some(status) = encoder.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err("FFmpeg exited before the game window closed.".into());
            }
            break;
        }
        if let Some(remaining) = FRAME_INTERVAL.checked_sub(loop_started.elapsed()) {
            thread::sleep(remaining);
        }
    }
    drop(stdin);
    Ok(frames)
}

#[tauri::command]
fn hunt_game_running() -> bool {
    hunt_game_pid().is_some()
}
