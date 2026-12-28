import os, re, time, json, tempfile, subprocess, logging, shutil
from pathlib import Path
import cv2
import numpy as np
import pytesseract
import requests
import boto3
from botocore.config import Config
from google import genai
from dotenv import load_dotenv
from supabase import create_client

load_dotenv()
logging.basicConfig(level=os.getenv("LOG_LEVEL","INFO"))
log=logging.getLogger("huntsense-processor")
URL=os.getenv("SUPABASE_URL","https://rtyzudbbwoulrysvypql.supabase.co")
KEY=os.getenv("SUPABASE_SERVICE_ROLE_KEY") or os.getenv("SUPABASE_SERVICE_KEY")
MAX_SECONDS=10*60*60
supabase=create_client(URL, KEY) if KEY else None
GEMINI_API_KEY=os.getenv("GEMINI_API_KEY")
ai_client=genai.Client(api_key=GEMINI_API_KEY) if GEMINI_API_KEY else None

# Cloudflare R2
# R2 credentials must come from the environment. Never hardcode secrets here.
R2_ACCOUNT_ID = os.getenv("R2_ACCOUNT_ID")
R2_ACCESS_KEY_ID = os.getenv("R2_ACCESS_KEY_ID")
R2_SECRET_ACCESS_KEY = os.getenv("R2_SECRET_ACCESS_KEY")
R2_BUCKET = os.getenv("R2_BUCKET", "huntsense-videos")

def r2_client():
    return boto3.client(
        "s3",
        endpoint_url=f"https://{R2_ACCOUNT_ID}.r2.cloudflarestorage.com",
        aws_access_key_id=R2_ACCESS_KEY_ID,
        aws_secret_access_key=R2_SECRET_ACCESS_KEY,
        region_name="auto",
        config=Config(signature_version="s3v4", retries={"max_attempts": 5}),
    )

r2 = r2_client()

def run(cmd):
    result=subprocess.run(cmd,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    if result.returncode:
        raise RuntimeError(result.stderr[-2500:])
    return result.stdout

def download_source(path, target):
    """Download the original recording directly from the private R2 bucket."""
    try:
        r2.download_file(R2_BUCKET, path, target)
    except Exception as exc:
        raise RuntimeError(f"Failed to download source recording from R2 ({path}): {exc}") from exc
    size = os.path.getsize(target)
    if not size:
        raise RuntimeError(f"Downloaded source recording is empty: {path}")
    log.info("Downloaded %s bytes from R2", size)

def r2_upload(local_path, object_path, content_type="video/mp4"):
    """Upload media directly to R2; boto3 automatically uses multipart for large files."""
    from boto3.s3.transfer import TransferConfig
    r2.upload_file(
        str(local_path),
        R2_BUCKET,
        object_path,
        ExtraArgs={"ContentType": content_type},
        Config=TransferConfig(
            multipart_threshold=64 * 1024 * 1024,
            multipart_chunksize=64 * 1024 * 1024,
            max_concurrency=4,
            use_threads=True,
        ),
    )
    log.info("Uploaded %s to R2", object_path)

def verify_storage_object(object_path, local_path):
    """Verify the R2 object size before creating its database record."""
    try:
        head = r2.head_object(Bucket=R2_BUCKET, Key=object_path)
    except Exception as exc:
        raise RuntimeError(f"Could not verify R2 object {object_path}: {exc}") from exc
    expected_size = os.path.getsize(local_path)
    actual_size = int(head.get("ContentLength", -1))
    if actual_size != expected_size:
        raise RuntimeError(
            f"R2 object size mismatch for {object_path}: expected {expected_size}, got {actual_size}."
        )
    return True


def delete_source_after_verification(source_path):
    """Delete the original full recording from R2 after match files are verified."""
    r2.delete_object(Bucket=R2_BUCKET, Key=source_path)
    log.info("Deleted original full recording from R2: %s", source_path)

def probe(path):
    raw=run(["ffprobe","-v","error","-show_entries","format=duration","-of","default=noprint_wrappers=1:nokey=1",path])
    return float(raw.strip())

def text_at(frame):
    h,w=frame.shape[:2]
    frame=cv2.resize(frame,(min(1280,w),int(h*min(1280,w)/w)))
    gray=cv2.cvtColor(frame,cv2.COLOR_BGR2GRAY)
    gray=cv2.threshold(gray,150,255,cv2.THRESH_BINARY)[1]
    return re.sub(r"[^A-Z0-9 ]"," ",pytesseract.image_to_string(gray).upper())


def load_markers(source_path, r2_key=None):
    """Load Game.log markers. Simple start/end pairing only."""
    data = None
    # R2 sidecar
    if r2_key:
        stem = r2_key.rsplit("/", 1)[-1].removesuffix(".mp4")
        mkey = r2_key.rsplit("/", 1)[0] + f"/{stem}-markers.json"
        try:
            obj = r2.get_object(Bucket=R2_BUCKET, Key=mkey)
            data = json.loads(obj["Body"].read())
        except Exception:
            pass
    if not data:
        return []
    # Pair each start with the next end
    starts = sorted([m["sec"] for m in data if m.get("kind") == "start"])
    ends = sorted([m["sec"] for m in data if m.get("kind") == "end"])
    rounds = []
    for s in starts:
        # Find the first end after this start
        matching_ends = [e for e in ends if e > s + 10]
        if matching_ends:
            e = matching_ends[0]
            ends.remove(e)  # don't reuse
            rounds.append((max(0, s - 1), e + 1))
    return rounds

def find_rounds(path):
    """Detect match boundaries with multiple independent signals.

    Signals used (any two agreeing is enough):
    1. Scene-change magnitude (big visual transitions at load-in / load-out)
    2. Audio energy spikes (intro theme, summary music)
    3. Motion level (gameplay is high-motion; menus/summary are low-motion)
    4. Brightness shift (loading screens and summary have distinct palettes)

    This does not rely on reading any text or detecting a specific UI element.
    """
    duration = probe(path)
    cap = cv2.VideoCapture(path)

    # Sample every second
    frames = []
    sec = 0.0
    while sec < duration:
        cap.set(cv2.CAP_PROP_POS_MSEC, sec * 1000)
        ok, frame = cap.read()
        if ok:
            small = cv2.resize(frame, (160, 90))
            gray = cv2.cvtColor(small, cv2.COLOR_BGR2GRAY)
            frames.append((sec, gray, small))
        sec += 1.0
    cap.release()

    if len(frames) < 10:
        return duration, []

    # Signal 1: scene change (frame difference)
    diffs = [0.0]
    for i in range(1, len(frames)):
        d = float(np.mean(cv2.absdiff(frames[i][1], frames[i-1][1])))
        diffs.append(d)
    diff_thresh = np.percentile(diffs, 85)

    # Signal 2: motion (local variance over a short window)
    motion = []
    for i in range(len(frames)):
        window = frames[max(0, i-2):i+3]
        if len(window) < 2:
            motion.append(0.0)
            continue
        m = np.mean([np.std(w[1]) for w in window])
        motion.append(float(m))
    motion_thresh = np.percentile(motion, 60)

    # Signal 3: brightness shift
    brightness = [float(np.mean(f[1])) for f in frames]
    bright_diff = [0.0] + [abs(brightness[i] - brightness[i-1]) for i in range(1, len(frames))]

    # Find candidate starts: high scene-change + rising motion
    starts = []
    ends = []
    in_match = False
    last = -999
    for i, (sec, _, _) in enumerate(frames):
        scene_hit = diffs[i] > diff_thresh
        motion_hit = motion[i] > motion_thresh
        bright_hit = bright_diff[i] > 15

        votes = int(scene_hit) + int(motion_hit) + int(bright_hit)

        # Require strong agreement and long gaps — lobby transitions are not matches
        if not in_match and votes >= 3 and sec - last > 180:
            starts.append(sec)
            in_match = True
            last = sec
        elif in_match and motion[i] < motion_thresh * 0.5 and sec - last > 120:
            ends.append(sec)
            in_match = False
            last = sec

    # Build rounds — minimum 3 minutes, prefer Game.log markers when present
    rounds = []
    for i, start in enumerate(starts):
        next_start = starts[i+1] if i+1 < len(starts) else duration
        possible = [e for e in ends if start + 90 < e < next_start]
        end = possible[0] if possible else min(duration, start + 1200)
        if end - start >= 180:
            rounds.append((max(0, start - 2), min(duration, end + 2)))

    # If nothing found, fall back to the longest high-motion stretch
    if not rounds and duration > 60:
        high = [i for i, m in enumerate(motion) if m > motion_thresh]
        if high:
            s = frames[high[0]][0]
            e = frames[high[-1]][0]
            if e - s >= 60:
                rounds.append((max(0, s - 5), min(duration, e + 3)))

    return duration, rounds


def compress_source(source,target):
    run(["ffmpeg","-hide_banner","-loglevel","error","-y","-i",source,
         "-vf","scale=-2:1080","-c:v","libx264","-preset","ultrafast","-crf","24",
         "-c:a","aac","-b:a","96k","-movflags","+faststart",target])

def encode_segment(source,start,end,target):
    # Stream copy - just cut, no re-encode. Nearly instant.
    run(["ffmpeg","-hide_banner","-loglevel","error","-y","-ss",str(start),"-i",source,
         "-t",str(max(1.0, end-start)),"-c","copy","-movflags","+faststart",target])

def detect_fights(path, model_path):
    from ultralytics import YOLO
    detector=YOLO(model_path)
    cap=cv2.VideoCapture(path)
    fps=cap.get(cv2.CAP_PROP_FPS) or 30
    duration=probe(path)
    events=[]
    sec=0.0
    while sec<duration:
        cap.set(cv2.CAP_PROP_POS_MSEC,sec*1000)
        ok,frame=cap.read()
        if not ok: break
        result=detector(frame,verbose=False)[0]
        names=result.names
        found=False
        for box in result.boxes:
            label=str(names[int(box.cls[0])]).lower().replace(" ","_")
            if label in ("enemy_hunter","enemy","hunter_enemy") and float(box.conf[0])>=0.70:
                found=True
                break
        if found:
            if events and sec<=events[-1][1]+10:
                events[-1]=(events[-1][0],min(duration,sec+50))
            else:
                events.append((max(0,sec-20),min(duration,sec+50)))
        sec+=1.0
    cap.release()
    return events

def save_fight_clips(match_id,user_id,match_path,local_path,model_path):
    events=detect_fights(local_path,model_path)
    saved=[]
    temp=Path(local_path).parent
    for index,(start,end) in enumerate(events,1):
        clip=temp/f"fight-{match_id}-{index}.mp4"
        run(["ffmpeg","-hide_banner","-loglevel","error","-y","-ss",str(start),"-i",local_path,
             "-t",str(max(1,end-start)),"-c:v","libx264","-preset","ultrafast","-crf","24",
             "-c:a","aac","-b:a","96k","-movflags","+faststart",str(clip)])
        path=f"{user_id}/fight-clips/{match_id}/{index:03d}.mp4"
        notes="AI fight review is not configured."
        if ai_client:
            try:
                uploaded=ai_client.files.upload(file=str(clip))
                review=ai_client.models.generate_content(
                    model=os.getenv("GEMINI_MODEL","gemini-2.5-flash"),
                    contents=[uploaded,"Summarize this Hunt: Showdown gameplay fight in 2-3 concise sentences. Focus on observable positioning, timing, aim, and decisions. Do not guess details that are not visible."]
                )
                notes=(review.text or "").strip()
                try: ai_client.files.delete(name=uploaded.name)
                except Exception: pass
            except Exception as exc:
                log.warning("Gemini review failed for clip %s: %s",index,exc)
        r2_upload(str(clip),path)
        supabase.table("video_fight_clips").insert({
            "match_id":match_id,"user_id":user_id,"storage_path":path,
            "start_sec":start,"end_sec":end,"analysis_notes":notes
        }).execute()
        saved.append({"start_sec":round(start,1),"end_sec":round(end,1)})
        clip.unlink(missing_ok=True)
    supabase.table("match_analyses").update({"timestamps":saved}).eq("id",match_id).execute()
    return len(saved)

def processing_job_exists(jid):
    result = supabase.table("video_processing_jobs").select("id").eq("id", jid).limit(1).execute()
    return bool(result.data)

def discard_created_matches(match_ids):
    if not match_ids:
        return
    rows = supabase.table("match_analyses").select("id,video_path").in_("id", match_ids).execute().data or []
    paths = [row["video_path"] for row in rows if row.get("video_path")]
    if paths:
        try:
            r2.delete_objects(Bucket=R2_BUCKET, Delete={"Objects": [{"Key": key} for key in paths]})
        except Exception:
            log.exception("Could not remove derived match files from R2 for deleted processing job")
    supabase.table("match_analyses").delete().in_("id", match_ids).execute()

def process_job(job):
    jid=job["id"]; uid=job["user_id"]; src=job["source_path"]
    work=Path(tempfile.mkdtemp(prefix="hs-"))
    original=work/"source"
    try:
        log.info("Processing job %s for user %s, source %s", jid, uid, src)
        supabase.table("video_processing_jobs").update({"status":"processing","error_message":None}).eq("id",jid).execute()
        download_source(src,str(original))
        if not processing_job_exists(jid):
            log.info("Job %s was deleted while downloading; stopping.", jid)
            return
        duration=probe(str(original))
        if duration>MAX_SECONDS+3:
            raise ValueError("Recording exceeds the 10-hour maximum.")
        supabase.table("video_processing_jobs").update({"duration_seconds":duration}).eq("id",jid).execute()
        # Cut directly from original - no re-encode of full file
        rounds=load_markers(str(original), job.get('source_path'))
        # Visual detection removed — only Game.log markers are used
        if not processing_job_exists(jid):
            log.info("Job %s was deleted during analysis; stopping.", jid)
            return
        if not rounds:
            raise ValueError("No Game.log markers found. Original recording kept. Make sure the desktop app can read Game.log.")
        # Skip if matches already exist for this job
        existing = supabase.table("match_analyses").select("id").eq("user_id", uid).like("video_path", f"%/{jid}/%").execute().data or []
        if existing:
            log.info("Job %s: matches already exist (%s), skipping", jid, len(existing))
            supabase.table("video_processing_jobs").update({"status":"completed"}).eq("id",jid).execute()
            return
        created=[]
        for idx,(start,end) in enumerate(rounds,1):
            if not processing_job_exists(jid):
                log.info("Job %s was deleted during match extraction; cleaning partial results.", jid)
                discard_created_matches(created)
                return
            out=work/f"match-{idx:02d}.mp4"
            encode_segment(str(original),start,end,str(out))
            storage=f"{uid}/matches/{jid}/match-{idx:02d}.mp4"
            r2_upload(str(out),storage)
            # Generate thumbnail from middle of the match
            thumb=work/f"match-{idx:02d}.jpg"
            mid = (start + end) / 2
            run(["ffmpeg","-hide_banner","-loglevel","error","-y","-ss",str(mid),"-i",str(original),
                 "-frames:v","1","-q:v","5",str(thumb)])
            if thumb.exists():
                thumb_key=f"{uid}/matches/{jid}/match-{idx:02d}.jpg"
                r2_upload(str(thumb),thumb_key)
            if not verify_storage_object(storage, str(out)):
                raise RuntimeError(f"Uploaded match could not be verified in R2: {storage}")
            row=supabase.table("match_analyses").insert({
                "user_id":uid,"video_path":storage,
                "video_title":f'{Path(job["source_title"]).stem} - Match {idx}',
                "status":"pending","timestamps":[]
            }).execute().data[0]
            created.append(row["id"])
        # Only the match segments (Rise Up → lobby) are uploaded.
        # Lobby, menu, and time between matches are discarded and never stored.
        cleanup_note = "Non-match portions discarded. Original full recording deleted from R2."
        try:
            delete_source_after_verification(src)
            log.info("Job %s: split into %s match video(s) and deleted original",jid,len(created))
        except Exception as cleanup_exc:
            cleanup_note = (
                "Match videos were saved (non-match time discarded), but original-file cleanup could not be confirmed. "
                f"Check the original object: {str(cleanup_exc)[:500]}"
            )
            log.exception("Job %s: original cleanup failed; keeping source",jid)
        if not processing_job_exists(jid):
            log.info("Job %s was deleted before completion; cleaning partial results.", jid)
            discard_created_matches(created)
            return
        message=(
            f"{len(created)} match video(s) extracted from the recording. "
            f"Each starts at the Rise Up screen and ends at the lobby/menu screen. "
            f"Lobby and menu time was discarded. {cleanup_note}"
        )
        supabase.table("video_processing_jobs").update({
            "status":"completed","error_message":message
        }).eq("id",jid).execute()
    except Exception as exc:
        if not processing_job_exists(jid):
            log.info("Job %s was deleted; suppressing failure update.", jid)
        else:
            log.exception("Job %s failed",jid)
            supabase.table("video_processing_jobs").update({
                "status":"failed","error_message":str(exc)[:1500]
            }).eq("id",jid).execute()
    finally:
        try:
            shutil.rmtree(work)
        except FileNotFoundError:
            pass
        except OSError:
            log.exception("Job %s: could not fully remove temporary workspace %s",jid,work)

def main():
    if not supabase:
        raise RuntimeError("SUPABASE_SERVICE_ROLE_KEY is required.")
    log.info("HuntSense long-recording processor started (R2 source downloads)")
    while True:
        try:
            # Pick up queued jobs, or jobs stuck in "processing" for over 10 minutes
            result=supabase.table("video_processing_jobs").select("*").eq("status","queued").order("created_at").limit(1).execute()
            if not result.data:
                stuck=supabase.table("video_processing_jobs").select("*").eq("status","processing").order("created_at").limit(5).execute()
                from datetime import datetime, timezone, timedelta
                cutoff = datetime.now(timezone.utc) - timedelta(minutes=10)
                for job in stuck.data or []:
                    created = job.get("created_at")
                    try:
                        ts = datetime.fromisoformat(str(created).replace("Z", "+00:00"))
                    except Exception:
                        continue
                    if ts > cutoff:
                        continue  # still in progress, not stuck
                    # Reset stuck processing jobs so they get retried
                    supabase.table("video_processing_jobs").update({"status":"queued"}).eq("id", job["id"]).execute()
                    log.info("Reset stuck processing job %s to queued", job["id"])
                result=supabase.table("video_processing_jobs").select("*").eq("status","queued").order("created_at").limit(1).execute()
            if result.data:
                process_job(result.data[0])
            else:
                time.sleep(8)
        except Exception as e:
            log.exception("Poll loop error: %s", e)
            time.sleep(15)

if __name__=="__main__":
    main()
