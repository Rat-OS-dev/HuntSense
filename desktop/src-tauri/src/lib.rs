use std::{thread, time::Duration};
use tauri_plugin_notification::NotificationExt;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let app_handle = app.handle().clone();

            // Keep detection running even while the remote HuntSense website is open.
            thread::spawn(move || {
                let mut was_running = false;
                loop {
                    let running = is_hunt_game_running();
                    if running != was_running {
                        let message = if running {
                            "Hunt: Showdown detected. Recording is not enabled yet."
                        } else {
                            "Hunt: Showdown is no longer running."
                        };

                        let _ = app_handle
                            .notification()
                            .builder()
                            .title("HuntSense")
                            .body(message)
                            .show();

                        was_running = running;
                    }
                    thread::sleep(Duration::from_secs(3));
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hunt_game_running])
        .run(tauri::generate_context!())
        .expect("error while running HuntSense Desktop");
}

fn is_hunt_game_running() -> bool {
    let mut system = sysinfo::System::new_all();
    system.refresh_processes();
    system.processes().values().any(|process| {
        let name = process.name().to_ascii_lowercase();
        name == "huntgame.exe" || name == "huntgame" || name.contains("huntgame")
    })
}

#[tauri::command]
fn hunt_game_running() -> bool {
    is_hunt_game_running()
}
