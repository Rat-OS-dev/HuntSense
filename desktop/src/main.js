import { invoke } from "@tauri-apps/api/core";

const status = document.querySelector("#status");
const detail = document.querySelector("#detail");

async function refresh() {
  try {
    const running = await invoke("hunt_game_running");
    status.textContent = running
      ? "Hunt: Showdown is running"
      : "Waiting for Hunt: Showdown…";
    status.classList.toggle("running", running);
    detail.textContent = running
      ? "HuntSense is recording the game window. When the game closes, the clip uploads to My Videos and the local file is deleted."
      : "Launch Hunt: Showdown while signed in. HuntSense will detect it, record the window, upload the video, then free local disk space.";
  } catch (error) {
    status.textContent = "Unable to check game status";
    detail.textContent = String(error);
  }
}

refresh();
setInterval(refresh, 3000);
