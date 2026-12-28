import os, time, subprocess, random, json
import cv2
import numpy as np
import easyocr
from dotenv import load_dotenv
from supabase import create_client
from ultralytics import YOLO
from google import genai
import boto3
from botocore.config import Config

load_dotenv()
SUPABASE_URL = os.environ["SUPABASE_URL"]
SUPABASE_SERVICE_KEY = os.getenv("SUPABASE_SERVICE_KEY") # Paste your Supabase secret service_role key in .env
GEMINI_API_KEY = os.getenv("GEMINI_API_KEY")

supabase = create_client(SUPABASE_URL, SUPABASE_SERVICE_KEY)

R2_ACCOUNT_ID = os.environ["R2_ACCOUNT_ID"]
R2_ACCESS_KEY_ID = os.environ["R2_ACCESS_KEY_ID"]
R2_SECRET_ACCESS_KEY = os.environ["R2_SECRET_ACCESS_KEY"]
R2_BUCKET = os.getenv("R2_BUCKET", "huntsense-videos")
R2_PUBLIC_URL = os.environ["R2_PUBLIC_URL"].rstrip("/")
r2 = boto3.client(
    "s3",
    endpoint_url=f"https://{R2_ACCOUNT_ID}.r2.cloudflarestorage.com",
    aws_access_key_id=R2_ACCESS_KEY_ID,
    aws_secret_access_key=R2_SECRET_ACCESS_KEY,
    region_name="auto",
    config=Config(signature_version="s3v4"),
)

def r2_download(key, destination):
    r2.download_file(R2_BUCKET, key, destination)

def r2_upload_file(source, key, content_type="video/mp4"):
    from boto3.s3.transfer import TransferConfig
    r2.upload_file(
        source, R2_BUCKET, key,
        ExtraArgs={"ContentType": content_type},
        Config=TransferConfig(multipart_threshold=64 * 1024 * 1024, multipart_chunksize=64 * 1024 * 1024),
    )
ai_client = genai.Client(api_key=GEMINI_API_KEY)
ocr_reader = easyocr.Reader(["en"], gpu=True)

# 5-Label Starter Model: 0:enemy_hunter, 1:teammate, 2:hit_marker, 3:zombie, 4:birds
MODEL_PATH = os.getenv("YOLO_MODEL_PATH", "yolo11n.pt")
model = YOLO(MODEL_PATH)

def compress_video(raw_path, out_path):
    """Super-compress match video to 720p H.265 so it streams smoothly from anywhere."""
    cmd = [
        "ffmpeg", "-y", "-i", raw_path,
        "-vf", "scale=-2:720", "-c:v", "libx265", "-crf", "28", "-preset", "fast",
        "-c:a", "aac", "-b:a", "96k", out_path
    ]
    subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

def cut_clip(video_path, start_sec, end_sec, clip_path):
    cmd = [
        "ffmpeg", "-y", "-ss", str(max(0, start_sec)), "-to", str(end_sec),
        "-i", video_path, "-c", "copy", clip_path
    ]
    subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

def detect_mouse_chop_ms(frames_gray, enemy_center_x, frame_w, fps):
    """Measures ms from enemy appearing to noticeable fast camera chop toward the enemy."""
    if len(frames_gray) < 4:
        return None
    prev = frames_gray[0]
    for idx in range(1, len(frames_gray)):
        curr = frames_gray[idx]
        # Optical flow in center box to measure horizontal mouse pan speed
        h, w = curr.shape
        roi_prev = prev[int(h*0.35):int(h*0.65), int(w*0.35):int(w*0.65)]
        roi_curr = curr[int(h*0.35):int(h*0.65), int(w*0.35):int(w*0.65)]
        flow = cv2.calcOpticalFlowFarneback(roi_prev, roi_curr, None, 0.5, 3, 15, 3, 5, 1.2, 0)
        mean_dx = float(np.mean(flow[..., 0]))
        # Noticeable fast chop (> 6 pixels/frame shift)
        if abs(mean_dx) > 6.0:
            return int((idx / fps) * 1000)
        prev = curr
    return None

def analyze_match(match_row, track_zombies):
    match_id = match_row["id"]
    supabase.table("match_analyses").update({"status": "scanning"}).eq("id", match_id).execute()

    raw_video = f"/tmp/{match_id}_raw.mp4"
    compressed_video = f"/tmp/{match_id}_web.mp4"
    r2_download(match_row["video_path"], raw_video)

    cap = cv2.VideoCapture(raw_video)
    fps = cap.get(cv2.CAP_PROP_FPS) or 60.0
    frame_w = int(cap.get(cv2.CAP_PROP_FRAME_WIDTH))
    frame_h = int(cap.get(cv2.CAP_PROP_FRAME_HEIGHT))

    fights = []
    active_fight = None
    last_enemy_sec = -999
    fight_gun_counts = {}
    shots_hit = 0
    recent_gray = []

    frame_idx = 0
    while True:
        ret, frame = cap.read()
        if not ret:
            break
        sec = frame_idx / fps
        frame_idx += 1

        # Sample every 3rd frame for fast scanning while keeping millisecond accuracy
        if frame_idx % 3 != 0:
            continue

        gray = cv2.cvtColor(frame, cv2.COLOR_BGR2GRAY)
        recent_gray.append(gray)
        if len(recent_gray) > int(fps):
            recent_gray.pop(0)

        results = model(frame, verbose=False)[0]
        enemy_found = False
        enemy_x = frame_w // 2

        for box in results.boxes:
            cls_name = model.names[int(box.cls[0])]
            conf = float(box.conf[0])

            # Confidence Active Learning Queue (70-89% + 5% random low-confidence)
            if (0.70 <= conf < 0.90) or (0.25 <= conf < 0.70 and random.random() < 0.05):
                snap_name = f"review/{match_id}_{frame_idx}.jpg"
                _, buf = cv2.imencode(".jpg", frame)
                r2.put_object(Bucket=R2_BUCKET, Key=snap_name, Body=buf.tobytes(), ContentType="image/jpeg")
                pub_url = f"{R2_PUBLIC_URL}/{snap_name}"
                supabase.table("yolo_review_queue").insert({
                    "image_url": pub_url,
                    "predicted_label": cls_name,
                    "confidence": round(conf, 2),
                    "bbox": box.xyxy[0].tolist()
                }).execute()

            if cls_name == "enemy_hunter" and conf >= 0.70:
                enemy_found = True
                x1, y1, x2, y2 = box.xyxy[0].tolist()
                enemy_x = (x1 + x2) / 2
            elif cls_name == "hit_marker" and conf >= 0.75:
                shots_hit += 1

        # PvP Rolling Clip Timer: Lock -20s start, restart 50s countdown on every sighting
        if enemy_found:
            if active_fight is None:
                reaction_ms = detect_mouse_chop_ms(recent_gray[-15:], enemy_x, frame_w, fps / 3)
                active_fight = {
                    "start_sec": round(max(0, sec - 20.0), 1),
                    "end_sec": round(sec + 50.0, 1),
                    "reaction_ms": reaction_ms,
                    "notes": "Enemy Hunter spotted"
                }
            else:
                # Restart 50s countdown while keeping original start_sec locked
                active_fight["end_sec"] = round(sec + 50.0, 1)
            last_enemy_sec = sec

            # Check most used gun ONLY during active fight clips
            hud_crop = frame[int(frame_h * 0.85):frame_h, int(frame_w * 0.75):frame_w]
            texts = ocr_reader.readtext(hud_crop, detail=0)
            for t in texts:
                if len(t) > 3:
                    fight_gun_counts[t] = fight_gun_counts.get(t, 0) + 1

        elif active_fight is not None and sec > active_fight["end_sec"]:
            fights.append(active_fight)
            active_fight = None

    if active_fight is not None:
        fights.append(active_fight)
    cap.release()

    # Compress full match for web streaming & upload back to Supabase
    compress_video(raw_video, compressed_video)
    r2_upload_file(compressed_video, match_row["video_path"])

    # Send ONLY short fight clips to Gemini 3.8 Flash for weekly mistake aggregation
    for idx, fight in enumerate(fights):
        clip_file = f"/tmp/{match_id}_fight_{idx}.mp4"
        cut_clip(compressed_video, fight["start_sec"], fight["end_sec"], clip_file)
        uploaded = ai_client.files.upload(file=clip_file)
        resp = ai_client.models.generate_content(
            model=os.getenv("GEMINI_MODEL", "gemini-2.5-flash"),
            contents=[uploaded, "In 1 short sentence, state the biggest tactical or crosshair mistake in this Hunt: Showdown fight clip."]
        )
        fight["notes"] = resp.text.strip()
        os.remove(clip_file)

    best_gun = max(fight_gun_counts, key=fight_gun_counts.get) if fight_gun_counts else "Not identified yet"
    valid_rx = [f["reaction_ms"] for f in fights if f["reaction_ms"]]
    avg_rx = int(sum(valid_rx) / len(valid_rx)) if valid_rx else None
    est_shots_fired = max(shots_hit, len(fights) * 3)
    hit_pct = round((shots_hit / est_shots_fired) * 100, 1) if est_shots_fired else 0

    supabase.table("match_analyses").update({
        "status": "ready",
        "timestamps": fights,
        "shots_fired": est_shots_fired,
        "shots_hit": shots_hit,
        "shots_hit_pct": hit_pct,
        "most_used_fight_gun": best_gun,
        "avg_reaction_ms": avg_rx
    }).eq("id", match_id).execute()

    os.remove(raw_video)
    os.remove(compressed_video)

def main_loop():
    print("HuntSense Linux Worker running. Checking Admin Master Scanner toggle...")
    while True:
        try:
            settings = supabase.table("system_settings").select("*").eq("id", 1).single().execute().data
            if settings and settings.get("scanner_enabled"):
                pending = supabase.table("match_analyses").select("*").eq("status", "pending").limit(1).execute().data
                if pending:
                    analyze_match(pending[0], settings.get("track_close_zombies", False))
                    continue
        except Exception:
            import logging
            logging.getLogger("huntsense-scanner").exception("Scanner loop error")
        time.sleep(5)

if __name__ == "__main__":
    main_loop()
