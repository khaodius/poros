//! Many-file transfer stress run against a real SSH server. Run it with
//! `cargo run --release --example transfer_stress`.
//!
//! It uses the server and account the end-to-end tests use, at `POROS_BENCH_HOST` (default
//! 127.0.0.1), and moves `POROS_STRESS_FILES` small files (default 22,000, 1 to 32 KiB each, in
//! folders of 500) with `POROS_STRESS_WORKERS` workers (default 16). Every other transfer
//! setting keeps its default. `POROS_STRESS_DIRECTION` is `upload`, `download` or `both`
//! (the default).
//!
//! `POROS_STRESS_SHARED=1` turns off separate connections, so every worker opens a channel on
//! the browsing connection, past the 10 sessions OpenSSH allows on one by default.
//!
//! With `POROS_STRESS_CUT_MS`, the connections go through a local relay that cuts one transfer
//! connection every that many milliseconds, as an unstable link or a server that drops sessions
//! does. The browsing connection is never cut.
//!
//! `POROS_STRESS_VERBOSE=1` prints every record the transfers log as it comes.
//!
//! It prints the progress every five seconds, then every file that did not finish with its
//! error, and every warning and error the log had, counted. It exits with status 1 when a file
//! did not finish.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use poros_lib::events::Events;
use poros_lib::protocol::Protocol;
use poros_lib::session::{SessionInfo, SessionManager};
use poros_lib::settings::TransferSettings;
use poros_lib::ssh::{AuthMethod, ConnectProfile, HostKeyApproval, Route};
use poros_lib::transfer::{
    Direction, EnqueueRequest, ExistsAction, JobState, TransferItem, TransferManager,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

/// The window label sessions belong to.
const OWNER: &str = "main";
const KIBIBYTE: usize = 1024;
const FILES_PER_FOLDER: usize = 500;
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// Counts the warnings and errors the transfers log, with file paths left out so that one
/// kind of message is counted once.
struct LogCounter {
    counts: Mutex<BTreeMap<String, u64>>,
    printed: AtomicU64,
    /// With `POROS_STRESS_VERBOSE=1`, every record goes out as it comes, with the time.
    verbose: Option<Instant>,
}

impl log::Log for LogCounter {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let level = if self.verbose.is_some() {
            log::Level::Debug
        } else {
            log::Level::Warn
        };
        metadata.level() <= level && metadata.target().starts_with("poros")
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        if let Some(started) = self.verbose {
            println!(
                "  {:8.3} {} {message}",
                started.elapsed().as_secs_f64(),
                record.level()
            );
        }
        if record.level() > log::Level::Warn {
            return;
        }
        // The first few in full, as they happen, to see when they started.
        if self.printed.fetch_add(1, Ordering::Relaxed) < 20 {
            println!("  log {}: {message}", record.level());
        }
        let key = format!("{} {}", record.level(), without_paths(&message));
        *self.counts.lock().unwrap().entry(key).or_default() += 1;
    }

    fn flush(&self) {}
}

fn without_paths(message: &str) -> String {
    message
        .split(' ')
        .map(|word| if word.contains('/') { "<path>" } else { word })
        .collect::<Vec<_>>()
        .join(" ")
}

fn profile(port: u16) -> ConnectProfile {
    ConnectProfile {
        protocol: Protocol::Sftp,
        host: std::env::var("POROS_BENCH_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        port,
        username: std::env::var("POROS_TEST_SSH_USER").unwrap_or_else(|_| "poros".into()),
        auth: AuthMethod::Password {
            password: std::env::var("POROS_TEST_SSH_PASSWORD")
                .unwrap_or_else(|_| "poros-pass".into()),
        },
        initial_path: None,
        timeout_secs: Some(10),
        keepalive_secs: None,
        compression: false,
        receive_buffer_kib: None,
        send_buffer_kib: None,
        saved_connection_id: None,
        ftp_active: false,
        bypass_proxy: false,
        jump_connection_id: None,
        rsync_path: None,
        s3: Default::default(),
        route: Route::default(),
    }
}

async fn connect(manager: &SessionManager, port: u16) -> SessionInfo {
    match manager.connect(profile(port), None, OWNER).await {
        Ok(info) => info,
        Err(error) => {
            let host_key = error
                .host_key
                .unwrap_or_else(|| panic!("could not connect: {}", error.message));
            let approval = HostKeyApproval::of(&host_key, true);
            manager
                .connect(profile(port), Some(approval), OWNER)
                .await
                .unwrap()
        }
    }
}

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().map_or(default, |value| {
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name} is a number"))
    })
}

/// Writes the files; returns their total size in bytes.
fn write_workload(root: &Path, files: usize) -> u64 {
    let mut total = 0;
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for index in 0..files {
        let folder = root.join(format!("folder-{:03}", index / FILES_PER_FOLDER));
        if index % FILES_PER_FOLDER == 0 {
            std::fs::create_dir_all(&folder).unwrap();
        }
        let size = KIBIBYTE + (index * 7919) % (31 * KIBIBYTE);
        let mut contents = Vec::with_capacity(size + 8);
        while contents.len() < size {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            contents.extend_from_slice(&state.to_le_bytes());
        }
        contents.truncate(size);
        std::fs::write(folder.join(format!("file-{index:05}.bin")), contents).unwrap();
        total += size as u64;
    }
    total
}

/// A local port in front of the server. Once `cut_from_now` is called, it cuts one connection
/// opened since every `every`.
struct CuttingRelay {
    port: u16,
    carried: Arc<Mutex<Vec<AbortHandle>>>,
    every: Duration,
}

impl CuttingRelay {
    fn cut_from_now(&self) {
        let carried = self.carried.clone();
        let kept = carried.lock().unwrap().len();
        let every = self.every;
        tokio::spawn(async move {
            let mut turn = 0usize;
            loop {
                tokio::time::sleep(every).await;
                let connections = carried.lock().unwrap();
                let live: Vec<&AbortHandle> = connections
                    .iter()
                    .skip(kept)
                    .filter(|connection| !connection.is_finished())
                    .collect();
                if !live.is_empty() {
                    turn = turn.wrapping_mul(31).wrapping_add(17);
                    live[turn % live.len()].abort();
                }
            }
        });
    }
}

async fn start_cutting_relay(server_port: u16, every: Duration) -> CuttingRelay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let carried: Arc<Mutex<Vec<AbortHandle>>> = Arc::default();
    let accepted = carried.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = TcpStream::connect(("127.0.0.1", server_port)).await else {
                continue;
            };
            let (from_client, to_client) = client.into_split();
            let (from_server, to_server) = server.into_split();
            let connection = tokio::spawn(async move {
                tokio::select! {
                    () = carry(from_client, to_server) => {}
                    () = carry(from_server, to_client) => {}
                }
            });
            accepted.lock().unwrap().push(connection.abort_handle());
        }
    });
    CuttingRelay {
        port,
        carried,
        every,
    }
}

async fn carry(mut from: OwnedReadHalf, mut to: OwnedWriteHalf) {
    let mut buffer = vec![0; 64 * KIBIBYTE];
    loop {
        match from.read(&mut buffer).await {
            Ok(read) if read > 0 => {
                if to.write_all(&buffer[..read]).await.is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// Queues one folder, reports progress until nothing is left, and returns how many files
/// did not finish.
async fn run(
    manager: &Arc<SessionManager>,
    session: &SessionInfo,
    workers: u32,
    direction: Direction,
    source: TransferItem,
    target: &str,
    files: usize,
) -> usize {
    let settings = TransferSettings {
        workers,
        exists_action: ExistsAction::Overwrite,
        separate_connections: std::env::var("POROS_STRESS_SHARED").as_deref() != Ok("1"),
        ..TransferSettings::default()
    };
    let transfers = TransferManager::new(manager.clone(), Events::default(), settings);
    let started = Instant::now();
    transfers
        .enqueue(EnqueueRequest {
            session_id: session.id.clone(),
            source_session_id: None,
            direction,
            target_directory: target.to_string(),
            items: vec![source],
        })
        .await
        .unwrap();
    let mut next_report = started + PROGRESS_EVERY;
    loop {
        let list = transfers.list();
        let counts = &list.stats.counts;
        let failed = list
            .jobs
            .iter()
            .filter(|job| job.state == JobState::Failed)
            .count();
        if Instant::now() >= next_report {
            next_report += PROGRESS_EVERY;
            println!(
                "  {:5.0} s  {:?}: {} queued, {} running, {failed} failed",
                started.elapsed().as_secs_f64(),
                direction,
                counts.queued,
                counts.running,
            );
        }
        if counts.queued == 0 && counts.running == 0 {
            let unfinished: Vec<_> = list
                .jobs
                .iter()
                .filter(|job| job.state != JobState::Done)
                .collect();
            println!(
                "{direction:?}: {files} files with {workers} workers in {:.1} s, {} did not finish",
                started.elapsed().as_secs_f64(),
                unfinished.len()
            );
            for job in &unfinished {
                println!(
                    "  {:?} {} after {} attempts: {}",
                    job.state,
                    job.source,
                    job.attempts,
                    job.error.as_deref().unwrap_or("")
                );
            }
            return unfinished.len();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::main]
async fn main() {
    let verbose = std::env::var("POROS_STRESS_VERBOSE").as_deref() == Ok("1");
    let counter: &'static LogCounter = Box::leak(Box::new(LogCounter {
        counts: Mutex::default(),
        printed: AtomicU64::new(0),
        verbose: verbose.then(Instant::now),
    }));
    log::set_logger(counter).unwrap();
    log::set_max_level(if verbose {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Warn
    });

    let server_port: u16 = std::env::var("POROS_TEST_SSH_PORT")
        .expect("set POROS_TEST_SSH_PORT to the test server's port")
        .parse()
        .expect("POROS_TEST_SSH_PORT is not a port number");
    let relay = match std::env::var("POROS_STRESS_CUT_MS") {
        Ok(every) => {
            let every = every.parse().expect("POROS_STRESS_CUT_MS is a number");
            Some(start_cutting_relay(server_port, Duration::from_millis(every)).await)
        }
        Err(_) => None,
    };
    let port = relay.as_ref().map_or(server_port, |relay| relay.port);
    let files = env_number("POROS_STRESS_FILES", 22_000);
    let workers = env_number("POROS_STRESS_WORKERS", 16) as u32;
    let direction = std::env::var("POROS_STRESS_DIRECTION").unwrap_or_else(|_| "both".into());

    let known_hosts = tempfile::tempdir().unwrap();
    let manager = Arc::new(SessionManager::new(
        known_hosts.path().join("known_hosts"),
        Events::default(),
    ));
    let session = connect(&manager, port).await;
    if let Some(relay) = &relay {
        relay.cut_from_now();
    }
    let browsing = manager.get(&session.id).await.unwrap();
    let fs = browsing.sftp().unwrap().clone();

    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("workload");
    let bytes = write_workload(&source, files);
    println!(
        "{files} files, {:.1} MiB, {workers} workers",
        bytes as f64 / (KIBIBYTE * KIBIBYTE) as f64
    );

    let scratch = fs
        .make_dir("~", &format!("poros-stress-{}", std::process::id()))
        .await
        .unwrap();
    let mut unfinished = 0;
    if direction != "download" {
        let item = TransferItem {
            path: source.to_string_lossy().into_owned(),
            name: "workload".into(),
            is_dir: true,
            size: 0,
        };
        unfinished += run(
            &manager,
            &session,
            workers,
            Direction::Upload,
            item,
            &scratch,
            files,
        )
        .await;
    }
    if direction != "upload" {
        if direction == "download" {
            // Something to download: put the files there without the transfers under test.
            let item = TransferItem {
                path: source.to_string_lossy().into_owned(),
                name: "workload".into(),
                is_dir: true,
                size: 0,
            };
            run(
                &manager,
                &session,
                4,
                Direction::Upload,
                item,
                &scratch,
                files,
            )
            .await;
        }
        let downloaded = local.path().join("downloaded");
        std::fs::create_dir_all(&downloaded).unwrap();
        let item = TransferItem {
            path: format!("{scratch}/workload"),
            name: "workload".into(),
            is_dir: true,
            size: 0,
        };
        unfinished += run(
            &manager,
            &session,
            workers,
            Direction::Download,
            item,
            &downloaded.to_string_lossy(),
            files,
        )
        .await;
    }

    let _ = fs.delete(std::slice::from_ref(&scratch)).await;
    manager.disconnect(&session.id).await.unwrap();

    println!("Warnings and errors logged:");
    for (message, count) in counter.counts.lock().unwrap().iter() {
        println!("  {count:6}  {message}");
    }
    if unfinished > 0 {
        std::process::exit(1);
    }
}
