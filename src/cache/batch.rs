//! Batch engine shared by every `*-all` command and by `collections migrate`.
//!
//! It has three parts, each of which can be tested on its own:
//!
//! - [`BatchInput`] decides which mints to process: a mint list, or the failures
//!   recorded in a cache file by an earlier run.
//! - [`run_batch`] runs an action over those mints in rounds and retries the ones
//!   that fail. It limits how fast actions start and how many run at the same time.
//! - The cache file is written only when the run ends, through a temporary file that
//!   is then renamed into place. A cache file from an earlier run is never truncated
//!   before the work is done, so an error or Ctrl-C part-way through leaves it intact.

use std::{
    fs::{self, File},
    future::Future,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, Context, Result as AnyResult};
use log::info;
use tokio::{sync::Semaphore, time::MissedTickBehavior};

use super::Cache;
use crate::{errors::ActionError, spinner::create_progress_bar};

/// The most actions that run at the same time, whatever the rate limit.
///
/// The actions use the blocking RPC client, so each one holds a thread from tokio's
/// blocking pool while it waits for the RPC node. The rate limit decides how fast
/// actions start; this cap only matters when the RPC node is slow to answer.
pub const MAX_IN_FLIGHT: usize = 32;

/// The mints a batch run will process.
#[derive(Debug)]
pub struct BatchInput {
    mints: Vec<String>,
    resumed_from: Option<PathBuf>,
}

impl BatchInput {
    /// Process every mint in `mints`.
    pub fn from_mints(mints: Vec<String>) -> Self {
        Self {
            mints,
            resumed_from: None,
        }
    }

    /// Process the mints that failed in an earlier run, as recorded in its cache file.
    ///
    /// An empty file counts as an empty cache: earlier versions left a 0-byte cache
    /// file behind after a fully successful run.
    pub fn resume(cache_path: impl Into<PathBuf>) -> AnyResult<Self> {
        let path = cache_path.into();
        println!("Retrying items from cache file. . .");

        let mut contents = String::new();
        File::open(&path)
            .and_then(|mut f| f.read_to_string(&mut contents))
            .with_context(|| format!("failed to read cache file {}", path.display()))?;

        let mints = if contents.trim().is_empty() {
            Vec::new()
        } else {
            let cache: Cache = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse cache file {}", path.display()))?;
            cache.keys().cloned().collect()
        };

        Ok(Self {
            mints,
            resumed_from: Some(path),
        })
    }

    /// Build the input from the two mutually exclusive CLI options.
    pub fn from_options(
        mint_list: Option<Vec<String>>,
        cache_file: Option<String>,
    ) -> AnyResult<Self> {
        match (mint_list, cache_file) {
            (Some(_), Some(_)) => Err(anyhow!(
                "Can only specify either a cache or a mint_list file."
            )),
            (Some(mints), None) => Ok(Self::from_mints(mints)),
            (None, Some(path)) => Self::resume(path),
            (None, None) => Err(anyhow!(
                "Please specify either a mint_list file or a cache file."
            )),
        }
    }

    pub fn mints(&self) -> &[String] {
        &self.mints
    }

    pub fn resumed_from(&self) -> Option<&Path> {
        self.resumed_from.as_deref()
    }
}

/// Settings for one batch run.
#[derive(Debug, Clone)]
pub struct BatchConfig {
    /// Names the default cache file, `mb-cache-<name>.json`.
    pub name: String,
    /// Actions started per second. Must be at least 1.
    pub rate_limit: usize,
    /// How many extra rounds to run for the mints that failed.
    pub retries: u8,
    /// Where to write the mints that still fail at the end. If this is not set, the
    /// cache file the run resumed from is used, or else `mb-cache-<name>.json`.
    pub output_file: Option<PathBuf>,
}

impl BatchConfig {
    fn cache_path(&self, resumed_from: Option<&Path>) -> PathBuf {
        self.output_file
            .clone()
            .or_else(|| resumed_from.map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from(format!("mb-cache-{}.json", self.name)))
    }
}

/// What a batch run did.
#[derive(Debug)]
pub struct BatchReport {
    /// Mints whose action succeeded in some round.
    pub succeeded: usize,
    /// Mints that still failed after the last round, with their errors.
    pub failed: Cache,
    /// The cache file the failures were written to. `None` when nothing failed.
    pub cache_file: Option<PathBuf>,
}

/// Run `action` once for each mint in `input`, then retry the mints that failed, up to
/// `config.retries` extra rounds.
///
/// `action` gets the mint address. The futures it returns are run to completion on
/// tokio's blocking pool, because every action does blocking RPC calls.
///
/// When the run ends:
/// - If some mints still fail, they are written to the cache file (see
///   [`BatchConfig::output_file`]) through a temporary file that is renamed into place.
/// - If every mint succeeded and the run resumed from a cache file, that file is
///   removed, because none of the failures in it remain.
pub async fn run_batch<F, Fut>(
    input: BatchInput,
    config: BatchConfig,
    action: F,
) -> AnyResult<BatchReport>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), ActionError>>,
{
    if config.rate_limit == 0 {
        return Err(anyhow!("--rate-limit must be at least 1"));
    }

    let cache_path = config.cache_path(input.resumed_from());
    let BatchInput {
        mints,
        resumed_from,
    } = input;

    let total = mints.len();
    let action = Arc::new(action);
    let mut remaining = mints;
    let mut cache = Cache::new();
    let mut retries_used = 0u8;

    loop {
        let failed = run_round(&remaining, &action, config.rate_limit).await;
        println!("Actions failed: {}", failed.len());

        cache.update_errors(failed);

        if cache.is_empty() {
            println!("All actions successfully run!");
            break;
        }
        if retries_used >= config.retries {
            println!("Reached max retries. Writing remaining items to cache.");
            break;
        }

        retries_used += 1;
        println!(
            "{}/{} actions failed. Retrying. . .",
            cache.len(),
            remaining.len()
        );
        remaining = cache.keys().cloned().collect();
    }

    let cache_file = if cache.is_empty() {
        if let Some(path) = &resumed_from {
            remove_resolved_cache(path)?;
        }
        None
    } else {
        if let Err(e) = write_cache(&mut cache, &cache_path) {
            // Don't lose the list of failures if the cache can't be written.
            eprintln!("Could not write the cache file. These mints failed:");
            for mint in cache.keys() {
                eprintln!("{mint}");
            }
            return Err(e);
        }
        println!(
            "Wrote {} failed item(s) to {}",
            cache.len(),
            cache_path.display()
        );
        Some(cache_path)
    };

    Ok(BatchReport {
        succeeded: total - cache.len(),
        failed: cache,
        cache_file,
    })
}

/// Run `action` once for each mint and return the errors of the ones that failed.
async fn run_round<F, Fut>(mints: &[String], action: &Arc<F>, rate_limit: usize) -> Vec<ActionError>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), ActionError>>,
{
    info!("Sending network requests...");
    let pb = create_progress_bar("Running actions...", mints.len() as u64);

    let in_flight = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let mut ticker = tokio::time::interval(start_interval(rate_limit));
    // After waiting on a slow RPC node, carry on at the normal rate instead of
    // starting a burst of actions to catch up.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut tasks = Vec::with_capacity(mints.len());
    for mint in mints {
        ticker.tick().await;
        let permit = Arc::clone(&in_flight)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");

        let action = Arc::clone(action);
        let pb = pb.clone();
        let task_mint = mint.clone();
        let task = tokio::task::spawn_blocking(move || {
            // Holding the permit until the action ends is what caps the in-flight count.
            let _permit = permit;
            let result = futures::executor::block_on(action(task_mint));
            pb.inc(1);
            result
        });
        tasks.push((mint.clone(), task));
    }

    let mut failed = Vec::new();
    for (mint, task) in tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failed.push(e),
            // The action panicked. Record it as a failure of this mint instead of
            // stopping the whole run.
            Err(e) => failed.push(ActionError::ActionFailed(
                mint,
                format!("action did not complete: {e}"),
            )),
        }
    }
    pb.finish_and_clear();

    failed
}

/// Time between two action starts for a rate of `rate_limit` per second.
fn start_interval(rate_limit: usize) -> Duration {
    let per_second = u32::try_from(rate_limit).unwrap_or(u32::MAX).max(1);
    // tokio's interval panics on a zero period.
    (Duration::from_secs(1) / per_second).max(Duration::from_nanos(1))
}

/// Write `cache` to `path` through a temporary file in the same folder, so that `path`
/// always holds either its old contents or the complete new cache.
fn write_cache(cache: &mut Cache, path: &Path) -> AnyResult<()> {
    let mut tmp_name = path
        .file_name()
        .ok_or_else(|| anyhow!("cache path {} is not a file path", path.display()))?
        .to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let file = File::create(&tmp_path)
        .with_context(|| format!("failed to create {}", tmp_path.display()))?;
    let mut writer = BufWriter::new(file);
    cache.write(&mut writer)?;
    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| e.into_error())?
        .sync_all()
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to move {} to {}",
            tmp_path.display(),
            path.display()
        )
    })
}

/// Remove a cache file whose failures have all been retried successfully.
fn remove_resolved_cache(path: &Path) -> AnyResult<()> {
    match fs::remove_file(path) {
        Ok(()) => {
            println!(
                "All items from {} succeeded. Removed the cache file.",
                path.display()
            );
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to remove cache file {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    /// A fresh, empty folder for one test.
    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("metaboss-batch-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mints(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn config(output_file: Option<PathBuf>, retries: u8) -> BatchConfig {
        BatchConfig {
            name: "test".to_string(),
            rate_limit: 1_000_000,
            retries,
            output_file,
        }
    }

    fn write_cache_file(path: &Path, mints: &[&str]) {
        let mut cache = Cache::new();
        cache.update_errors(
            mints
                .iter()
                .map(|m| ActionError::ActionFailed(m.to_string(), "earlier failure".into()))
                .collect(),
        );
        cache.write(File::create(path).unwrap()).unwrap();
    }

    fn read_cache_keys(path: &Path) -> Vec<String> {
        let cache: Cache = serde_json::from_reader(File::open(path).unwrap()).unwrap();
        cache.keys().cloned().collect()
    }

    /// How many times each mint was tried.
    type Attempts = Arc<Mutex<HashMap<String, u32>>>;

    /// An action that fails each mint a given number of times before it succeeds,
    /// and counts how often each mint was tried.
    fn flaky_action(
        failures: HashMap<&'static str, u32>,
    ) -> (
        Attempts,
        impl Fn(String) -> std::future::Ready<Result<(), ActionError>> + Send + Sync + 'static,
    ) {
        let attempts = Arc::new(Mutex::new(HashMap::new()));
        let counter = Arc::clone(&attempts);
        let action = move |mint: String| {
            let mut attempts = counter.lock().unwrap();
            let n = attempts.entry(mint.clone()).or_insert(0);
            *n += 1;
            let fail_times = failures.get(mint.as_str()).copied().unwrap_or(0);
            std::future::ready(if *n <= fail_times {
                Err(ActionError::ActionFailed(mint, "simulated failure".into()))
            } else {
                Ok(())
            })
        };
        (attempts, action)
    }

    #[test]
    fn from_options_rejects_both_inputs() {
        let err = BatchInput::from_options(Some(mints(&["a"])), Some("c.json".into()));
        assert!(err.is_err());
    }

    #[test]
    fn from_options_rejects_no_input() {
        assert!(BatchInput::from_options(None, None).is_err());
    }

    #[test]
    fn resume_reads_mints_from_cache_file() {
        let dir = test_dir("resume-reads");
        let path = dir.join("cache.json");
        write_cache_file(&path, &["b", "a"]);

        let input = BatchInput::resume(&path).unwrap();

        let mut got = input.mints().to_vec();
        got.sort();
        assert_eq!(got, mints(&["a", "b"]));
        assert_eq!(input.resumed_from(), Some(path.as_path()));
    }

    #[test]
    fn resume_treats_empty_file_as_empty_cache() {
        let dir = test_dir("resume-empty");
        let path = dir.join("cache.json");
        File::create(&path).unwrap();

        let input = BatchInput::resume(&path).unwrap();

        assert!(input.mints().is_empty());
    }

    #[test]
    fn resume_reports_unparseable_cache_file() {
        let dir = test_dir("resume-bad");
        let path = dir.join("cache.json");
        fs::write(&path, "not json").unwrap();

        let err = BatchInput::resume(&path).unwrap_err();

        assert!(err.to_string().contains("failed to parse cache file"));
    }

    #[tokio::test]
    async fn successful_run_writes_no_cache_file() {
        let dir = test_dir("success");
        let cache_path = dir.join("cache.json");
        let (attempts, action) = flaky_action(HashMap::new());

        let report = run_batch(
            BatchInput::from_mints(mints(&["a", "b", "c"])),
            config(Some(cache_path.clone()), 3),
            action,
        )
        .await
        .unwrap();

        assert_eq!(report.succeeded, 3);
        assert!(report.failed.is_empty());
        assert!(report.cache_file.is_none());
        assert!(!cache_path.exists());
        assert!(attempts.lock().unwrap().values().all(|n| *n == 1));
    }

    #[tokio::test]
    async fn failed_mints_are_retried_until_they_succeed() {
        let dir = test_dir("retry");
        let cache_path = dir.join("cache.json");
        let (attempts, action) = flaky_action(HashMap::from([("flaky", 2)]));

        let report = run_batch(
            BatchInput::from_mints(mints(&["ok", "flaky"])),
            config(Some(cache_path.clone()), 2),
            action,
        )
        .await
        .unwrap();

        assert_eq!(report.succeeded, 2);
        assert!(!cache_path.exists());
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts["ok"], 1, "successful mints are not retried");
        assert_eq!(attempts["flaky"], 3);
    }

    #[tokio::test]
    async fn remaining_failures_are_written_after_max_retries() {
        let dir = test_dir("max-retries");
        let cache_path = dir.join("cache.json");
        let (attempts, action) = flaky_action(HashMap::from([("bad", u32::MAX)]));

        let report = run_batch(
            BatchInput::from_mints(mints(&["ok", "bad"])),
            config(Some(cache_path.clone()), 1),
            action,
        )
        .await
        .unwrap();

        assert_eq!(report.succeeded, 1);
        assert_eq!(report.cache_file.as_deref(), Some(cache_path.as_path()));
        assert_eq!(read_cache_keys(&cache_path), mints(&["bad"]));
        assert_eq!(attempts.lock().unwrap()["bad"], 2);
        assert!(
            !dir.join("cache.json.tmp").exists(),
            "the temporary file is renamed into place"
        );
    }

    #[tokio::test]
    async fn resumed_cache_file_is_removed_when_everything_succeeds() {
        let dir = test_dir("resume-success");
        let cache_path = dir.join("cache.json");
        write_cache_file(&cache_path, &["a", "b"]);
        let (_, action) = flaky_action(HashMap::new());

        let report = run_batch(
            BatchInput::resume(&cache_path).unwrap(),
            config(None, 0),
            action,
        )
        .await
        .unwrap();

        assert_eq!(report.succeeded, 2);
        assert!(!cache_path.exists());
    }

    #[tokio::test]
    async fn resumed_cache_file_keeps_only_the_remaining_failures() {
        let dir = test_dir("resume-partial");
        let cache_path = dir.join("cache.json");
        write_cache_file(&cache_path, &["a", "b"]);
        let (_, action) = flaky_action(HashMap::from([("b", u32::MAX)]));

        run_batch(
            BatchInput::resume(&cache_path).unwrap(),
            config(None, 0),
            action,
        )
        .await
        .unwrap();

        assert_eq!(read_cache_keys(&cache_path), mints(&["b"]));
    }

    #[tokio::test]
    async fn zero_rate_limit_is_rejected_before_touching_the_cache() {
        let dir = test_dir("zero-rate");
        let cache_path = dir.join("cache.json");
        write_cache_file(&cache_path, &["a"]);
        let before = fs::read_to_string(&cache_path).unwrap();
        let (attempts, action) = flaky_action(HashMap::new());

        let mut cfg = config(None, 0);
        cfg.rate_limit = 0;
        let result = run_batch(BatchInput::resume(&cache_path).unwrap(), cfg, action).await;

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&cache_path).unwrap(), before);
        assert!(attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn panicking_action_is_recorded_as_a_failure() {
        let dir = test_dir("panic");
        let cache_path = dir.join("cache.json");

        let report = run_batch(
            BatchInput::from_mints(mints(&["ok", "boom"])),
            config(Some(cache_path.clone()), 0),
            |mint: String| {
                if mint == "boom" {
                    panic!("simulated panic");
                }
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();

        assert_eq!(report.succeeded, 1);
        assert_eq!(read_cache_keys(&cache_path), mints(&["boom"]));
    }

    #[tokio::test]
    async fn in_flight_actions_are_capped() {
        let dir = test_dir("in-flight");
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (r, p) = (Arc::clone(&running), Arc::clone(&peak));

        let names: Vec<String> = (0..(MAX_IN_FLIGHT * 3)).map(|i| i.to_string()).collect();
        run_batch(
            BatchInput::from_mints(names),
            config(Some(dir.join("cache.json")), 0),
            move |_mint: String| {
                let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(now, Ordering::SeqCst);
                // Blocking, like the real actions' RPC calls.
                std::thread::sleep(Duration::from_millis(20));
                r.fetch_sub(1, Ordering::SeqCst);
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();

        let peak = peak.load(Ordering::SeqCst);
        assert!(peak <= MAX_IN_FLIGHT, "peak {peak} exceeds the cap");
        assert!(peak > 1, "actions should run concurrently");
    }

    #[test]
    fn start_interval_never_reaches_zero() {
        assert_eq!(start_interval(10), Duration::from_millis(100));
        assert!(start_interval(usize::MAX) > Duration::ZERO);
    }
}
