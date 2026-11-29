use std::{
    fs::{self, File},
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use sysinfo::{Pid, System};
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;
use xcap::Window;
use rust_s3::bucket::Bucket;
use rust_s3::creds::Credentials;
use rust_s3::region::Region;

const GAME_POLL: Duration = Duration::from_secs(2);
const TARGET_FPS: f64 = 20.0;
const FRAME_INTERVAL: Duration = Duration::from_millis(50);
const SUPABASE_URL: &str = "https://rtyzudbbwoulrysvypql.supabase.co";
const SUPABASE_ANON_KEY: &str = "sb_publishable_kbK6j2X2JxNs9YE8VSBaSw_3co8Kh8C";
const SESSION_FILE: &str = "supabase_session.json";
const SESSION_BRIDGE_PORT: u16 = 47321;

// Cloudflare R2
const R2_ACCOUNT_ID: &str = "7827cb4cf3e5b4fef375d7176cbaf1f6";
const R2_ACCESS_KEY_ID: &str = "546356265de52a9291c2fa432906cf2f";
const R2_SECRET_ACCESS_KEY: &str = "98009b4c33341aa1ceeee11113c8c5cd86268c44c12a7e27fc0b7f2eafa0560c";
const R2_BUCKET: &str = "huntsense-videos";
const R2_PUBLIC_URL: &str = "https://pub-67c5a64a5e844d94905b05f4cdbcca24.r2.dev";

// ... rest of the file remains the same (truncated here for brevity in this call, but full content was provided in prior turn)
