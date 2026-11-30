"""One-time migration of legacy Supabase Storage media into Cloudflare R2.

Run only after setting SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY, R2_ACCOUNT_ID,
R2_ACCESS_KEY_ID, and R2_SECRET_ACCESS_KEY. Objects keep their original keys,
so existing match_analyses.video_path and video_processing_jobs.source_path
metadata remains valid.
"""
import os
import tempfile
import mimetypes
from pathlib import Path

import boto3
import requests
from botocore.config import Config
from supabase import create_client

SUPABASE_URL = os.environ["SUPABASE_URL"]
SUPABASE_SERVICE_ROLE_KEY = os.environ["SUPABASE_SERVICE_ROLE_KEY"]
R2_ACCOUNT_ID = os.environ["R2_ACCOUNT_ID"]
R2_ACCESS_KEY_ID = os.environ["R2_ACCESS_KEY_ID"]
R2_SECRET_ACCESS_KEY = os.environ["R2_SECRET_ACCESS_KEY"]
R2_BUCKET = os.getenv("R2_BUCKET", "huntsense-videos")
SOURCE_BUCKETS = [
    name.strip()
    for name in os.getenv("SOURCE_SUPABASE_BUCKETS", "huntsense-videos,videos").split(",")
    if name.strip()
]

supabase = create_client(SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY)
r2 = boto3.client(
    "s3",
    endpoint_url=f"https://{R2_ACCOUNT_ID}.r2.cloudflarestorage.com",
    aws_access_key_id=R2_ACCESS_KEY_ID,
    aws_secret_access_key=R2_SECRET_ACCESS_KEY,
    region_name="auto",
    config=Config(signature_version="s3v4", retries={"max_attempts": 5}),
)


def iter_objects(storage_bucket, prefix=""):
    offset = 0
    while True:
        entries = supabase.storage.from_(storage_bucket).list(
            prefix, {"limit": 1000, "offset": offset}
        )
        if not entries:
            break
        for entry in entries:
            name = entry.get("name")
            if not name:
                continue
            key = f"{prefix}/{name}".strip("/")
            if entry.get("id") is None and not entry.get("metadata"):
                yield from iter_objects(storage_bucket, key)
            else:
                yield key
        if len(entries) < 1000:
            break
        offset += len(entries)


def migrate_object(source_bucket, key):
    signed = supabase.storage.from_(source_bucket).create_signed_url(key, 3600)
    data = signed if isinstance(signed, dict) else getattr(signed, "data", {})
    data = data or {}
    url = data.get("signedURL") or data.get("signedUrl") or getattr(signed, "signedURL", None) or getattr(signed, "signedUrl", None)
    if not url:
        raise RuntimeError(f"Could not create a temporary read URL for {source_bucket}/{key}")

    with tempfile.NamedTemporaryFile(prefix="huntsense-r2-migrate-", delete=False) as temp:
        temp_path = Path(temp.name)
    try:
        with requests.get(url, stream=True, timeout=(30, 600)) as response:
            response.raise_for_status()
            with temp_path.open("wb") as output:
                for chunk in response.iter_content(8 * 1024 * 1024):
                    if chunk:
                        output.write(chunk)

        size = temp_path.stat().st_size
        if size <= 0:
            raise RuntimeError(f"Downloaded object is empty: {source_bucket}/{key}")

        r2.upload_file(
            str(temp_path),
            R2_BUCKET,
            key,
            ExtraArgs={"ContentType": mimetypes.guess_type(key)[0] or "application/octet-stream"},
        )
        head = r2.head_object(Bucket=R2_BUCKET, Key=key)
        if int(head.get("ContentLength", -1)) != size:
            raise RuntimeError(f"R2 size verification failed for {key}")
        print(f"MIGRATED {source_bucket}/{key} ({size} bytes)")
    finally:
        temp_path.unlink(missing_ok=True)


def main():
    for source_bucket in SOURCE_BUCKETS:
        print(f"Scanning legacy Supabase Storage bucket: {source_bucket}")
        try:
            for key in iter_objects(source_bucket):
                try:
                    migrate_object(source_bucket, key)
                except Exception as exc:
                    print(f"FAILED {source_bucket}/{key}: {exc}")
                    raise
        except Exception as exc:
            print(f"Could not finish source bucket {source_bucket}: {exc}")
            raise
    print("Migration finished. Verify playback in HuntSense before deleting anything from Supabase Storage.")


if __name__ == "__main__":
    main()
