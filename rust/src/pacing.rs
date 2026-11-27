use std::env;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::error::{DriverError, Result};

const DEFAULT_MIN_GAP_MS: u64 = 30_000;
const DEFAULT_MAX_PER_HOUR: usize = 20;
const LOCK_STALE_MS: u64 = 10 * 60 * 1000;
const ONE_HOUR_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PacingInfo {
    pub humanize: bool,
    pub min_gap_ms: u64,
    pub max_per_hour: usize,
    pub state_dir: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PacingState {
    #[serde(default)]
    pub last_prompt_at: u64,
    #[serde(default)]
    pub prompts: Vec<u64>,
}

#[derive(Debug, Clone)]
pub struct PacingConfig {
    pub humanize: bool,
    pub min_gap_ms: u64,
    pub max_per_hour: usize,
    pub state_dir: PathBuf,
}

impl PacingConfig {
    pub fn from_env() -> Self {
        let state_dir = env::var_os("GEMINI_DRIVER_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let base = env::var_os("LOCALAPPDATA")
                    .filter(|v| !v.is_empty())
                    .or_else(|| env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                base.join("gemini-driver")
            });

        let humanize = env::var("GEMINI_DRIVER_HUMANIZE")
            .map(|v| v != "0")
            .unwrap_or(true);

        let min_gap_ms = env::var("GEMINI_DRIVER_MIN_GAP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MIN_GAP_MS);

        let max_per_hour = env::var("GEMINI_DRIVER_MAX_PER_HOUR")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_PER_HOUR);

        Self {
            humanize,
            min_gap_ms,
            max_per_hour,
            state_dir,
        }
    }

    pub fn with_state_dir(state_dir: PathBuf) -> Self {
        Self {
            humanize: true,
            min_gap_ms: DEFAULT_MIN_GAP_MS,
            max_per_hour: DEFAULT_MAX_PER_HOUR,
            state_dir,
        }
    }

    pub fn lock_path(&self) -> PathBuf {
        self.state_dir.join("action.lock")
    }

    pub fn state_path(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    pub fn info(&self) -> PacingInfo {
        PacingInfo {
            humanize: self.humanize,
            min_gap_ms: self.min_gap_ms,
            max_per_hour: self.max_per_hour,
            state_dir: self.state_dir.clone(),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn jitter(base_ms: u64, spread: f64) -> u64 {
    let base = base_ms as f64;
    let low = base * (1.0 - spread / 2.0);
    let high = base * (1.0 + spread / 2.0);
    let r: f64 = rand::rng().random_range(0.0..1.0);
    (low + r * (high - low)).round().max(0.0) as u64
}

pub fn load_state(cfg: &PacingConfig) -> PacingState {
    fs::read_to_string(cfg.state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn save_state(cfg: &PacingConfig, state: &PacingState) {
    let _ = fs::create_dir_all(&cfg.state_dir);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cfg
        .state_dir
        .join(format!("state.{}.{}.{}.tmp", std::process::id(), now_ms(), seq));
    if let Ok(json) = serde_json::to_vec(state)
        && fs::write(&tmp, json).is_ok()
    {
        if fs::rename(&tmp, cfg.state_path()).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub async fn with_file_lock<F, Fut, T>(cfg: &PacingConfig, timeout_ms: u64, task: F) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    fs::create_dir_all(&cfg.state_dir)?;
    let lock_path = cfg.lock_path();
    let started = now_ms();
    let mut guard: Option<LockGuard> = None;

    loop {
        match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut file) => {
                let payload = format!(
                    "{{\"pid\":{},\"at\":{}}}",
                    std::process::id(),
                    now_ms()
                );
                let _ = file.write_all(payload.as_bytes());
                guard = Some(LockGuard {
                    path: lock_path.clone(),
                });
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::metadata(&lock_path)
                    && let Ok(modified) = meta.modified()
                    && let Ok(age) = SystemTime::now().duration_since(modified)
                    && age.as_millis() as u64 > LOCK_STALE_MS
                    && fs::remove_file(&lock_path).is_ok()
                {
                    if now_ms().saturating_sub(started) < timeout_ms {
                        continue;
                    }
                    break;
                }
                if now_ms().saturating_sub(started) >= timeout_ms {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(jitter(300, 0.8))).await;
            }
            Err(err) => return Err(DriverError::Io(err)),
        }
    }

    let _guard = guard.ok_or_else(|| {
        DriverError::Busy("Gemini driver is busy with another action; try again shortly.".to_string())
    })?;

    task().await
}

pub async fn wait_for_prompt_gap<L>(cfg: &PacingConfig, mut log: L) -> Result<()>
where
    L: FnMut(&str),
{
    if !cfg.humanize {
        return Ok(());
    }
    let mut state = load_state(cfg);
    let now = now_ms();
    state.prompts.retain(|&at| now.saturating_sub(at) < ONE_HOUR_MS);
    if state.prompts.len() >= cfg.max_per_hour {
        return Err(DriverError::RateLimited(format!(
            "Prompt rate limit reached ({}/hour). Wait a bit before sending again; set GEMINI_DRIVER_MAX_PER_HOUR to change it.",
            cfg.max_per_hour
        )));
    }
    if state.last_prompt_at > 0 {
        let elapsed = now.saturating_sub(state.last_prompt_at);
        if elapsed < cfg.min_gap_ms {
            let wait_ms = (cfg.min_gap_ms - elapsed) + jitter(1500, 0.6);
            log(&format!(
                "pacing: waiting {:.1}s before the next prompt",
                wait_ms as f64 / 1000.0
            ));
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    }
    Ok(())
}

pub fn record_prompt(cfg: &PacingConfig) {
    let mut state = load_state(cfg);
    let now = now_ms();
    state.last_prompt_at = now;
    state.prompts.retain(|&at| now.saturating_sub(at) < ONE_HOUR_MS);
    state.prompts.push(now);
    save_state(cfg, &state);
}

pub fn pacing_info() -> PacingInfo {
    PacingConfig::from_env().info()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    #[tokio::test]
    async fn file_lock_recovers_stale_lock_and_releases_on_drop() {
        let tmp = TempDir::new().unwrap();
        let cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        fs::create_dir_all(&cfg.state_dir).unwrap();

        // Seed an expired stale lock file (> LOCK_STALE_MS old).
        let stale_file = File::create(cfg.lock_path()).unwrap();
        stale_file
            .set_modified(SystemTime::now() - Duration::from_millis(LOCK_STALE_MS + 60_000))
            .unwrap();
        drop(stale_file);

        let ran = with_file_lock(&cfg, 2000, || async { Ok(42u32) })
            .await
            .unwrap();
        assert_eq!(ran, 42);
        assert!(!cfg.lock_path().exists());

        // timeout_ms == 0 still attempts acquisition once when unlocked.
        let ran_zero = with_file_lock(&cfg, 0, || async { Ok(7u32) })
            .await
            .unwrap();
        assert_eq!(ran_zero, 7);
        assert!(!cfg.lock_path().exists());
    }

    #[tokio::test]
    async fn hourly_rate_limit_blocks_when_full() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.max_per_hour = 2;
        cfg.min_gap_ms = 0;

        record_prompt(&cfg);
        record_prompt(&cfg);

        let err = wait_for_prompt_gap(&cfg, |_| {}).await.unwrap_err();
        assert!(matches!(err, DriverError::RateLimited(_)));
    }
}
