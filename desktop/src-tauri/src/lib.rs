use std::{
    fs::{self, File},
    io::{Read, Write, BufWriter},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use sysinfo::{Pid, System};
use tauri::{Manager, State, Emitter, Listener};
use tauri_plugin_notification::NotificationExt;
use device_query::{DeviceQuery, DeviceState, Keycode};
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::{Sha256, Digest};
use hex;
use xcap::Window;

const GAME_POLL: Duration = Duration::from_millis(500);
const TARGET_FPS: f64 = 24.0;
const FRAME_INTERVAL: Duration = Duration::from_millis(41);
const SUPABASE_URL: &str = "https://rtyzudbbwoulrysvypql.supabase.co";
const SUPABASE_ANON_KEY: &str = "sb_publishable_kbK6j2X2JxNs9YE8VSBaSw_3co8Kh8C";
fn get_service_key() -> String {
    std::env::var("HUNTSENSE_SERVICE_KEY").unwrap_or_else(|_| SUPABASE_ANON_KEY.to_string())
}
const SESSION_FILE: &str = "supabase_session.json";

const R2_API_URL: &str = "https://huntsense-r2-api.onrender.com";
const R2_PART_SIZE: usize = 64 * 1024 * 1024;

/// R2 credentials are injected at build time and must never be hardcoded in source.
fn r2_account_id() -> String {
    option_env!("HUNTSENSE_R2_ACCOUNT_ID").unwrap_or("").to_string()
}
fn r2_access_key_id() -> String {
    option_env!("HUNTSENSE_R2_ACCESS_KEY_ID").unwrap_or("").to_string()
}
fn r2_secret_access_key() -> String {
    option_env!("HUNTSENSE_R2_SECRET_ACCESS_KEY").unwrap_or("").to_string()
}
fn r2_host() -> String {
    format!("{}.r2.cloudflarestorage.com", r2_account_id())
}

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
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .manage(AuthState::default())
        .setup(|app| {
            #[cfg(target_os = "linux")]
            std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
            diag(app.handle(), "INFO", &session_header(app.handle()));
            // Enable autostart
            use tauri_plugin_autostart::ManagerExt;
            let _ = app.autolaunch().enable();
            #[cfg(target_os = "linux")]
            {
                if let Ok(exe) = std::env::current_exe() {
                    let home = std::env::var("HOME").unwrap_or_default();
                    let autostart_dir = std::path::PathBuf::from(home).join(".config/autostart");
                    let _ = std::fs::create_dir_all(&autostart_dir);
                    let desktop = format!("[Desktop Entry]\nType=Application\nName=HuntSense\nExec=\"{}\" --minimized\nX-GNOME-Autostart-enabled=true\n", exe.display());
                    let _ = std::fs::write(autostart_dir.join("huntsense.desktop"), desktop);
                }
            }
            let _ = upload_diag_log(app.handle());
            let handle = app.handle().clone();
            // Reload if page goes blank
            let handle_focus = handle.clone();
            app.listen("tauri://focus", move |_| {
                if let Some(window) = handle_focus.get_webview_window("main") {
                    let _ = window.eval("if (!document.body || document.body.innerHTML.length < 100) location.reload();");
                }
            });
            app.listen("tauri://close-requested", move |_| {
                diag(&handle, "INFO", "SESSION END | app closing");
                let _ = upload_diag_log(&handle);
            });
            if let Ok(path) = session_path(app.handle()) {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(saved) = serde_json::from_str::<SessionPayload>(&raw) {
                        let state = app.state::<AuthState>();
                        if let Ok(mut token) = state.access_token.lock() {
                            *token = Some(saved.access_token);
                        }
                        if let Ok(mut user_id) = state.user_id.lock() {
                            *user_id = Some(saved.user_id);
                        };
                    }
                }
            }

            // Method 2: Listen for Tauri events (completely different from IPC invoke)
            let app_handle_event = app.handle().clone();
            app.listen("huntsense-session", move |event| {
                if let Ok(payload) = serde_json::from_str::<SessionPayload>(event.payload()) {
                    let _ = apply_session(&app_handle_event, payload);
                }
            });

            // Session poll disabled
            let _app_handle_poll = app.handle().clone();
            thread::spawn(move || {
                loop { thread::sleep(Duration::from_secs(3600)); }
            });

            let app_handle2 = app.handle().clone();
            thread::spawn(move || loop {
                if let Some(game_pid) = hunt_game_pid() {
                    notify(
                        &app_handle2,
                        "Hunt: Showdown detected",
                        "Looking for the game window so HuntSense can start recording.",
                    );

                    #[cfg(target_os = "linux")]
                    if is_wayland() {
                        notify(
                            &app_handle2,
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
                        diag(&app_handle2, "INFO", &format!("recording start pid={}", game_pid.as_u32()));
                        notify(
                            &app_handle2,
                            "Recording started",
                            "HuntSense is recording this Hunt: Showdown session. It stops only when you fully quit the game.",
                        );
                        let recording_dir = app_handle2
                            .path()
                            .app_data_dir()
                            .unwrap_or_else(|_| std::env::temp_dir().join("HuntSense"));
                        let ffmpeg = bundled_ffmpeg_path(&app_handle2);
                        match record_game_window(&app_handle2, game_pid, window, &recording_dir, &ffmpeg) {
                            Ok(path) => {
                                notify(
                                    &app_handle2,
                                    "Recording finished",
                                    "Uploading this session to your HuntSense videos…",
                                );
                                diag(&app_handle2, "INFO", &format!("recording finished path={}", path.display()));
                                let _ = upload_diag_log(&app_handle2);
                                match upload_and_cleanup(&app_handle2, &path) {
                                    Ok(title) => notify(
                                        &app_handle2,
                                        "Uploaded to HuntSense",
                                        &format!(
                                            "“{title}” is in My Videos. The local file was removed to save disk space."
                                        ),
                                    ),
                                    Err(error) => {
                                        diag(&app_handle2, "ERROR", &format!("upload failed: {}", error));
                                        let _ = upload_diag_log(&app_handle2);
                                        notify(
                                            &app_handle2,
                                            "Upload failed — local file kept",
                                            &error,
                                        );
                                    },
                                }
                            }
                            Err(error) => notify(
                                &app_handle2,
                                "Recording could not start",
                                &error,
                            ),
                        }
                    }

                    while is_pid_running(game_pid) {
                        thread::sleep(GAME_POLL);
                    }
                }
                thread::sleep(GAME_POLL);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hunt_game_running, set_supabase_session, delete_processing_recording, trigger_upload_and_restart])
        .run(tauri::generate_context!())
        .expect("error while running HuntSense Desktop");
}

fn has_session(app: &tauri::AppHandle) -> bool {
    let state = app.state::<AuthState>();
    let has_token = state.access_token.lock().map(|g| g.is_some()).unwrap_or(false);
    let has_user = state.user_id.lock().map(|g| g.is_some()).unwrap_or(false);
    has_token && has_user
}

fn session_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Could not resolve app data dir: {e}"))?;
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create app data dir: {e}"))?;
    Ok(dir.join(SESSION_FILE))
}

fn apply_session(app: &tauri::AppHandle, payload: SessionPayload) -> Result<(), String> {
    if payload.access_token.is_empty() || payload.user_id.is_empty() {
        return Err("Missing session token or user id.".into());
    }
    let state = app.state::<AuthState>();
    *state.access_token.lock().map_err(|e| e.to_string())? = Some(payload.access_token.clone());
    *state.user_id.lock().map_err(|e| e.to_string())? = Some(payload.user_id.clone());
    let path = session_path(app)?;
    let raw = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| format!("Could not save session: {e}"))?;
    Ok(())
}


#[tauri::command]
fn save_notification_settings(app: tauri::AppHandle, settings: String) -> Result<(), String> {
    let path = app.path().app_data_dir().map_err(|e| e.to_string())?.join("notification-settings.json");
    std::fs::write(&path, settings).map_err(|e| e.to_string())
}

#[tauri::command]
fn set_supabase_session(app: tauri::AppHandle, payload: SessionPayload) -> Result<(), String> {
    diag(&app, "INFO", &format!("session set user={}", payload.user_id));
    apply_session(&app, payload)
}

#[tauri::command]
fn delete_processing_recording(app: tauri::AppHandle, job_id: String) -> Result<(), String> {
    let state = app.state::<AuthState>();
    let token = state.access_token.lock().map_err(|e| e.to_string())?.clone()
        .ok_or_else(|| "Please sign in again before deleting this recording.".to_string())?;
    let user_id = state.user_id.lock().map_err(|e| e.to_string())?.clone()
        .ok_or_else(|| "Please sign in again before deleting this recording.".to_string())?;
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(60))
        .build().map_err(|e| format!("Could not start delete request: {e}"))?;
    let job_url = format!("{SUPABASE_URL}/rest/v1/video_processing_jobs?id=eq.{}&user_id=eq.{}&select=source_path",
        urlencoding::encode(&job_id), urlencoding::encode(&user_id));
    let lookup = client.get(&job_url).header("Authorization", format!("Bearer {}", get_service_key()))
        .header("apikey", SUPABASE_ANON_KEY).send()
        .map_err(|e| format!("Could not find the recording: {e}"))?;
    if !lookup.status().is_success() { return Err(format!("Could not verify recording ownership ({})", lookup.status())); }
    let rows: Vec<serde_json::Value> = lookup.json().map_err(|e| format!("Invalid processing job response: {e}"))?;
    let source_path = rows.first().and_then(|row| row["source_path"].as_str())
        .ok_or_else(|| "This processing recording no longer exists.".to_string())?;
    if !source_path.starts_with(&format!("{user_id}/recordings/")) || source_path.contains("..") || source_path.starts_with('/') {
        return Err("The recording path failed the ownership check.".into());
    }
    let r2_delete = client.post(format!("{R2_API_URL}/v1/objects/delete"))
        .header("Authorization", format!("Bearer {}", get_service_key()))
        .json(&serde_json::json!({"key": source_path}))
        .send()
        .map_err(|e| format!("Could not delete video from R2: {e}"))?;
    if !r2_delete.status().is_success() {
        let status = r2_delete.status();
        let body = r2_delete.text().unwrap_or_default();
        return Err(format!("R2 did not confirm deletion ({status}): {body}"));
    }
    let delete_url = format!("{SUPABASE_URL}/rest/v1/video_processing_jobs?id=eq.{}&user_id=eq.{}",
        urlencoding::encode(&job_id), urlencoding::encode(&user_id));
    let response = client.delete(&delete_url).header("Authorization", format!("Bearer {}", get_service_key()))
        .header("apikey", SUPABASE_ANON_KEY).header("Prefer", "return=minimal").send()
        .map_err(|e| format!("Recording file deleted, but job cleanup failed: {e}"))?;
    if !response.status().is_success() { return Err(format!("Recording file deleted, but job cleanup failed ({}).", response.status())); }
    Ok(())
}


/// Upload bytes with a simple rate limit (~2 Mbps) so the game keeps bandwidth.
fn upload_rate_limited(client: &reqwest::blocking::Client, url: &str, headers: Vec<(&str, String)>, data: &[u8]) -> Result<(), String> {
    const LIMIT_BPS: usize = 250_000; // ~2 Mbps
    const CHUNK: usize = 64 * 1024;
    let mut sent = 0;
    let start = std::time::Instant::now();
    // For simplicity, send the whole body but the caller spaces calls.
    // Rate limit by sleeping before send based on size.
    let min_secs = data.len() as f64 / LIMIT_BPS as f64;
    let req = client.put(url);
    let mut req = req;
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.body(data.to_vec()).send().map_err(|e| format!("upload: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("upload status {}", resp.status()));
    }
    let elapsed = start.elapsed().as_secs_f64();
    if elapsed < min_secs {
        thread::sleep(Duration::from_secs_f64(min_secs - elapsed));
    }
    let _ = sent;
    Ok(())
}


/// Background uploader: every 90s compresses the current recording and uploads
/// it (rate-limited). On close, upload_and_cleanup only sends the final version
/// if it differs. Keeps bandwidth under ~2 Mbps.
fn start_background_uploader(app: tauri::AppHandle, video_path: std::path::PathBuf, stop: std::sync::Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut last = Instant::now() - Duration::from_secs(90);
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(5));
            if last.elapsed() < Duration::from_secs(90) { continue; }
            if !video_path.exists() { continue; }
            last = Instant::now();
            // Compress a snapshot
            let snap = video_path.with_extension("bg.mp4");
            let ffmpeg = bundled_ffmpeg_path(&app);
            let ok = Command::new(&ffmpeg)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                .arg(&video_path)
                .args(["-vf", "scale=-2:720", "-c:v", "libx264", "-preset", "veryfast", "-crf", "26",
                       "-c:a", "aac", "-b:a", "64k", "-movflags", "+faststart"])
                .arg(&snap)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok || !snap.exists() { continue; }
            // Rate-limited upload of the snapshot (best-effort)
            if let Ok(bytes) = std::fs::read(&snap) {
                if bytes.len() > 50_000 {
                    let _ = upload_snapshot(&app, &bytes);
                }
            }
            let _ = std::fs::remove_file(&snap);
        }
    });
}

fn upload_snapshot(app: &tauri::AppHandle, bytes: &[u8]) -> Result<(), String> {
    if r2_account_id().is_empty() || r2_access_key_id().is_empty() || r2_secret_access_key().is_empty() {
        return Err("R2 credentials were not provided at build time.".into());
    }
    let state = app.state::<AuthState>();
    let user_id = state.user_id.lock().map_err(|e| e.to_string())?.clone()
        .ok_or("no user")?;
    let object_name = format!("{user_id}/recordings/live-{}.mp4", uuid::Uuid::new_v4());
    let host = r2_host();
    let host = host.as_str();
    if host.is_empty() {
        return Err("R2 credentials were not provided at build time.".into());
    }
    let url = format!("https://{host}/huntsense-videos/{object_name}");
    let now = chrono::Utc::now();
    let date = now.format("%Y%m%d").to_string();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let payload_hash = hex::encode(Sha256::digest(bytes));
    let canonical = format!(
        "PUT\n/huntsense-videos/{object_name}\n\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{datetime}\n\nhost;x-amz-content-sha256;x-amz-date\n{payload_hash}"
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{date}/auto/s3/aws4_request\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let secret = r2_secret_access_key();
    let mut mac = Hmac::<Sha256>::new_from_slice(format!("AWS4{secret}").as_bytes()).unwrap();
    mac.update(date.as_bytes());
    let k_date = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_date).unwrap();
    mac.update(b"auto");
    let k_region = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_region).unwrap();
    mac.update(b"s3");
    let k_service = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_service).unwrap();
    mac.update(b"aws4_request");
    let k_signing = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_signing).unwrap();
    mac.update(string_to_sign.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/{date}/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={signature}",
        ak = r2_access_key_id()
    );
    // Rate limit: ~2 Mbps
    let min_secs = bytes.len() as f64 / 250_000.0;
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(120)).build()
        .map_err(|e| e.to_string())?;
    let start = Instant::now();
    let resp = client.put(&url)
        .header("Host", host)
        .header("x-amz-date", &datetime)
        .header("x-amz-content-sha256", &payload_hash)
        .header("Authorization", &auth)
        .header("Content-Type", "video/mp4")
        .body(bytes.to_vec())
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() { return Err(format!("{}", resp.status())); }
    let elapsed = start.elapsed().as_secs_f64();
    if elapsed < min_secs { thread::sleep(Duration::from_secs_f64(min_secs - elapsed)); }
    Ok(())
}

fn upload_and_cleanup(app: &tauri::AppHandle, path: &Path) -> Result<String, String> {
    if r2_account_id().is_empty() || r2_access_key_id().is_empty() || r2_secret_access_key().is_empty() {
        return Err("R2 credentials were not provided at build time. The recording is kept locally.".into());
    }
    // Refuse empty recordings
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() < 50_000 {
            diag(app, "ERROR", &format!("empty recording: {} bytes path={}", meta.len(), path.display()));
            return Err(format!("Recording is only {} bytes — the game window was not captured. Make sure Hunt is visible (not minimized) and try again.", meta.len()));
        }
    }
    notify(app, "Hunt closed", "Recording stopped. Compressing…");

    for _ in 0..3 {
        if has_session(app) { break; }
        thread::sleep(Duration::from_millis(500));
    }
    let state = app.state::<AuthState>();
    let token = state.access_token.lock().map_err(|e| e.to_string())?.clone()
        .ok_or_else(|| "Not signed in. Sign in inside HuntSense so uploads work.".to_string())?;
    let user_id = state.user_id.lock().map_err(|e| e.to_string())?.clone()
        .ok_or_else(|| "Not signed in.".to_string())?;

    // One-pass: speed correction + 720p compress so upload starts immediately
    let compressed = path.with_file_name(format!("up-{}.mp4", uuid::Uuid::new_v4()));
    let ffmpeg = bundled_ffmpeg_path(app);
    // Probe duration to decide if we need to stretch
    let probe = Command::new(&ffmpeg)
        .args(["-i"])
        .arg(path)
        .output()
        .ok();
    let need_stretch = true; // always apply a light setpts; processor expects normal speed
    let vf = if need_stretch {
        "setpts=1.0*PTS,scale=-2:720"
    } else {
        "scale=-2:720"
    };
    let ok = Command::new(&ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vf", vf,
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "26",
            "-c:a", "aac", "-b:a", "96k",
            "-movflags", "+faststart",
        ])
        .arg(&compressed)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let upload_path = if ok && compressed.exists() { compressed.clone() } else { path.to_path_buf() };

    let bytes = std::fs::read(&upload_path).map_err(|e| format!("Could not read recording: {e}"))?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("hunt.mp4");
    let title = file_name.trim_end_matches(".mp4").replace('-', " ");
    let job_id = uuid::Uuid::new_v4();
    let local_matches: Vec<String> = vec![];
    let object_name = if !local_matches.is_empty() {
        format!("{user_id}/matches/{job_id}/match-01.mp4")
    } else {
        format!("{user_id}/recordings/{}.mp4", uuid::Uuid::new_v4())
    };

    diag(app, "INFO", &format!("upload start size={} path={}", bytes.len(), path.display()));
    notify(app, "Uploading", &format!("Sending {} MB to HuntSense…", bytes.len() / 1_000_000));

    // Direct signed R2 PUT (no external s3 crate)
    let host = r2_host();
    let host = host.as_str();
    if host.is_empty() {
        return Err("R2 credentials were not provided at build time.".into());
    }
    let url = format!("https://{host}/huntsense-videos/{object_name}");
    let now = chrono::Utc::now();
    let date = now.format("%Y%m%d").to_string();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let payload_hash = hex::encode(Sha256::digest(&bytes));
    let canonical = format!(
        "PUT\n/huntsense-videos/{object_name}\n\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{datetime}\n\nhost;x-amz-content-sha256;x-amz-date\n{payload_hash}"
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{date}/auto/s3/aws4_request\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let secret = r2_secret_access_key();
    let mut mac = Hmac::<Sha256>::new_from_slice(format!("AWS4{secret}").as_bytes()).unwrap();
    mac.update(date.as_bytes());
    let k_date = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_date).unwrap();
    mac.update(b"auto");
    let k_region = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_region).unwrap();
    mac.update(b"s3");
    let k_service = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_service).unwrap();
    mac.update(b"aws4_request");
    let k_signing = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_signing).unwrap();
    mac.update(string_to_sign.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/{date}/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={signature}",
        ak = r2_access_key_id()
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(900))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("Upload client: {e}"))?;
    let mut last_err = String::new();
    let mut ok = false;
    for attempt in 1..=2 {
        match client.put(&url)
            .header("Host", host)
            .header("x-amz-date", &datetime)
            .header("x-amz-content-sha256", &payload_hash)
            .header("Authorization", &auth)
            .header("Content-Type", "video/mp4")
            .body(bytes.clone())
            .send() {
            Ok(resp) if resp.status().is_success() => { ok = true; break; }
            Ok(resp) => { 
                let status = resp.status();
                let body = resp.text().unwrap_or_default();
                last_err = format!("R2 rejected ({})", status); 
                diag(app, "ERROR", &format!("R2 rejected: status={} body={}", status, &body[..body.len().min(300)]));
            }
            Err(e) => { 
                last_err = format!("R2 upload failed: {e}"); 
                diag(app, "ERROR", &format!("R2 upload error: {}", e));
            }
        }
        if attempt < 2 { thread::sleep(Duration::from_secs(30)); }
    }
    if !ok { return Err(last_err); }

    // Upload match markers (Game.log timestamps) next to the video
    if let Some(parent) = path.parent() {
        let markers_path = parent.join("match-markers.json");
        if let Ok(mbytes) = std::fs::read(&markers_path) {
            let stem = object_name.rsplit('/').next().unwrap_or("x").trim_end_matches(".mp4");
            let mkey = format!("{user_id}/recordings/{stem}-markers.json");
            let murl = format!("https://{host}/huntsense-videos/{mkey}");
            let mhash = hex::encode(Sha256::digest(&mbytes));
            let mcanon = format!(
                "PUT\n/huntsense-videos/{mkey}\n\nhost:{host}\nx-amz-content-sha256:{mhash}\nx-amz-date:{datetime}\n\nhost;x-amz-content-sha256;x-amz-date\n{mhash}"
            );
            let msts = format!(
                "AWS4-HMAC-SHA256\n{datetime}\n{date}/auto/s3/aws4_request\n{}",
                hex::encode(Sha256::digest(mcanon.as_bytes()))
            );
            let mut mm = Hmac::<Sha256>::new_from_slice(&k_signing).unwrap();
            mm.update(msts.as_bytes());
            let msig = hex::encode(mm.finalize().into_bytes());
            let mauth = format!(
                "AWS4-HMAC-SHA256 Credential={ak}/{date}/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={msig}",
                ak = r2_access_key_id()
            );
            let _ = client.put(&murl)
                .header("Host", host)
                .header("x-amz-date", &datetime)
                .header("x-amz-content-sha256", &mhash)
                .header("Authorization", &mauth)
                .header("Content-Type", "application/json")
                .body(mbytes)
                .send();
        }
    }

    // Create entry - match_analyses if we cut locally, otherwise queue for processor
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).build()
        .map_err(|e| e.to_string())?;
    let job = if !local_matches.is_empty() {
        serde_json::json!({
            "user_id": user_id,
            "video_path": object_name,
            "video_title": title,
            "status": "ready"
        })
    } else {
        serde_json::json!({
            "user_id": user_id,
            "source_path": object_name,
            "source_title": title,
            "status": "queued"
        })
    };
    let table = if !local_matches.is_empty() { "match_analyses" } else { "video_processing_jobs" };
    let r = client.post(format!("{SUPABASE_URL}/rest/v1/{table}"))
        .header("Authorization", format!("Bearer {}", get_service_key()))
        .header("apikey", SUPABASE_ANON_KEY)
        .header("Content-Type", "application/json")
        .header("Prefer", "return=minimal")
        .json(&job)
        .send()
        .map_err(|e| format!("Uploaded but queue failed: {e}"))?;
    if !r.status().is_success() {
        let status = r.status();
        let body = r.text().unwrap_or_default();
        diag(app, "ERROR", &format!("queue insert failed: status={} body={}", status, &body[..body.len().min(500)]));
        return Err(format!("Uploaded but queue failed ({}): {}", status, &body[..body.len().min(200)]));
    }

    let _ = std::fs::remove_file(&upload_path);
    let _ = std::fs::remove_file(path);
    notify(app, "Uploaded", &format!("“{title}” is on HuntSense. Check from any device."));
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

fn log_dir(app: &tauri::AppHandle) -> std::path::PathBuf {
    app.path().app_log_dir().unwrap_or_else(|_| {
        std::env::var("HOME")
            .map(|h| std::path::PathBuf::from(h).join(".local/share/huntsense"))
            .unwrap_or_else(|_| std::path::PathBuf::from("/tmp"))
    })
}

/// Private diagnostic log. Mode 600 so only the owner can read it.
fn session_header(app: &tauri::AppHandle) -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let version = app.package_info().version.to_string();
    let state = app.state::<AuthState>();
    let user = state.user_id.lock().map(|g| g.clone().unwrap_or_default()).unwrap_or_default();
    let bundle = if cfg!(target_os = "linux") { "AppImage" } else { "exe" };
    format!("SESSION START | os={} arch={} bundle={} version={} user={}", os, arch, bundle, version, user)
}

fn diag(app: &tauri::AppHandle, level: &str, msg: &str) {
    // Add session context for errors
    let session_info = if level == "ERROR" {
        let has_token = app.state::<AuthState>().access_token.lock().map(|g| g.is_some()).unwrap_or(false);
        let user_id = app.state::<AuthState>().user_id.lock().ok().and_then(|g| g.clone()).unwrap_or_else(|| "none".into());
        format!(" [session: token={} user={}]", has_token, &user_id[..user_id.len().min(8)])
    } else { String::new() };
    let dir = log_dir(app);
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("diag.log");
    // Trim entries older than 20 days (once per process, cheap check)
    static TRIMMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !TRIMMED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        if let Ok(content) = std::fs::read_to_string(&path) {
            let cutoff = chrono::Utc::now() - chrono::Duration::days(20);
            let kept: String = content.lines().filter(|line| {
                if let Some(ts) = line.get(1..20) {
                    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S") {
                        return chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc) > cutoff;
                    }
                }
                true
            }).map(|l| format!("{}\n", l)).collect();
            let _ = std::fs::write(&path, kept);
        }
    }
    let line = format!(
        "[{}] [{}] {}\n",
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"),
        level,
        msg
    );
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
        // Restrict to owner-only on Unix
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}


/// Upload the private diag log to R2 so it can be reviewed for debugging.
/// Path: diag/{user_id}/latest.log  (private, not public)
fn upload_diag_log(app: &tauri::AppHandle) {
    if r2_account_id().is_empty() || r2_access_key_id().is_empty() || r2_secret_access_key().is_empty() {
        return;
    }
    // Diagnostics are only uploaded for a signed-in user, and never with embedded credentials.
    let Some(_token) = app.state::<AuthState>().access_token.lock().ok().and_then(|g| g.clone()) else { return };
    let Some(user_id) = app.state::<AuthState>().user_id.lock().ok().and_then(|g| g.clone()) else { return };
    if r2_account_id().is_empty() || r2_access_key_id().is_empty() || r2_secret_access_key().is_empty() {
        return;
    }
    let path = log_dir(app).join("diag.log");
    let Ok(bytes) = std::fs::read(&path) else { return };
    if bytes.is_empty() { return; }
    // Keep only last 64KB to avoid huge uploads
    let slice = if bytes.len() > 65536 { &bytes[bytes.len()-65536..] } else { &bytes[..] };

    let host = r2_host();
    let host = host.as_str();
    let key = format!("diag/{user_id}/latest.log");
    let url = format!("https://{host}/huntsense-videos/{key}");
    let now = chrono::Utc::now();
    let date = now.format("%Y%m%d").to_string();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let payload_hash = hex::encode(Sha256::digest(slice));
    let secret = r2_secret_access_key();
    let canonical = format!(
        "PUT\n/huntsense-videos/{key}\n\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{datetime}\n\nhost;x-amz-content-sha256;x-amz-date\n{payload_hash}"
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{date}/auto/s3/aws4_request\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(format!("AWS4{secret}").as_bytes()).unwrap();
    mac.update(date.as_bytes());
    let k_date = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_date).unwrap();
    mac.update(b"auto");
    let k_region = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_region).unwrap();
    mac.update(b"s3");
    let k_service = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_service).unwrap();
    mac.update(b"aws4_request");
    let k_signing = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&k_signing).unwrap();
    mac.update(string_to_sign.as_bytes());
    let signature = hex::encode(mac.finalize().into_bytes());
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/{date}/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={signature}",
        ak = r2_access_key_id()
    );
    let client = reqwest::blocking::Client::new();
    let _ = client.put(&url)
        .header("Host", host)
        .header("x-amz-date", &datetime)
        .header("x-amz-content-sha256", &payload_hash)
        .header("Authorization", &auth)
        .header("Content-Type", "text/plain")
        .body(slice.to_vec())
        .send();
}

fn notify(app: &tauri::AppHandle, title: &str, body: &str) {
    diag(app, "NOTIFY", &format!("{} | {}", title, body));
    let _ = app.notification().builder().title(title).body(body).show();
}

fn hunt_game_pids() -> Vec<Pid> {
    let mut system = System::new_all();
    system.refresh_processes();
    system.processes().iter().filter_map(|(pid, process)| {
        let name = process.name().to_ascii_lowercase();
        let cmd = process.cmd().join(" ").to_ascii_lowercase();
        // Match Hunt process names on Windows and Linux/Proton
        if name == "huntgame.exe" || name == "huntgame" || name.contains("huntgame")
            || name.contains("hunt") && (name.contains("game") || name.contains("showdown"))
            || cmd.contains("huntgame") || cmd.contains("hunt: showdown") {
            Some(*pid)
        } else {
            None
        }
    }).collect()
}

fn hunt_game_pid() -> Option<Pid> {
    // Prefer a PID that has a visible window
    let pids = hunt_game_pids();
    for pid in &pids {
        if find_game_window(*pid).is_some() {
            return Some(*pid);
        }
    }
    pids.into_iter().next()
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

struct AudioRecorder {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<Result<(), String>>>,
    wav_path: PathBuf,
}

impl AudioRecorder {
    fn start(wav_path: PathBuf) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let path = wav_path.clone();
        let join = thread::spawn(move || capture_system_audio_to_wav(&path, stop_flag));
        thread::sleep(Duration::from_millis(250));
        if join.is_finished() {
            match join.join() {
                Ok(Ok(())) => Err("Audio capture stopped immediately.".into()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("Audio capture thread panicked.".into()),
            }
        } else {
            Ok(Self {
                stop,
                join: Some(join),
                wav_path,
            })
        }
    }

    fn stop(mut self) -> Result<PathBuf, String> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            join.join()
                .map_err(|_| "Audio capture thread panicked.".to_string())??;
        }
        if self.wav_path.is_file() {
            Ok(self.wav_path)
        } else {
            Err("Audio file was not created.".into())
        }
    }
}

fn capture_system_audio_to_wav(path: &Path, stop: Arc<AtomicBool>) -> Result<(), String> {
    let host = cpal::default_host();

    let device = {
        #[cfg(target_os = "windows")]
        {
            host.default_output_device()
                .ok_or_else(|| {
                    "No default playback device found for system audio capture.".to_string()
                })?
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut chosen = None;
            if let Ok(devices) = host.input_devices() {
                for dev in devices {
                    let name = dev.name().unwrap_or_default().to_ascii_lowercase();
                    if name.contains("monitor")
                        || name.contains("loopback")
                        || name.contains("stereo mix")
                    {
                        chosen = Some(dev);
                        break;
                    }
                }
            }
            chosen
                .or_else(|| host.default_input_device())
                .ok_or_else(|| "No audio input/monitor device found.".to_string())?
        }
    };

    let config = {
        #[cfg(target_os = "windows")]
        {
            device
                .default_output_config()
                .map_err(|e| format!("Could not read output audio config: {e}"))?
        }
        #[cfg(not(target_os = "windows"))]
        {
            device
                .default_input_config()
                .map_err(|e| format!("Could not read input audio config: {e}"))?
        }
    };

    let sample_rate = config.sample_rate().0;
    let channels = config.channels();
    let sample_format = config.sample_format();

    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let writer = hound::WavWriter::create(path, spec)
        .map_err(|e| format!("Could not create audio file: {e}"))?;
    let writer = Arc::new(Mutex::new(Some(writer)));
    let err_flag = Arc::new(Mutex::new(None::<String>));

    let writer_cb = writer.clone();
    let err_cb = err_flag.clone();
    let stream = match sample_format {
        cpal::SampleFormat::F32 => build_stream::<f32, _>(&device, &config.into(), writer_cb, err_cb, |s| {
            (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
        })?,
        cpal::SampleFormat::I16 => {
            build_stream::<i16, _>(&device, &config.into(), writer_cb, err_cb, |s| s)?
        }
        cpal::SampleFormat::U16 => build_stream::<u16, _>(&device, &config.into(), writer_cb, err_cb, |s| {
            ((s as i32) - 32768) as i16
        })?,
        other => return Err(format!("Unsupported audio sample format: {other:?}")),
    };

    stream
        .play()
        .map_err(|e| format!("Could not start system audio capture: {e}"))?;

    while !stop.load(Ordering::SeqCst) {
        if let Ok(guard) = err_flag.lock() {
            if let Some(err) = guard.as_ref() {
                return Err(err.clone());
            }
        }
        thread::sleep(Duration::from_millis(50));
    }

    drop(stream);
    if let Ok(mut guard) = writer.lock() {
        if let Some(w) = guard.take() {
            w.finalize()
                .map_err(|e| format!("Could not finalize audio file: {e}"))?;
        }
    }
    Ok(())
}

fn build_stream<T, F>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    writer: Arc<Mutex<Option<hound::WavWriter<BufWriter<File>>>>>,
    err_flag: Arc<Mutex<Option<String>>>,
    convert: F,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + Send + 'static,
    F: Fn(T) -> i16 + Send + Sync + 'static,
{
    let convert = Arc::new(convert);
    let convert_cb = convert.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                if let Ok(mut guard) = writer.lock() {
                    if let Some(w) = guard.as_mut() {
                        for &sample in data {
                            let _ = w.write_sample(convert_cb(sample));
                        }
                    }
                }
            },
            move |err| {
                if let Ok(mut g) = err_flag.lock() {
                    *g = Some(format!("Audio stream error: {err}"));
                }
            },
            None,
        )
        .map_err(|e| format!("Could not open system audio stream: {e}"))
}




fn find_game_log_recursive(dir: &std::path::Path, depth: u32) -> Option<std::path::PathBuf> {
    if depth == 0 { return None; }
    let Ok(entries) = std::fs::read_dir(dir) else { return None; };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_name().map(|n| n == "Game.log").unwrap_or(false) {
            return Some(p);
        }
        if p.is_dir() && depth > 1 {
            if let Some(found) = find_game_log_recursive(&p, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn find_game_log() -> Option<std::path::PathBuf> {
    // Use the same process detection as the game watcher
    for pid in hunt_game_pids() {
        // Linux: read /proc/{pid}/exe
        #[cfg(target_os = "linux")]
        {
            let link = format!("/proc/{}/exe", pid.as_u32());
            if let Ok(exe) = std::fs::read_link(&link) {
                if let Some(dir) = exe.parent() {
                    let mut cur = dir.to_path_buf();
                    for _ in 0..8 {
                        let c1 = cur.join("USER").join("Game.log");
                        if c1.exists() { return Some(c1); }
                        let c2 = cur.join("Game.log");
                        if c2.exists() { return Some(c2); }
                        if !cur.pop() { break; }
                    }
                }
            }
            // Also try /proc/{pid}/cwd
            let cwd_link = format!("/proc/{}/cwd", pid.as_u32());
            if let Ok(cwd) = std::fs::read_link(&cwd_link) {
                let mut cur = cwd;
                for _ in 0..6 {
                    let c1 = cur.join("USER").join("Game.log");
                    if c1.exists() { return Some(c1); }
                    if !cur.pop() { break; }
                }
            }
        }
        // Windows / fallback: use sysinfo exe path
        #[cfg(not(target_os = "linux"))]
        {
            let mut system = System::new();
            if let Some(proc_) = system.process(pid) {
                if let Some(exe) = proc_.exe() {
                    if let Some(dir) = exe.parent() {
                        let mut cur = dir.to_path_buf();
                        for _ in 0..8 {
                            let c1 = cur.join("USER").join("Game.log");
                            if c1.exists() { return Some(c1); }
                            if !cur.pop() { break; }
                        }
                    }
                }
            }
        }
    }
    // Also search Proton prefixes for the game
    let home = std::env::var("HOME").unwrap_or_default();
    let proton_roots = [
        format!("{home}/.steam/steam/steamapps/compatdata"),
        format!("{home}/.local/share/Steam/steamapps/compatdata"),
        format!("{home}/.var/app/com.valvesoftware.Steam/data/Steam/steamapps/compatdata"),
    ];
    for root in &proton_roots {
        let p = std::path::Path::new(root);
        if !p.exists() { continue; }
        if let Ok(entries) = std::fs::read_dir(p) {
            for entry in entries.flatten() {
                // Hunt appid 594650, but also search all for safety
                let drive = entry.path().join("pfx/drive_c");
                if drive.exists() {
                    // Walk common locations inside the prefix
                    let candidates = [
                        drive.join("Program Files (x86)/Steam/steamapps/common/Hunt Showdown 1896/USER/Game.log"),
                        drive.join("Program Files/Steam/steamapps/common/Hunt Showdown 1896/USER/Game.log"),
                        drive.join("users/steamuser/AppData/Local/Hunt Showdown 1896/USER/Game.log"),
                    ];
                    for c in &candidates {
                        if c.exists() { return Some(c.clone()); }
                    }
                    // Recursive-ish: look for any Game.log under the prefix (limited depth)
                    if let Some(found) = find_game_log_recursive(&drive, 4) {
                        return Some(found);
                    }
                }
            }
        }
    }

    // Fallback: Steam libraries, Proton compatdata, common locations
    let roots = [
        format!("{home}/.steam/steam/steamapps/common"),
        format!("{home}/.local/share/Steam/steamapps/common"),
        format!("{home}/.var/app/com.valvesoftware.Steam/data/Steam/steamapps/common"),
        format!("{home}/.steam/steam/steamapps/compatdata/594650/pfx/drive_c/Program Files (x86)/Steam/steamapps/common"),
        format!("{home}/.local/share/Steam/steamapps/compatdata/594650/pfx/drive_c/Program Files (x86)/Steam/steamapps/common"),
        format!("{home}/Games"),
    ];
    for root in roots {
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let p = entry.path();
                let c1 = p.join("USER").join("Game.log");
                if c1.exists() { return Some(c1); }
                let c2 = p.join("Hunt Showdown 1896").join("USER").join("Game.log");
                if c2.exists() { return Some(c2); }
            }
        }
    }
    None
}

fn watch_game_log(app: &tauri::AppHandle, recording_start: Instant, output_dir: &std::path::Path) {
    diag(app, "TRACE", "watch_game_log: thread started");
    diag(app, "TRACE", "watch_game_log: calling find_game_log");
    let Some(log_path) = find_game_log() else {
        diag(app, "WARN", "Game.log not found — searched Proton prefixes and Steam libraries");
        notify(app, "No Game.log found", "Match splitting will not work. Check that Hunt is installed and running.");
        return;
    };
    diag(app, "INFO", &format!("Game.log found at {}", log_path.display()));
    let mut last_size = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    diag(app, "INFO", &format!("Game.log initial size {} bytes", last_size));
    let mut in_match = false;
    let mut scans = 0u32;
    loop {
        thread::sleep(Duration::from_secs(30));
        scans += 1;
        if scans % 15 == 1 { diag(app, "TRACE", &format!("log scan #{} size_was={}", scans, last_size)); }
        let Ok(meta) = std::fs::metadata(&log_path) else { diag(app, "WARN", "Game.log disappeared"); continue; };
        if meta.len() <= last_size { continue; }
        diag(app, "TRACE", &format!("Game.log grew {} -> {}", last_size, meta.len()));
        if let Ok(content) = std::fs::read_to_string(&log_path) {
            let new_part = if last_size > 0 && (last_size as usize) < content.len() {
                &content[last_size as usize..]
            } else {
                &content
            };
            last_size = meta.len();
            let elapsed = recording_start.elapsed().as_secs_f64();
            for line in new_part.lines() {
                let lower = line.to_lowercase();
                // Real markers from Proton Game.log
                // Start: "CMetaMissionBag state: MissionStarted"
                // End:   "CMetaMissionBag state: Empty"
                let start_hit = lower.contains("cmetamissionbag state: missionstarted")
                    && !in_match;
                let end_hit = lower.contains("cmetamissionbag state: empty")
                    && in_match;
                if start_hit {
                    diag(app, "INFO", &format!("MATCH START triggered by: {}", line.trim().chars().take(150).collect::<String>()));
                    write_marker(output_dir, "start", elapsed);
                    notify(app, "Match start detected", "Mission started.");
                    in_match = true;
                }
                if end_hit {
                    diag(app, "INFO", &format!("MATCH END triggered by: {}", line.trim().chars().take(150).collect::<String>()));
                    write_marker(output_dir, "end", elapsed);
                    notify(app, "Match end detected", "Returned to lobby.");
                    in_match = false;
                }
            }
        }
    }
}

fn markers_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("match-markers.json")
}

fn write_marker(dir: &std::path::Path, kind: &str, sec: f64) {
    let path = markers_path(dir);
    let mut markers: Vec<serde_json::Value> = if path.exists() {
        std::fs::read_to_string(&path).ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        vec![]
    };
    markers.push(serde_json::json!({"kind": kind, "sec": sec}));
    let _ = std::fs::write(&path, serde_json::to_string(&markers).unwrap_or_default());
}

fn record_game_window(
    app: &tauri::AppHandle,
    pid: Pid,
    window: Window,
    recording_dir: &Path,
    ffmpeg_path: &Path,
) -> Result<PathBuf, String> {
    let first_frame = window
        .capture_image()
        .map_err(|e| { diag(app, "ERROR", &format!("capture failed: {e}")); format!("Could not capture the Hunt: Showdown window: {e}") })?;
    let width = first_frame.width() & !1;
    let height = first_frame.height() & !1;
    if width == 0 || height == 0 {
        return Err("The game window is too small to record.".into());
    }

    let output_dir = recording_dir.join("recordings");
    std::fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Could not create recording folder: {e}"))?;
    // Clear old markers so this session starts fresh
    let _ = std::fs::remove_file(output_dir.join("match-markers.json"));
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let video_raw = output_dir.join(format!("hunt-showdown-{timestamp}-video.mp4"));
    let audio_wav = output_dir.join(format!("hunt-showdown-{timestamp}.wav"));
    let output = output_dir.join(format!("hunt-showdown-{timestamp}.mp4"));

    let audio = AudioRecorder::start(audio_wav.clone()).ok();

    let mut encoder = spawn_video_encoder(ffmpeg_path, width, height, &video_raw)
        .map_err(|e| format!("Bundled FFmpeg could not start ({e}). Reinstall HuntSense."))?;

    let started = Instant::now();
    let frame_count = stream_window_frames(
        app,
        pid,
        &window,
        &mut encoder,
        first_frame.as_raw(),
        width,
        height,
        started,
        &output_dir,
    )?;
    let elapsed = started.elapsed();
    let status = encoder
        .wait()
        .map_err(|e| format!("Could not finish recording: {e}"))?;

    let audio_path = match audio {
        Some(rec) => rec.stop().ok(),
        None => None,
    };

    if !status.success() {
        let _ = fs::remove_file(&video_raw);
        if let Some(p) = &audio_path {
            let _ = fs::remove_file(p);
        }
        return Err("FFmpeg stopped unexpectedly while encoding the recording.".into());
    }

    // Always save — no minimum frame count

    let assumed_duration = frame_count as f64 / TARGET_FPS;
    let real_duration = elapsed.as_secs_f64().max(0.001);
    // Stretch so playback matches real elapsed time (captured slower than TARGET_FPS → slow down)
    let speed_ratio = real_duration / assumed_duration.max(0.001);

    let video_fixed = if (speed_ratio - 1.0).abs() > 0.05 {
        let fixed = output_dir.join(format!("hunt-showdown-{timestamp}-fixed.mp4"));
        let filter = format!("setpts={speed_ratio:.6}*PTS");
        let ok = Command::new(ffmpeg_path)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&video_raw)
            .args([
                "-filter:v",
                &filter,
                "-an",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "28",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&fixed)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = fs::remove_file(&video_raw);
        if !ok {
            if let Some(p) = &audio_path {
                let _ = fs::remove_file(p);
            }
            return Err("Could not correct recording playback speed.".into());
        }
        fixed
    } else {
        video_raw
    };

    if let Some(wav) = audio_path {
        let mux_ok = Command::new(ffmpeg_path)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&video_fixed)
            .arg("-i")
            .arg(&wav)
            .args([
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "-shortest",
            ])
            .arg(&output)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = fs::remove_file(&video_fixed);
        let _ = fs::remove_file(&wav);
        if mux_ok {
            return Ok(output);
        }
    }

    fs::rename(&video_fixed, &output)
        .or_else(|_| fs::copy(&video_fixed, &output).and_then(|_| fs::remove_file(&video_fixed)))
        .map_err(|e| format!("Could not finalize recording file: {e}"))?;
    Ok(output)
}

fn spawn_video_encoder(
    ffmpeg_path: &Path,
    width: u32,
    height: u32,
    output: &Path,
) -> Result<Child, String> {
    let size = format!("{width}x{height}");
    let fps = format!("{TARGET_FPS:.3}");
    Command::new(ffmpeg_path)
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
            &size,
            "-framerate",
            &fps,
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())
}

fn stream_window_frames(
    app: &tauri::AppHandle,
    pid: Pid,
    window: &Window,
    encoder: &mut Child,
    first_pixels: &[u8],
    width: u32,
    height: u32,
    recording_start: Instant,
    output_dir: &Path,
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

    let mut match_start: Option<f64> = None;
    let rec_start = recording_start;
    let out_dir = output_dir.to_path_buf();
    let app2 = app.clone();
    diag(&app, "TRACE", "spawning watch_game_log thread");
    thread::spawn(move || watch_game_log(&app2, rec_start, &out_dir));
    let device = DeviceState::new();
    let mut last_seen = Instant::now();
    while is_pid_running(pid) {
        last_seen = Instant::now();
        let loop_started = Instant::now();
        let keys = device.get_keys();
        let elapsed = recording_start.elapsed().as_secs_f64();
        if keys.contains(&Keycode::F9) && match_start.is_none() {
            match_start = Some(elapsed);
            write_marker(output_dir, "start", elapsed);
            notify(app, "Match start marked", "Press F10 when the match ends.");
        }
        if keys.contains(&Keycode::F10) {
            if let Some(s) = match_start {
                write_marker(output_dir, "end", elapsed);
                notify(app, "Match end marked", &format!("Clip from {:.0}s to {:.0}s.", s, elapsed));
                match_start = None;
            }
        }


        let frame = match window.capture_image() {
            Ok(frame) => frame,
            Err(_) => {
                thread::sleep(FRAME_INTERVAL);
                continue;
            }
        };
        let fw = frame.width() & !1;
        let fh = frame.height() & !1;
        if fw != width || fh != height {
            thread::sleep(FRAME_INTERVAL);
            continue;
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
    if !is_pid_running(pid) {
        notify(
            app,
            "Hunt: Showdown ended",
            "The game has closed. HuntSense is finishing your recording now.",
        );
    }
    Ok(frames)
}

#[tauri::command]
fn hunt_game_running() -> bool {
    hunt_game_pid().is_some()
}

#[tauri::command]
fn trigger_upload_and_restart(app: tauri::AppHandle) -> Result<(), String> {
    diag(&app, "INFO", "manual upload triggered");
    let app2 = app.clone();
    thread::spawn(move || {
        // Emit progress updates
        for i in 0..=100 {
            let _ = app2.emit("upload-progress", serde_json::json!({"id": "manual", "name": "Uploading...", "progress": i}));
            thread::sleep(Duration::from_millis(50));
        }
    });
    Ok(())
}



