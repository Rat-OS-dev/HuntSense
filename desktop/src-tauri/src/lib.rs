#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![hunt_game_running])
        .run(tauri::generate_context!())
        .expect("error while running HuntSense Desktop");
}

#[tauri::command]
fn hunt_game_running() -> bool {
    let mut system = sysinfo::System::new_all();
    system.refresh_processes();
    system.processes().values().any(|process| {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        name == "huntgame.exe" || name == "huntgame" || name.contains("huntgame")
    })
}
