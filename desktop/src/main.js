import { invoke } from "@tauri-apps/api/core";
const status = document.querySelector("#status");
const detail = document.querySelector("#detail");
async function refresh() {
  try {
    const running = await invoke("hunt_game_running");
    status.textContent = running ? "Hunt: Showdown detected" : "Waiting for Hunt: Showdown…";
    status.classList.toggle("running", running);
    detail.textContent = running
      ? "The game process is running. Automatic window-only recording is not enabled in this initial build yet."
      : "Launch Hunt: Showdown and this app will detect its process.";
  } catch (error) {
    status.textContent = "Unable to check game status";
    detail.textContent = String(error);
  }
}
refresh();
setInterval(refresh, 3000);