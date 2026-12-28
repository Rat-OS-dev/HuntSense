import os
from typing import List
from fastapi import FastAPI, Header, HTTPException
from fastapi.middleware.cors import CORSMiddleware
from pydantic import BaseModel, Field
import boto3
from botocore.config import Config
from supabase import create_client

SUPABASE_URL = os.environ["SUPABASE_URL"]
SUPABASE_SERVICE_ROLE_KEY = os.environ["SUPABASE_SERVICE_ROLE_KEY"]
R2_ACCOUNT_ID = os.environ["R2_ACCOUNT_ID"]
R2_ACCESS_KEY_ID = os.environ["R2_ACCESS_KEY_ID"]
R2_SECRET_ACCESS_KEY = os.environ["R2_SECRET_ACCESS_KEY"]
R2_BUCKET = os.getenv("R2_BUCKET", "huntsense-videos")
PART_SIZE = 64 * 1024 * 1024

supabase = create_client(SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY)
app = FastAPI(title="HuntSense R2 API", version="1.0.0")
app.add_middleware(
    CORSMiddleware,
    allow_origins=[
        "https://rat-os-dev.github.io",
        "http://localhost:1420",
        "http://tauri.localhost",
        "https://tauri.localhost",
    ],
    allow_credentials=False,
    allow_methods=["GET", "POST", "DELETE", "OPTIONS"],
    allow_headers=["Authorization", "Content-Type"],
    expose_headers=["ETag"],
)


def r2():
    return boto3.client(
        "s3",
        endpoint_url=f"https://{R2_ACCOUNT_ID}.r2.cloudflarestorage.com",
        aws_access_key_id=R2_ACCESS_KEY_ID,
        aws_secret_access_key=R2_SECRET_ACCESS_KEY,
        region_name="auto",
        config=Config(signature_version="s3v4", retries={"max_attempts": 5}),
    )


def current_user(authorization: str | None):
    if not authorization or not authorization.lower().startswith("bearer "):
        raise HTTPException(401, "Sign in to continue.")
    token = authorization.split(" ", 1)[1].strip()
    try:
        result = supabase.auth.get_user(token)
        user = result.user
    except Exception:
        user = None
    if not user:
        raise HTTPException(401, "Your session is invalid or expired. Sign in again.")
    return user


def owned_key(user_id: str, key: str):
    if not key or key.startswith("/") or ".." in key.split("/"):
        raise HTTPException(403, "You do not have access to this video.")
    if key.startswith(f"{user_id}/"):
        return key

    # Legacy video objects may have keys that predate the user-id folder convention.
    # Permit those only when an owned metadata row explicitly references the exact key.
    checks = (
        ("match_analyses", "video_path"),
        ("video_processing_jobs", "source_path"),
        ("video_fight_clips", "storage_path"),
    )
    try:
        for table, column in checks:
            result = (
                supabase.table(table)
                .select("id")
                .eq("user_id", user_id)
                .eq(column, key)
                .limit(1)
                .execute()
            )
            if result.data:
                return key
    except Exception:
        pass
    raise HTTPException(403, "You do not have access to this video.")


class CreateUpload(BaseModel):
    filename: str = Field(min_length=1, max_length=255)
    content_type: str = "video/mp4"
    size: int = Field(gt=0)


class PartRequest(BaseModel):
    key: str
    upload_id: str
    part_number: int = Field(ge=1, le=10000)


class CompletePart(BaseModel):
    PartNumber: int = Field(ge=1, le=10000)
    ETag: str


class CompleteRequest(BaseModel):
    key: str
    upload_id: str
    parts: List[CompletePart]


class ObjectRequest(BaseModel):
    key: str
    download: bool = False


class AbortRequest(BaseModel):
    key: str
    upload_id: str


@app.get("/health")
def health():
    """Verify both the API process and its configured R2 bucket credentials."""
    try:
        r2().head_bucket(Bucket=R2_BUCKET)
    except Exception as exc:
        # Keep credentials and provider details out of the public health response.
        raise HTTPException(503, f"R2 bucket check failed ({type(exc).__name__}).") from exc
    return {"ok": True, "storage": "cloudflare-r2", "bucket": R2_BUCKET}


@app.post("/v1/uploads/multipart")
def create_upload(body: CreateUpload, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    if body.size > PART_SIZE * 10000:
        raise HTTPException(413, "This recording exceeds the R2 multipart upload limit.")
    extension = body.filename.rsplit(".", 1)[-1].lower() if "." in body.filename else "mp4"
    if not extension.isalnum() or len(extension) > 8:
        extension = "mp4"
    key = f"{user.id}/recordings/{__import__('uuid').uuid4()}.{extension}"
    try:
        result = r2().create_multipart_upload(
            Bucket=R2_BUCKET,
            Key=key,
            ContentType=body.content_type or "video/mp4",
        )
        return {"key": key, "upload_id": result["UploadId"], "part_size": PART_SIZE}
    except Exception as exc:
        raise HTTPException(502, f"Could not start R2 upload ({type(exc).__name__}).")


@app.post("/v1/uploads/part-url")
def part_url(body: PartRequest, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    key = owned_key(str(user.id), body.key)
    try:
        url = r2().generate_presigned_url(
            "upload_part",
            Params={"Bucket": R2_BUCKET, "Key": key, "UploadId": body.upload_id, "PartNumber": body.part_number},
            ExpiresIn=3600,
        )
        return {"url": url}
    except Exception as exc:
        raise HTTPException(502, f"Could not create R2 upload URL ({type(exc).__name__}).")


@app.post("/v1/uploads/complete")
def complete_upload(body: CompleteRequest, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    key = owned_key(str(user.id), body.key)
    if not body.parts:
        raise HTTPException(400, "No upload parts were supplied.")
    parts = [{"PartNumber": part.PartNumber, "ETag": part.ETag} for part in body.parts]
    parts.sort(key=lambda item: item["PartNumber"])
    try:
        result = r2().complete_multipart_upload(
            Bucket=R2_BUCKET,
            Key=key,
            UploadId=body.upload_id,
            MultipartUpload={"Parts": parts},
        )
        head = r2().head_object(Bucket=R2_BUCKET, Key=key)
        return {"key": key, "size": head["ContentLength"], "etag": result.get("ETag")}
    except Exception as exc:
        raise HTTPException(502, f"R2 could not complete the upload ({type(exc).__name__}).")


@app.post("/v1/uploads/abort")
def abort_upload(body: AbortRequest, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    key = owned_key(str(user.id), body.key)
    try:
        r2().abort_multipart_upload(Bucket=R2_BUCKET, Key=key, UploadId=body.upload_id)
        return {"ok": True}
    except Exception as exc:
        raise HTTPException(502, f"Could not abort R2 upload ({type(exc).__name__}).")


@app.post("/v1/objects/signed-url")
def signed_url(body: ObjectRequest, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    key = owned_key(str(user.id), body.key)
    try:
        params = {"Bucket": R2_BUCKET, "Key": key}
        if body.download:
            params["ResponseContentDisposition"] = "attachment"
        url = r2().generate_presigned_url("get_object", Params=params, ExpiresIn=3600)
        return {"url": url}
    except Exception as exc:
        raise HTTPException(502, f"Could not create video URL ({type(exc).__name__}).")


@app.post("/v1/objects/delete")
def delete_object(body: ObjectRequest, authorization: str | None = Header(default=None)):
    user = current_user(authorization)
    key = owned_key(str(user.id), body.key)
    try:
        r2().delete_object(Bucket=R2_BUCKET, Key=key)
        return {"ok": True}
    except Exception as exc:
        raise HTTPException(502, f"Could not delete R2 object ({type(exc).__name__}).")
