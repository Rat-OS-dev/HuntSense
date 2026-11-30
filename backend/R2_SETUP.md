# HuntSense Cloudflare R2 setup

HuntSense stores every video, match recording, fight clip, and review image in the `huntsense-videos` Cloudflare R2 bucket. Supabase is used for authentication and application metadata/job rows only.

## 1. Rotate the exposed R2 credentials

The old R2 access key and secret were committed to the public desktop source. Revoke that key in Cloudflare and create a new R2 API token with read/write access only to the `huntsense-videos` bucket. Never put the new secret in GitHub or desktop source.

## 2. Configure Render

The repository's `render.yaml` creates:
- `huntsense-r2-api`: authenticated API that creates presigned R2 multipart URLs.
- `huntsense-video-processor`: background worker that downloads, splits, uploads, and deletes objects in R2.

Set these secret environment variables on BOTH Render services:
- `SUPABASE_SERVICE_ROLE_KEY`
- `R2_ACCOUNT_ID`
- `R2_ACCESS_KEY_ID`
- `R2_SECRET_ACCESS_KEY`

The worker also needs `GEMINI_API_KEY` if AI clip notes are enabled. Keep the existing `SUPABASE_URL`. Do not add any R2 credentials to the desktop app or website.

The Render background worker is the single queue processor. GitHub Actions must not run a second processor against the same queue, because two workers could pick up the same queued job. The GitHub Actions workflow instead checks the live API/R2 bucket and browser CORS preflight, then publishes a downloadable source ZIP artifact. No R2 or Supabase secrets are needed in GitHub Actions.

The desktop and website currently call `https://huntsense-r2-api.onrender.com`. Confirm that Render assigns this exact service hostname; if it differs, update `R2_API_URL` in `desktop/src-tauri/src/lib.rs` and `R2_API` in `index.html` and `match.html`.

## 3. Apply bucket CORS

Apply `backend/r2-cors.json` to the `huntsense-videos` bucket. It must allow browser `PUT` requests and expose the `ETag` response header, which the multipart completion request requires.

Using AWS CLI with the new R2 credentials:

```bash
aws s3api put-bucket-cors \
  --bucket huntsense-videos \
  --cors-configuration file://backend/r2-cors.json \
  --endpoint-url https://YOUR_ACCOUNT_ID.r2.cloudflarestorage.com
```

## 4. Deploy and verify

Deploy both Render services and set all four secret variables on BOTH services (`SUPABASE_SERVICE_ROLE_KEY`, `R2_ACCOUNT_ID`, `R2_ACCESS_KEY_ID`, and `R2_SECRET_ACCESS_KEY`). The worker will restart until these are present. The API health check now verifies that it can access the configured R2 bucket, not merely that the web process started. Then check:

```
https://huntsense-r2-api.onrender.com/health
```

It should return `{"ok":true,"storage":"cloudflare-r2"}`.

Test with a small video first, then a multi-gigabyte recording. Confirm the source object and all generated match/fight-clip objects appear in R2. Supabase Storage should not receive any video objects.

## Existing data

Run the one-time migration before switching users who have existing videos to the new player:

```bash
pip install -r backend/processor-requirements.txt
python backend/migrate_supabase_videos_to_r2.py
```

Set `SOURCE_SUPABASE_BUCKETS` to a comma-separated list of legacy buckets if needed (the default is `huntsense-videos,videos`). The script copies objects into R2 using their existing keys and verifies object sizes. It does not delete the source files. Verify playback in HuntSense before manually removing the old Supabase Storage objects/buckets.
