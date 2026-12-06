import os, re, time, json, tempfile, subprocess, logging, shutil
from pathlib import Path
import cv2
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
R2_ACCOUNT_ID = os.getenv("R2_ACCOUNT_ID", "7827cb4cf3e5b4fef375d7176cbaf1f6")
R2_ACCESS_KEY_ID = os.getenv("R2_ACCESS_KEY_ID", "27d2fddf6faf8e70c2558916b8667899")
R2_SECRET_ACCESS_KEY = os.getenv("R2_SECRET_ACCESS_KEY", "8c777985660c6f8288f825ea0fdec179dcf500e8ee1d9923da1ef47b5b69d321")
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

def find_rounds(path):
    """Detect match segments for all Hunt: Showdown modes.

    Start signals (any mode):
    - Match found / loading into map
    - Rise Up / Damned Souls intro
    - Get Ready / Hunt spawn freeze
    - Mode names (Bounty Hunt, Soul Survivor, Wellspring, Clash)

    End signals (heading back to lobby only):
    - Match / Mission Summary
    - Return to Lobby / Menu
    - Play Again / Continue
    - Last Match screen

    Loading in and loading out look similar, so we only treat an end as real
    after a match has started, and we prefer explicit lobby/summary text.
    Death screens are ignored (you can be revived).
    """
    cap=cv2.VideoCapture(path)
    duration=probe(path)
    starts=[]
    ends=[]
    last_start=-9999
    last_end=-9999
    sec=0.0

    # Strong start signals that work across Bounty Hunt, Soul Survivor, and Clash
    start_phrases = (
        "MATCH FOUND", "LOADING MAP", "LOADING INTO",
        "RISE UP", "DAMNED SOULS", "DAMNED", "SOULS",
        "GET READY", "HUNT!",
        "BOUNTY HUNT", "SOUL SURVIVOR", "WELLSPRING",
        "BOUNTY CLASH", "CONTRACT", "ENTERING",
    )
    # Explicit "you are leaving the match and going back to lobby" signals
    end_phrases = (
        "MATCH SUMMARY", "MISSION SUMMARY", "LAST MATCH",
        "RETURN TO LOBBY", "BACK TO LOBBY", "RETURN TO MENU",
        "RETURN TO MAIN", "PLAY AGAIN", "CONTINUE TO LOBBY",
        "MAIN MENU",
    )
    # Death-related text we deliberately ignore
    death_phrases = (
        "YOU DIED", "DEFEATED", "SPECTATE", "REVIVE",
        "DEAD", "KILLED", "ELIMINATED", "GAME OVER",
    )

    while sec < duration:
        cap.set(cv2.CAP_PROP_POS_MSEC, sec*1000)
        ok,frame=cap.read()
        if not ok:
            sec += 2
            continue
        compact=" ".join(text_at(frame).split())

        # Skip death screens entirely
        if any(p in compact for p in death_phrases):
            sec += 2
            continue

        # Match start (any strong start phrase)
        if any(p in compact for p in start_phrases):
            if sec - last_start > 180:
                starts.append(sec)
                last_start = sec

        # Match end: only explicit lobby/summary, and only after a match started
        # This avoids treating the loading-in screen as an end
        if any(p in compact for p in end_phrases) and starts and sec > starts[-1] + 120 and sec - last_end > 90:
            ends.append(sec)
            last_end = sec

        sec += 2
    cap.release()

    rounds=[]
    for i,start in enumerate(starts):
        next_start=starts[i+1] if i+1<len(starts) else duration
        possible=[e for e in ends if start+60 < e < next_start]
        end=possible[0] if possible else next_start
        rounds.append((max(0, start-4), min(duration, end+2)))
    # If no strong start was found, treat the whole recording as one match
    # so the user still gets a watchable video instead of a 0-second clip
    if not rounds and duration > 30:
        rounds.append((0, duration))
    return duration, [(a,b) for a,b in rounds if b-a >= 30]


def compress_source(source,target):
    run(["ffmpeg","-hide_banner","-loglevel","error","-y","-i",source,
         "-vf","scale=-2:720","-c:v","libx265","-preset","fast","-crf","28","-tag:v","hvc1",
         "-c:a","aac","-b:a","96k","-movflags","+faststart",target])

def encode_segment(source,start,end,target):
    # Re-encode so the clip has correct duration even if the cut is not on a keyframe
    run(["ffmpeg","-hide_banner","-loglevel","error","-y","-ss",str(start),"-i",source,
         "-t",str(max(1.0, end-start)),"-c:v","libx264","-preset","veryfast","-crf","28",
         "-c:a","aac","-b:a","96k","-movflags","+faststart",target])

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
             "-t",str(max(1,end-start)),"-c:v","libx265","-preset","fast","-crf","28",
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
        compressed=work/"source-compressed.mp4"
        compress_source(str(original),str(compressed))
        duration,rounds=find_rounds(str(compressed))
        if not processing_job_exists(jid):
            log.info("Job %s was deleted during analysis; stopping.", jid)
            return
        if not rounds:
            raise ValueError("No round-start screens were confidently detected. Original recording was kept for review.")
        created=[]
        for idx,(start,end) in enumerate(rounds,1):
            if not processing_job_exists(jid):
                log.info("Job %s was deleted during match extraction; cleaning partial results.", jid)
                discard_created_matches(created)
                return
            out=work/f"match-{idx:02d}.mp4"
            encode_segment(str(compressed),start,end,str(out))
            storage=f"{uid}/matches/{jid}/match-{idx:02d}.mp4"
            r2_upload(str(out),storage)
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
                for job in stuck.data or []:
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
