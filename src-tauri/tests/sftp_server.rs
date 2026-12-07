//! End-to-end tests against a real SSH server. Skipped unless `POROS_TEST_SSH_PORT` is set.
//!
//! The server must listen on 127.0.0.1 and accept, for `POROS_TEST_SSH_USER`:
//! the password in `POROS_TEST_SSH_PASSWORD`, and every `tests/fixtures/keys/*.pub` key.
//! The end-to-end step in `.github/workflows/ci.yml` starts a suitable throwaway `sshd`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use poros_lib::automation::remote_command::{self, OutputStream};
use poros_lib::automation::runner::{self, SignIn, TaskContext};
use poros_lib::automation::schedule::Trigger;
use poros_lib::automation::task::{ScheduledTask, TaskAction, TaskItem};
use poros_lib::connections::{AuthType, ConnectionStore, SavedConnection, SecretStore};
use poros_lib::error::{AppResult, ErrorKind};
use poros_lib::events::Events;
use poros_lib::model::{EntryKind, LinkTarget};
use poros_lib::protocol::Protocol;
use poros_lib::session::{SessionInfo, SessionManager};
use poros_lib::settings::{ConnectionSettings, TransferSettings};
use poros_lib::ssh::proxy::{Proxy, ProxyKind};
use poros_lib::ssh::{AuthMethod, ConnectProfile, HostKeyApproval, Route};
use poros_lib::sync::{
    CompareMode, SyncAction, SyncChoice, SyncDirection, SyncManager, SyncOptions, SyncPlanView,
    SyncReason, SyncReport, SyncRequest, SyncRunRequest, SyncRunSummary,
};
use poros_lib::transfer::{
    Direction, EnqueueRequest, ExistsAction, JobSnapshot, JobState, TransferItem, TransferList,
    TransferManager,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

/// The window label sessions belong to.
const OWNER: &str = "main";
const MEBIBYTE: usize = 1024 * 1024;

struct Server {
    port: u16,
    user: String,
    password: String,
}

fn server() -> Option<Server> {
    let port = std::env::var("POROS_TEST_SSH_PORT").ok()?.parse().ok()?;
    Some(Server {
        port,
        user: std::env::var("POROS_TEST_SSH_USER").unwrap_or_else(|_| "poros".into()),
        password: std::env::var("POROS_TEST_SSH_PASSWORD").unwrap_or_else(|_| "poros-pass".into()),
    })
}

fn profile(server: &Server, auth: AuthMethod) -> ConnectProfile {
    ConnectProfile {
        protocol: Protocol::Sftp,
        host: "127.0.0.1".into(),
        port: server.port,
        username: server.user.clone(),
        auth,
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

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/keys")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// A manager whose app known_hosts already trusts the test server.
async fn trusted_manager(server: &Server) -> (tempfile::TempDir, SessionManager) {
    trusted_manager_with(server, Events::default()).await
}

async fn trusted_manager_with(
    server: &Server,
    events: Events,
) -> (tempfile::TempDir, SessionManager) {
    let temp_dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(temp_dir.path().join("known_hosts"), events);
    let password = AuthMethod::Password {
        password: server.password.clone(),
    };
    let error = manager
        .connect(profile(server, password.clone()), None, OWNER)
        .await
        .err();
    if let Some(error) = error {
        let host_key = error
            .host_key
            .expect("first connect should ask about the host key");
        let info = manager
            .connect(
                profile(server, password),
                Some(HostKeyApproval::of(&host_key, true)),
                OWNER,
            )
            .await
            .unwrap();
        manager.disconnect(&info.id).await.unwrap();
    }
    (temp_dir, manager)
}

#[tokio::test]
async fn host_key_prompt_then_remembered() {
    let Some(server) = server() else { return };
    let temp_dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(temp_dir.path().join("known_hosts"), Events::default());
    let auth = AuthMethod::Password {
        password: server.password.clone(),
    };

    let error = manager
        .connect(profile(&server, auth.clone()), None, OWNER)
        .await
        .unwrap_err();
    // The server may already be in ~/.ssh/known_hosts on a dev machine.
    if error.kind == ErrorKind::HostKeyUnknown {
        let host_key = error.host_key.unwrap();
        assert!(host_key.fingerprint.starts_with("SHA256:"));

        let wrong = HostKeyApproval {
            fingerprint: "SHA256:not-it".into(),
            ..HostKeyApproval::of(&host_key, true)
        };
        let error = manager
            .connect(profile(&server, auth.clone()), Some(wrong), OWNER)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::HostKeyUnknown);

        let ok = HostKeyApproval::of(&host_key, true);
        let info = manager
            .connect(profile(&server, auth.clone()), Some(ok), OWNER)
            .await
            .unwrap();
        manager.disconnect(&info.id).await.unwrap();
    }

    let info = manager
        .connect(profile(&server, auth), None, OWNER)
        .await
        .unwrap();
    manager.disconnect(&info.id).await.unwrap();
}

#[tokio::test]
async fn connects_with_fixed_socket_buffers() {
    let Some(server) = server() else { return };
    let (_dir, manager) = trusted_manager(&server).await;
    let password = AuthMethod::Password {
        password: server.password.clone(),
    };
    let info = manager
        .connect(
            ConnectProfile {
                receive_buffer_kib: Some(128),
                send_buffer_kib: Some(128),
                ..profile(&server, password)
            },
            None,
            OWNER,
        )
        .await
        .unwrap();
    manager.disconnect(&info.id).await.unwrap();
}

#[tokio::test]
async fn password_auth_and_wrong_password() {
    let Some(server) = server() else { return };
    let (_dir, manager) = trusted_manager(&server).await;
    let error = manager
        .connect(
            profile(
                &server,
                AuthMethod::Password {
                    password: "wrong".into(),
                },
            ),
            None,
            OWNER,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthFailed, "{}", error.message);
}

#[tokio::test]
async fn every_key_format_authenticates() {
    let Some(server) = server() else { return };
    let (_dir, manager) = trusted_manager(&server).await;
    let mut files: Vec<(String, Option<String>)> = Vec::new();
    for name in ["rsa", "ed25519", "ecdsa256", "ecdsa384", "ecdsa521"] {
        for version in ["v2", "v3"] {
            files.push((format!("{name}-{version}-plain.ppk"), None));
            files.push((
                format!("{name}-{version}-enc.ppk"),
                Some("poros-test".into()),
            ));
        }
    }
    files.push((
        "ed25519-v3-argon2i-enc.ppk".into(),
        Some("poros-test".into()),
    ));
    files.push((
        "ed25519-v3-argon2d-enc.ppk".into(),
        Some("poros-test".into()),
    ));
    files.push(("nocomment-v3-plain.ppk".into(), None));
    files.push(("openssh-ed25519".into(), None));
    files.push(("openssh-ed25519-enc".into(), Some("poros-test".into())));
    files.push(("pem-rsa".into(), None));
    files.push(("pem-rsa-enc".into(), Some("poros-test".into())));
    files.push(("pkcs8-ecdsa".into(), None));
    files.push(("pkcs8-ecdsa-enc".into(), Some("poros-test".into())));
    files.push(("pkcs8-ecdsa-scrypt-enc".into(), Some("poros-test".into())));

    for (file, passphrase) in files {
        let auth = AuthMethod::PublicKey {
            key_path: fixture(&file),
            passphrase,
        };
        let info = manager
            .connect(profile(&server, auth), None, OWNER)
            .await
            .unwrap_or_else(|error| panic!("{file}: {}", error.message));
        manager.disconnect(&info.id).await.unwrap();
    }
}

#[tokio::test]
async fn browse_and_manage_files() {
    let Some(server) = server() else { return };
    let (_dir, manager) = trusted_manager(&server).await;
    let info = manager
        .connect(
            profile(
                &server,
                AuthMethod::Password {
                    password: server.password.clone(),
                },
            ),
            None,
            OWNER,
        )
        .await
        .unwrap();
    let session = manager.get(&info.id).await.unwrap();
    let fs = session.sftp().unwrap();

    let scratch = format!("poros-test-{}", std::process::id());
    let root = fs.make_dir("~", &scratch).await.unwrap();
    let sub = fs.make_dir(&root, "sub").await.unwrap();
    fs.make_dir(&sub, "deeper").await.unwrap();
    let dup = fs.make_dir(&root, "sub").await.unwrap_err();
    assert_eq!(dup.kind, ErrorKind::AlreadyExists);

    let listing = fs.list_dir(&root).await.unwrap();
    assert_eq!(listing.path, root);
    assert_eq!(listing.parent.as_deref(), Some(info.home.as_str()));
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].kind, EntryKind::Dir);

    let renamed = fs.rename(&sub, "renamed").await.unwrap();
    assert!(renamed.ends_with("/renamed"));

    let created = session.files().make_file(&root, "new.txt").await.unwrap();
    assert_eq!(created, format!("{root}/new.txt"));
    assert_eq!(
        fs.stat(&created).await.unwrap().map(|stat| stat.size),
        Some(0)
    );
    let kept = fs.make_file(&renamed, "kept.txt").await.unwrap();
    let handle = fs.open_for_write(&kept, true, None).await.unwrap();
    fs.write_chunk(&handle, 0, b"kept".to_vec()).await.unwrap();
    fs.close_handle(handle).await.unwrap();
    let taken = fs.make_file(&renamed, "kept.txt").await.unwrap_err();
    assert_eq!(taken.kind, ErrorKind::AlreadyExists);
    assert_eq!(fs.read_to_end(&kept, 1024).await.unwrap(), b"kept");
    let folder_taken = session
        .files()
        .make_file(&root, "renamed")
        .await
        .unwrap_err();
    assert_eq!(folder_taken.kind, ErrorKind::AlreadyExists);

    // Symlinks are resolved so the UI can navigate into linked folders.
    let home = fs.list_dir("~").await.unwrap();
    if let Some(link) = home.entries.iter().find(|entry| entry.name == "data-link") {
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(link.link_target, Some(LinkTarget::Dir));
    }
    if let Some(link) = home
        .entries
        .iter()
        .find(|entry| entry.name == "broken-link")
    {
        assert_eq!(link.link_target, Some(LinkTarget::Broken));
    }

    fs.delete(std::slice::from_ref(&root)).await.unwrap();
    let error = fs.list_dir(&root).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);

    manager.disconnect(&info.id).await.unwrap();
    let error = manager.get(&info.id).await.err().unwrap();
    assert_eq!(error.kind, ErrorKind::SessionNotFound);
}

/// Deterministic bytes that do not compress, so a misplaced piece shows up.
fn pattern(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn write_tree(root: &Path) {
    std::fs::create_dir_all(root.join("nested/deeper")).unwrap();
    std::fs::create_dir_all(root.join("empty folder")).unwrap();
    std::fs::write(root.join("a.txt"), pattern(1024, 1)).unwrap();
    std::fs::write(root.join("empty.bin"), b"").unwrap();
    std::fs::write(root.join("large.bin"), pattern(20 * MEBIBYTE + 12345, 2)).unwrap();
    std::fs::write(root.join("nested/b.txt"), pattern(70_000, 3)).unwrap();
    std::fs::write(root.join("nested/deeper/c.bin"), pattern(3 * MEBIBYTE, 4)).unwrap();
}

/// Every file and folder under `root`, relative to it, with file contents.
fn read_tree(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut items = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if path.is_dir() {
                items.push((relative, None));
                pending.push(path);
            } else {
                items.push((relative, Some(std::fs::read(&path).unwrap())));
            }
        }
    }
    items.sort();
    items
}

fn transfer_settings() -> TransferSettings {
    TransferSettings {
        workers: 4,
        segment_threshold_mib: 1,
        exists_action: ExistsAction::Overwrite,
        retry_attempts: 0,
        ..TransferSettings::default()
    }
}

struct TransferFixture {
    _known_hosts: tempfile::TempDir,
    local: tempfile::TempDir,
    manager: Arc<SessionManager>,
    session: SessionInfo,
    /// Absolute remote scratch folder, removed on drop.
    remote: String,
}

impl TransferFixture {
    async fn new(server: &Server, name: &str) -> Self {
        let (known_hosts, manager) = trusted_manager(server).await;
        let manager = Arc::new(manager);
        let session = manager
            .connect(
                profile(
                    server,
                    AuthMethod::Password {
                        password: server.password.clone(),
                    },
                ),
                None,
                OWNER,
            )
            .await
            .unwrap();
        let fs = manager
            .get(&session.id)
            .await
            .unwrap()
            .sftp()
            .unwrap()
            .clone();
        let scratch = format!("poros-{name}-{}", std::process::id());
        let existing = remote_path_join(&session.home, &scratch);
        let _ = fs.delete(std::slice::from_ref(&existing)).await;
        let remote = fs.make_dir("~", &scratch).await.unwrap();
        Self {
            _known_hosts: known_hosts,
            local: tempfile::tempdir().unwrap(),
            manager,
            session,
            remote,
        }
    }

    fn transfers(&self, settings: TransferSettings) -> TransferManager {
        TransferManager::new(self.manager.clone(), Events::default(), settings)
    }

    async fn upload(&self, transfers: &TransferManager, sources: &[PathBuf], target: &str) {
        let items = sources
            .iter()
            .map(|source| TransferItem {
                path: source.to_string_lossy().into_owned(),
                name: source.file_name().unwrap().to_string_lossy().into_owned(),
                is_dir: source.is_dir(),
                size: source.metadata().unwrap().len(),
            })
            .collect();
        self.enqueue(transfers, Direction::Upload, target, items)
            .await;
    }

    async fn download(&self, transfers: &TransferManager, sources: &[&str], target: &Path) {
        let fs = self
            .manager
            .get(&self.session.id)
            .await
            .unwrap()
            .sftp()
            .unwrap()
            .clone();
        let mut items = Vec::new();
        for source in sources {
            let parent = source.rsplit_once('/').unwrap().0;
            let listing = fs.list_dir(parent).await.unwrap();
            let entry = listing
                .entries
                .into_iter()
                .find(|entry| entry.path == *source)
                .unwrap_or_else(|| panic!("{source} is not on the server"));
            items.push(TransferItem {
                path: entry.path,
                name: entry.name,
                is_dir: entry.kind == EntryKind::Dir,
                size: entry.size,
            });
        }
        self.enqueue(
            transfers,
            Direction::Download,
            &target.to_string_lossy(),
            items,
        )
        .await;
    }

    async fn enqueue(
        &self,
        transfers: &TransferManager,
        direction: Direction,
        target: &str,
        items: Vec<TransferItem>,
    ) {
        transfers
            .enqueue(EnqueueRequest {
                session_id: self.session.id.clone(),
                source_session_id: None,
                direction,
                target_directory: target.to_string(),
                items,
            })
            .await
            .unwrap();
    }

    async fn remote_bytes(&self, path: &str) -> Vec<u8> {
        let target = self.local.path().join("fetched");
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(&target).unwrap();
        let transfers = self.transfers(transfer_settings());
        self.download(&transfers, &[path], &target).await;
        wait_until_settled(&transfers).await;
        let name = path.rsplit_once('/').unwrap().1;
        std::fs::read(target.join(name)).unwrap()
    }

    async fn close(self) {
        let fs = self
            .manager
            .get(&self.session.id)
            .await
            .unwrap()
            .sftp()
            .unwrap()
            .clone();
        fs.delete(std::slice::from_ref(&self.remote)).await.unwrap();
        self.manager.disconnect(&self.session.id).await.unwrap();
    }
}

fn remote_path_join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

/// A local port that carries connections to the test server, so a test can count the bytes
/// that really crossed the connection, and cut it as an unstable link does.
struct Relay {
    port: u16,
    to_server: Arc<AtomicU64>,
    from_server: Arc<AtomicU64>,
    carried: Arc<Mutex<Vec<AbortHandle>>>,
}

impl Relay {
    async fn start(server_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Self {
            port: listener.local_addr().unwrap().port(),
            to_server: Arc::default(),
            from_server: Arc::default(),
            carried: Arc::default(),
        };
        let (to_server, from_server) = (relay.to_server.clone(), relay.from_server.clone());
        let carried = relay.carried.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(("127.0.0.1", server_port)).await else {
                    continue;
                };
                let (from_client, to_client) = client.into_split();
                let (from_server_side, to_server_side) = server.into_split();
                let (sent, received) = (to_server.clone(), from_server.clone());
                // Either side closing, or the task being aborted, closes both.
                let connection = tokio::spawn(async move {
                    tokio::select! {
                        () = carry(from_client, to_server_side, sent) => {}
                        () = carry(from_server_side, to_client, received) => {}
                    }
                });
                carried.lock().unwrap().push(connection.abort_handle());
            }
        });
        relay
    }

    /// The test server, reached through this relay.
    fn in_front_of(&self, server: Server) -> Server {
        Server {
            port: self.port,
            ..server
        }
    }

    /// Bytes carried so far in the direction a transfer's file data goes.
    fn carried(&self, direction: Direction) -> u64 {
        match direction {
            Direction::Download => self.from_server.load(Ordering::SeqCst),
            Direction::Upload | Direction::Relay => self.to_server.load(Ordering::SeqCst),
        }
    }

    fn connections(&self) -> usize {
        self.carried.lock().unwrap().len()
    }

    /// Drops every connection opened after the first `kept`.
    fn cut_after(&self, kept: usize) {
        for connection in self.carried.lock().unwrap().iter().skip(kept) {
            connection.abort();
        }
    }

    /// Waits until nothing has crossed for a moment, so what a stopped transfer still had
    /// under way is not counted as moved afterwards.
    async fn quiet(&self) {
        let total = || self.carried(Direction::Upload) + self.carried(Direction::Download);
        let mut before = total();
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = total();
            if now == before {
                return;
            }
            before = now;
        }
    }
}

async fn carry(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, count: Arc<AtomicU64>) {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer).await {
            Ok(read) if read > 0 => {
                if to.write_all(&buffer[..read]).await.is_err() {
                    return;
                }
                count.fetch_add(read as u64, Ordering::SeqCst);
            }
            _ => return,
        }
    }
}

/// What tells a transfer that continued from one that started over, which the finished file
/// cannot: starting over moves the whole file again and says so in the log, and either way
/// the result has the right bytes.
fn assert_continued(log: &[String], moved: u64, size: usize) {
    assert!(
        moved < size as u64,
        "{moved} bytes crossed the connection to finish a file of {size}, so it started over: {log:#?}"
    );
    let started_over: Vec<&String> = log
        .iter()
        .filter(|message| {
            message.contains("starting it over") || message.contains("continuing from there")
        })
        .collect();
    assert!(started_over.is_empty(), "{started_over:#?}");
}

/// Waits until nothing is queued or running, tracking the most workers any job had at once.
async fn wait_until_settled(transfers: &TransferManager) -> (TransferList, u32) {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut most_connections = 0;
    loop {
        let list = transfers.list();
        most_connections = list
            .jobs
            .iter()
            .map(|job| job.connections)
            .fold(most_connections, u32::max);
        let counts = &list.stats.counts;
        if counts.queued == 0 && counts.running == 0 {
            return (list, most_connections);
        }
        assert!(
            Instant::now() < deadline,
            "transfers did not finish: {counts:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_all_done(list: &TransferList) {
    let unfinished: Vec<&JobSnapshot> = list
        .jobs
        .iter()
        .filter(|job| job.state != JobState::Done)
        .collect();
    assert!(unfinished.is_empty(), "{unfinished:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transfer_tree_both_ways_with_parallel_workers() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "tree").await;
    let source = fixture.local.path().join("tree");
    write_tree(&source);

    // Slow enough that idle workers have time to join the large file.
    let transfers = fixture.transfers(TransferSettings {
        upload_limit_kib: 24 * 1024,
        ..transfer_settings()
    });
    fixture
        .upload(&transfers, std::slice::from_ref(&source), &fixture.remote)
        .await;
    let (list, most_connections) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert!(most_connections > 1, "the large upload was not split");
    drop(transfers);

    let transfers = fixture.transfers(transfer_settings());
    let downloaded = fixture.local.path().join("downloaded");
    std::fs::create_dir_all(&downloaded).unwrap();
    let remote_tree = remote_path_join(&fixture.remote, "tree");
    fixture
        .download(&transfers, &[&remote_tree], &downloaded)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert_eq!(read_tree(&downloaded.join("tree")), read_tree(&source));

    // Without separate connections every worker uses a channel of the browsing connection.
    let shared = fixture.local.path().join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    drop(transfers);
    let transfers = fixture.transfers(TransferSettings {
        separate_connections: false,
        ..transfer_settings()
    });
    let large = remote_path_join(&remote_tree, "large.bin");
    fixture.download(&transfers, &[&large], &shared).await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert_eq!(
        std::fs::read(shared.join("large.bin")).unwrap(),
        std::fs::read(source.join("large.bin")).unwrap()
    );
    drop(transfers);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transfer_conflicts_and_resume() {
    let Some(server) = server() else { return };
    let relay = Relay::start(server.port).await;
    let server = relay.in_front_of(server);
    let fixture = TransferFixture::new(&server, "conflicts").await;
    let source = fixture.local.path().join("source");
    write_tree(&source);
    let small = source.join("a.txt");
    let large = source.join("large.bin");
    let large_bytes = std::fs::read(&large).unwrap();

    let transfers = fixture.transfers(transfer_settings());
    fixture
        .upload(&transfers, &[small.clone(), large.clone()], &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    transfers.clear(&[JobState::Done]);

    // Asking leaves the job waiting; renaming keeps both files.
    transfers.configure(TransferSettings {
        exists_action: ExistsAction::Ask,
        ..transfer_settings()
    });
    fixture
        .upload(&transfers, std::slice::from_ref(&small), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    let job = &list.jobs[0];
    assert_eq!(job.state, JobState::Conflict);
    assert_eq!(job.conflict.as_ref().unwrap().target_size, 1024);
    transfers.resolve(job.id, ExistsAction::Rename, false);
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert_eq!(list.jobs[0].name, "a (1).txt");
    let renamed = remote_path_join(&fixture.remote, "a (1).txt");
    assert_eq!(
        fixture.remote_bytes(&renamed).await,
        std::fs::read(&small).unwrap()
    );
    transfers.clear(&[JobState::Done]);

    transfers.configure(TransferSettings {
        exists_action: ExistsAction::Skip,
        ..transfer_settings()
    });
    fixture
        .upload(&transfers, std::slice::from_ref(&small), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_eq!(list.jobs[0].state, JobState::Skipped);
    transfers.clear(&[JobState::Skipped]);

    // Resuming keeps what is already there when every check is off, so a mark in the second
    // of its 4 MiB parts survives.
    let downloads = fixture.local.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let mark = 5 * MEBIBYTE..5 * MEBIBYTE + 512;
    let mut partial = large_bytes[..7 * MEBIBYTE].to_vec();
    partial[mark.clone()].fill(0);
    let resuming = TransferSettings {
        exists_action: ExistsAction::Resume,
        ..transfer_settings()
    };
    let remote_large = remote_path_join(&fixture.remote, "large.bin");
    let resume_with = |settings: TransferSettings| {
        std::fs::write(downloads.join("large.bin"), &partial).unwrap();
        transfers.configure(settings);
    };
    resume_with(TransferSettings {
        verify_checksums: false,
        verify_resume: false,
        ..resuming.clone()
    });
    fixture
        .download(&transfers, &[&remote_large], &downloads)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let mut marked = large_bytes.clone();
    marked[mark].fill(0);
    assert_eq!(std::fs::read(downloads.join("large.bin")).unwrap(), marked);
    transfers.clear(&[JobState::Done]);
    drop(transfers);

    // With the checks on, as they are by default, the marked part is found and sent again:
    // before resuming, by comparing the part already there, which keeps the good part before
    // it, and otherwise by the checksum after the file, which repairs the one damaged part.
    // The log and the bytes moved tell that apart from starting over, which the result cannot.
    for (settings, expected) in [
        (
            resuming.clone(),
            "The part of large.bin already transferred differs from the source after 4.0 MB; continuing from there",
        ),
        (
            TransferSettings {
                verify_resume: false,
                ..resuming.clone()
            },
            "in 1 of its 6 parts; sent 4.0 MB of it again",
        ),
    ] {
        std::fs::write(downloads.join("large.bin"), &partial).unwrap();
        let events = Events::keeping_startup_log();
        let transfers = TransferManager::new(fixture.manager.clone(), events.clone(), settings);
        relay.quiet().await;
        let before = relay.carried(Direction::Download);
        fixture
            .download(&transfers, &[&remote_large], &downloads)
            .await;
        assert_all_done(&wait_until_settled(&transfers).await.0);
        let moved = relay.carried(Direction::Download) - before;
        drop(transfers);
        assert_eq!(
            std::fs::read(downloads.join("large.bin")).unwrap(),
            large_bytes
        );
        let log = log_messages(&events);
        assert!(
            log.iter().any(|message| message.contains(expected)),
            "{log:#?}"
        );
        assert!(
            !log.iter()
                .any(|message| message.contains("starting it over")),
            "{log:#?}"
        );
        assert!(
            moved < large_bytes.len() as u64,
            "{moved} bytes were downloaded onto a file that had 4 MiB of {} right",
            large_bytes.len()
        );
    }

    // A paused download keeps its complete part and continues from there.
    std::fs::remove_file(downloads.join("large.bin")).unwrap();
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(
        fixture.manager.clone(),
        events.clone(),
        TransferSettings {
            download_limit_kib: 4 * 1024,
            ..transfer_settings()
        },
    );
    fixture
        .download(&transfers, &[&remote_large], &downloads)
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let id = loop {
        let list = transfers.list();
        if let Some(job) = list.jobs.first() {
            if job.transferred > 6 * MEBIBYTE as u64 {
                break job.id;
            }
        }
        assert!(Instant::now() < deadline, "the download did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    transfers.pause(&[id]);
    let (list, _) = wait_until_settled(&transfers).await;
    assert_eq!(list.jobs[0].state, JobState::Paused);
    // The unfinished file waits under a temporary name.
    assert!(!downloads.join("large.bin").exists());
    let kept = std::fs::read(downloads.join(".large.bin.poros-part")).unwrap();
    assert!(!kept.is_empty() && kept.len() < large_bytes.len());
    assert_eq!(kept[..], large_bytes[..kept.len()]);

    relay.quiet().await;
    let before = relay.carried(Direction::Download);
    transfers.configure(transfer_settings());
    transfers.resume(&[id]);
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let moved = relay.carried(Direction::Download) - before;
    assert_eq!(
        std::fs::read(downloads.join("large.bin")).unwrap(),
        large_bytes
    );
    assert!(!downloads.join(".large.bin.poros-part").exists());
    drop(transfers);
    assert!(moved >= (large_bytes.len() - kept.len()) as u64);
    assert_continued(&log_messages(&events), moved, large_bytes.len());
    fixture.close().await;
}

/// Waits for a running upload to pass `bytes`, then pauses it.
async fn pause_after(transfers: &TransferManager, bytes: u64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let id = loop {
        let list = transfers.list();
        if let Some(job) = list.jobs.iter().find(|job| job.transferred > bytes) {
            break job.id;
        }
        assert!(Instant::now() < deadline, "the transfer did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    transfers.pause(&[id]);
    let (list, _) = wait_until_settled(transfers).await;
    assert_eq!(list.jobs[0].state, JobState::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_files_stay_whole_and_the_queue_survives_a_restart() {
    let Some(server) = server() else { return };
    let relay = Relay::start(server.port).await;
    let server = relay.in_front_of(server);
    let fixture = TransferFixture::new(&server, "replace").await;
    let session = fixture.manager.get(&fixture.session.id).await.unwrap();
    let fs = session.sftp().unwrap();
    let source = fixture.local.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let file = source.join("data.bin");
    let old_bytes = pattern(3 * MEBIBYTE + 99, 4);
    let new_bytes = pattern(12 * MEBIBYTE + 4321, 5);
    let remote_file = remote_path_join(&fixture.remote, "data.bin");
    let remote_partial = remote_path_join(&fixture.remote, ".data.bin.poros-part");
    // Whole files over SFTP; rsync keeps its own temporary files.
    let checked = TransferSettings {
        verify_checksums: true,
        delta_transfers: false,
        ..transfer_settings()
    };

    // Uploads and downloads checked against the server's sha256sum.
    std::fs::write(&file, &old_bytes).unwrap();
    let transfers = fixture.transfers(checked.clone());
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let downloads = fixture.local.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    fixture
        .download(&transfers, &[&remote_file], &downloads)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    assert_eq!(
        std::fs::read(downloads.join("data.bin")).unwrap(),
        old_bytes
    );
    drop(transfers);

    // While a replacement is unfinished, the old file stays whole under its name.
    std::fs::write(&file, &new_bytes).unwrap();
    let queue_file = fixture.local.path().join("transfers.json");
    let transfers = fixture.transfers(TransferSettings {
        upload_limit_kib: 4 * 1024,
        ..checked.clone()
    });
    transfers.keep_queue_in(queue_file.clone());
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    pause_after(&transfers, 4 * MEBIBYTE as u64).await;
    assert!(fs.stat(&remote_partial).await.unwrap().is_some());
    assert_eq!(fixture.remote_bytes(&remote_file).await, old_bytes);
    transfers.save_queue();
    drop(transfers);

    // The next start finds the paused upload and continues it from where it stopped.
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(fixture.manager.clone(), events.clone(), checked.clone());
    transfers.keep_queue_in(queue_file.clone());
    let list = transfers.list();
    assert_eq!(list.jobs.len(), 1);
    assert_eq!(list.jobs[0].state, JobState::Paused);
    assert!(list.jobs[0].transferred > 0);
    relay.quiet().await;
    let before = relay.carried(Direction::Upload);
    transfers.resume(&[list.jobs[0].id]);
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let moved = relay.carried(Direction::Upload) - before;
    assert_continued(&log_messages(&events), moved, new_bytes.len());
    assert_eq!(fixture.remote_bytes(&remote_file).await, new_bytes);
    assert!(fs.stat(&remote_partial).await.unwrap().is_none());
    transfers.clear(&[JobState::Done]);
    transfers.save_queue();
    assert!(!queue_file.exists());

    // Removing an unfinished upload deletes its temporary file.
    transfers.configure(TransferSettings {
        upload_limit_kib: 4 * 1024,
        ..checked
    });
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    pause_after(&transfers, MEBIBYTE as u64).await;
    assert!(fs.stat(&remote_partial).await.unwrap().is_some());
    transfers.remove(&[transfers.list().jobs[0].id]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs.stat(&remote_partial).await.unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "the temporary file was left behind"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fixture.remote_bytes(&remote_file).await, new_bytes);
    drop(transfers);
    fixture.close().await;
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Interruption {
    /// The user pauses the transfer and resumes it.
    Pause,
    /// Every connection of the transfer drops, and it reconnects by itself.
    LostConnection,
}

/// With the settings Poros ships with, a transfer stopped part of the way continues from
/// there once the server has hashed what is already in place. What is in place is compared
/// by a different command when it is longer than one 4 MiB part, so both lengths are tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_transfers_continue_where_they_stopped() {
    let Some(server) = server() else { return };
    let relay = Relay::start(server.port).await;
    let server = relay.in_front_of(server);
    let fixture = TransferFixture::new(&server, "continue").await;
    let browsing_connections = relay.connections();
    let session = fixture.manager.get(&fixture.session.id).await.unwrap();
    let fs = session.sftp().unwrap();

    let source = fixture.local.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let large = pattern(20 * MEBIBYTE + 12345, 21);
    let small = pattern(6 * MEBIBYTE + 77, 22);
    std::fs::write(source.join("large.bin"), &large).unwrap();
    std::fs::write(source.join("small.bin"), &small).unwrap();
    let seeding = fixture.transfers(TransferSettings::default());
    fixture
        .upload(&seeding, std::slice::from_ref(&source), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&seeding).await.0);
    drop(seeding);
    let remote_source = remote_path_join(&fixture.remote, "source");

    let cases = [
        (
            Direction::Download,
            "large.bin",
            &large,
            Interruption::Pause,
        ),
        (Direction::Upload, "large.bin", &large, Interruption::Pause),
        (
            Direction::Download,
            "small.bin",
            &small,
            Interruption::Pause,
        ),
        (Direction::Upload, "small.bin", &small, Interruption::Pause),
        (
            Direction::Download,
            "large.bin",
            &large,
            Interruption::LostConnection,
        ),
        (
            Direction::Upload,
            "large.bin",
            &large,
            Interruption::LostConnection,
        ),
    ];
    for (number, (direction, name, bytes, interruption)) in cases.into_iter().enumerate() {
        let case = format!("{direction:?} of {name} with {interruption:?}");
        // Slow enough to stop the file about a third of the way: past the first part of the
        // large file, inside the only part of the small one.
        let stop_after = bytes.len() as u64 * 3 / 10;
        let limit_kib = (bytes.len() / 5 / 1024) as u32;
        let limited = match direction {
            Direction::Download => TransferSettings {
                download_limit_kib: limit_kib,
                ..TransferSettings::default()
            },
            _ => TransferSettings {
                upload_limit_kib: limit_kib,
                ..TransferSettings::default()
            },
        };
        let events = Events::keeping_startup_log();
        let transfers = TransferManager::new(fixture.manager.clone(), events.clone(), limited);
        let local_folder = fixture.local.path().join(format!("case-{number}"));
        std::fs::create_dir_all(&local_folder).unwrap();
        let remote_folder = remote_path_join(&fixture.remote, &format!("case-{number}"));
        match direction {
            Direction::Download => {
                let remote_file = remote_path_join(&remote_source, name);
                fixture
                    .download(&transfers, &[&remote_file], &local_folder)
                    .await;
            }
            _ => {
                fs.ensure_dir(&remote_folder).await.unwrap();
                fixture
                    .upload(&transfers, &[source.join(name)], &remote_folder)
                    .await;
            }
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let id = loop {
            let list = transfers.list();
            if let Some(job) = list.jobs.iter().find(|job| job.transferred > stop_after) {
                break job.id;
            }
            assert!(Instant::now() < deadline, "{case}: it did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        match interruption {
            Interruption::Pause => {
                transfers.pause(&[id]);
                let (list, _) = wait_until_settled(&transfers).await;
                assert_eq!(list.jobs[0].state, JobState::Paused, "{case}");
                relay.quiet().await;
            }
            Interruption::LostConnection => relay.cut_after(browsing_connections),
        }
        let before = relay.carried(direction);
        transfers.configure(TransferSettings::default());
        if interruption == Interruption::Pause {
            transfers.resume(&[id]);
        }
        let (list, _) = wait_until_settled(&transfers).await;
        let moved = relay.carried(direction) - before;
        drop(transfers);
        let log = log_messages(&events);
        assert_eq!(
            list.jobs[0].state,
            JobState::Done,
            "{case}: {:?}, {log:#?}",
            list.jobs[0].error
        );

        let result = match direction {
            Direction::Download => std::fs::read(local_folder.join(name)).unwrap(),
            _ => {
                fixture
                    .remote_bytes(&remote_path_join(&remote_folder, name))
                    .await
            }
        };
        assert!(
            result == *bytes,
            "{case}: the result differs from the source"
        );
        assert_continued(&log, moved, bytes.len());
        if interruption == Interruption::LostConnection {
            assert!(
                log.iter().any(
                    |message| message.contains(&format!("dropped during {name} ("))
                        && message.ends_with("reconnected, and the file goes again")
                ),
                "{case}: {log:#?}"
            );
        }
    }
    fixture.close().await;
}

fn log_messages(events: &Events) -> Vec<String> {
    events
        .take_startup_log()
        .into_iter()
        .map(|record| record.message)
        .collect()
}

/// `count` small files of different sizes in `root`.
fn write_many(root: &Path, count: usize, size: usize) {
    std::fs::create_dir_all(root).unwrap();
    for index in 0..count {
        let contents = pattern(size + index * 13, index as u64 + 1);
        std::fs::write(root.join(format!("file-{index:03}.bin")), contents).unwrap();
    }
}

/// Downloads a server folder next to `source` and checks it holds the same files.
async fn assert_same_on_server(fixture: &TransferFixture, source: &Path, remote: &str) {
    let back = fixture.local.path().join("back");
    let _ = std::fs::remove_dir_all(&back);
    std::fs::create_dir_all(&back).unwrap();
    let transfers = fixture.transfers(transfer_settings());
    fixture.download(&transfers, &[remote], &back).await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let name = source.file_name().unwrap();
    assert!(read_tree(&back.join(name)) == read_tree(source));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_past_the_servers_session_limit_wait_their_turn() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "session-limit").await;
    let source = fixture.local.path().join("many");
    write_many(&source, 240, 4096);

    // Every worker opens a channel on the browsing connection, past the 10 sessions OpenSSH
    // allows on one connection by default. No retries: a file that ran into the limit would
    // fail.
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(
        fixture.manager.clone(),
        events.clone(),
        TransferSettings {
            workers: 16,
            separate_connections: false,
            ..transfer_settings()
        },
    );
    fixture
        .upload(&transfers, std::slice::from_ref(&source), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    let log = log_messages(&events);
    assert_eq!(list.stats.counts.failed, 0, "{log:#?}");
    assert_all_done(&list);
    assert_same_on_server(
        &fixture,
        &source,
        &remote_path_join(&fixture.remote, "many"),
    )
    .await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_go_again_when_their_connection_drops() {
    let Some(server) = server() else { return };
    let relay = Relay::start(server.port).await;
    let server = relay.in_front_of(server);
    let fixture = TransferFixture::new(&server, "dropped").await;
    let browsing_connections = relay.connections();
    let source = fixture.local.path().join("dropped");
    write_many(&source, 160, 192 * 1024);

    // Slow enough to cut the connections twice while files are on their way. No retries: a
    // file whose connection dropped would fail unless it goes again on a new one.
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(
        fixture.manager.clone(),
        events.clone(),
        TransferSettings {
            workers: 8,
            upload_limit_kib: 6 * 1024,
            ..transfer_settings()
        },
    );
    fixture
        .upload(&transfers, std::slice::from_ref(&source), &fixture.remote)
        .await;
    for moved in [1, 2] {
        let deadline = Instant::now() + Duration::from_secs(30);
        while relay.carried(Direction::Upload) < moved * 8 * MEBIBYTE as u64 {
            assert!(Instant::now() < deadline, "the upload did not get going");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        relay.cut_after(browsing_connections);
    }
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    let log = log_messages(&events);
    assert_eq!(list.stats.counts.failed, 0, "{log:#?}");
    assert_all_done(&list);
    let dropped: Vec<&String> = log
        .iter()
        .filter(|message| message.contains("dropped during"))
        .collect();
    assert!(!dropped.is_empty(), "{log:#?}");
    for message in dropped {
        // Why it dropped, as the connection reported it, not a bare "closed".
        assert!(
            message.ends_with("reconnected, and the file goes again")
                && !message.contains("(The connection was closed)"),
            "{message}"
        );
    }
    assert_same_on_server(
        &fixture,
        &source,
        &remote_path_join(&fixture.remote, "dropped"),
    )
    .await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_parts_are_repaired_and_published_checksums_checked() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "integrity").await;
    let source = fixture.local.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let file = source.join("data.bin");
    let bytes = pattern(20 * MEBIBYTE + 777, 9);
    let remote_file = remote_path_join(&fixture.remote, "data.bin");

    // An upload resumed onto a copy whose start is damaged, with the check before resuming
    // off: the checksum after the file finds the one damaged part and sends only it again.
    let mut damaged = bytes[..9 * MEBIBYTE].to_vec();
    damaged[100..200].fill(0xff);
    std::fs::write(&file, &damaged).unwrap();
    let unchecked = fixture.transfers(TransferSettings {
        verify_checksums: false,
        ..transfer_settings()
    });
    fixture
        .upload(&unchecked, std::slice::from_ref(&file), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&unchecked).await.0);
    drop(unchecked);
    std::fs::write(&file, &bytes).unwrap();
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(
        fixture.manager.clone(),
        events.clone(),
        TransferSettings {
            exists_action: ExistsAction::Resume,
            verify_resume: false,
            ..transfer_settings()
        },
    );
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    drop(transfers);
    let log = log_messages(&events);
    assert!(
        log.iter()
            .any(|message| message.contains("in 1 of its 6 parts; sent 4.0 MB of it again")),
        "{log:#?}"
    );
    assert!(
        log.iter()
            .any(|message| message.contains("part by part, so a damaged part")),
        "{log:#?}"
    );
    assert_eq!(fixture.remote_bytes(&remote_file).await, bytes);

    // Downloads are compared with the checksums and signatures published beside them.
    let published = source.join("published");
    std::fs::create_dir_all(&published).unwrap();
    let release = pattern(300_000, 10);
    std::fs::write(published.join("release.bin"), &release).unwrap();
    std::fs::write(published.join("tampered.bin"), pattern(1000, 11)).unwrap();
    let digest = |data: &[u8]| -> String {
        use sha2::Digest;
        sha2::Sha256::digest(data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    std::fs::write(
        published.join("SHA256SUMS"),
        format!(
            "{}  release.bin\n{}  tampered.bin\n",
            digest(&release),
            digest(b"something else")
        ),
    )
    .unwrap();
    // minisign 0.11's signature of "test", and the key it was made with.
    let key = "RWSFnlifK/v9WrmhvEB4DeXXEaTspaCu+Nqjr78raegjsROt2CILH1Fu";
    let signature = "untrusted comment: signature from minisign secret key\n\
RUSFnlifK/v9WuHGh691QJojrJUl0dG7Wk8r3X8+z9q+ZS8uSqWXcbRabb3PS6Sg9ZeO+cun0nIm6b2t73Wjfr9Lktj34NIgRgs=\n\
trusted comment: file:test\n\
b8QN6w9nN4iHOGzT0ZtAWu0ompwKIV0AbzYpASmLBK/h/eoAYgEHHv1o8tnMS49ecYBqp8a2A9O1g2hbm/0qCg==\n";
    std::fs::write(published.join("signed.bin"), b"test").unwrap();
    std::fs::write(published.join("signed.bin.minisig"), signature).unwrap();
    std::fs::write(published.join("forged.bin"), b"tset").unwrap();
    std::fs::write(published.join("forged.bin.minisig"), signature).unwrap();
    let transfers = fixture.transfers(transfer_settings());
    fixture
        .upload(
            &transfers,
            std::slice::from_ref(&published),
            &fixture.remote,
        )
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    drop(transfers);

    let downloads = fixture.local.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let events = Events::keeping_startup_log();
    let transfers = TransferManager::new(
        fixture.manager.clone(),
        events.clone(),
        TransferSettings {
            minisign_keys: vec![key.to_string()],
            ..transfer_settings()
        },
    );
    let remote_published = remote_path_join(&fixture.remote, "published");
    fixture
        .download(&transfers, &[&remote_published], &downloads)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    let state = |name: &str| {
        let job = list
            .jobs
            .iter()
            .find(|job| job.name == name)
            .unwrap_or_else(|| panic!("{name} was not queued"));
        (job.state, job.error.clone().unwrap_or_default())
    };
    for name in [
        "release.bin",
        "SHA256SUMS",
        "signed.bin",
        "signed.bin.minisig",
    ] {
        assert_eq!(state(name).0, JobState::Done, "{name}: {}", state(name).1);
    }
    let (tampered, error) = state("tampered.bin");
    assert_eq!(tampered, JobState::Failed);
    assert!(
        error.contains("does not match the SHA-256 checksum published in SHA256SUMS"),
        "{error}"
    );
    let (forged, error) = state("forged.bin");
    assert_eq!(forged, JobState::Failed);
    assert!(error.contains("minisign signature"), "{error}");
    let saved = downloads.join("published");
    assert_eq!(std::fs::read(saved.join("release.bin")).unwrap(), release);
    for name in [
        "tampered.bin",
        ".tampered.bin.poros-part",
        "forged.bin",
        ".forged.bin.poros-part",
    ] {
        assert!(!saved.join(name).exists(), "{name} was kept");
    }
    let log = log_messages(&events);
    assert!(
        log.iter()
            .any(|message| message
                == "release.bin matches the SHA-256 checksum published in SHA256SUMS"),
        "{log:#?}"
    );
    assert!(
        log.iter()
            .any(|message| message == "signed.bin has a good minisign signature (file:test)"),
        "{log:#?}"
    );

    // Written without a temporary file, a download that fails its published checksum is not
    // left under its name either.
    let in_place = fixture.local.path().join("in place");
    std::fs::create_dir_all(&in_place).unwrap();
    let remote_tampered = remote_path_join(&remote_published, "tampered.bin");
    let transfers = fixture.transfers(TransferSettings {
        temporary_files: false,
        ..transfer_settings()
    });
    fixture
        .download(&transfers, &[&remote_tampered], &in_place)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    assert_eq!(list.jobs[0].state, JobState::Failed);
    let error = list.jobs[0].error.clone().unwrap_or_default();
    assert!(error.ends_with("so it was not saved"), "{error}");
    assert!(!in_place.join("tampered.bin").exists());

    // Resumed onto a part that was already there, it is not the job's own to delete, so the
    // error says where it is instead.
    let tampered = pattern(1000, 11);
    std::fs::write(in_place.join("tampered.bin"), &tampered[..400]).unwrap();
    let transfers = fixture.transfers(TransferSettings {
        exists_action: ExistsAction::Resume,
        ..transfer_settings()
    });
    fixture
        .download(&transfers, &[&remote_tampered], &in_place)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    assert_eq!(list.jobs[0].state, JobState::Failed);
    let error = list.jobs[0].error.clone().unwrap_or_default();
    assert!(!error.contains("not saved"), "{error}");
    assert!(
        error.contains(&in_place.join("tampered.bin").display().to_string()),
        "{error}"
    );
    assert_eq!(
        std::fs::read(in_place.join("tampered.bin")).unwrap(),
        tampered
    );
    fixture.close().await;
}

/// A folder that may be entered but not listed, as with mode 0311, publishes nothing that can
/// be found, and the files in it still download.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_download_from_folders_that_cannot_be_listed() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "unlisted").await;
    let session = fixture.manager.get(&fixture.session.id).await.unwrap();
    let fs = session.sftp().unwrap();
    let source = fixture.local.path().join("closed");
    std::fs::create_dir_all(&source).unwrap();
    let bytes = pattern(300_000, 31);
    std::fs::write(source.join("inside.bin"), &bytes).unwrap();
    let transfers = fixture.transfers(transfer_settings());
    fixture
        .upload(&transfers, std::slice::from_ref(&source), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    drop(transfers);
    let closed = remote_path_join(&fixture.remote, "closed");
    fs.set_permissions(&closed, 0o311).await.unwrap();
    assert!(fs.list_dir(&closed).await.is_err());

    let downloads = fixture.local.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let events = Events::keeping_startup_log();
    let transfers =
        TransferManager::new(fixture.manager.clone(), events.clone(), transfer_settings());
    // Typed in or bookmarked: the folder cannot be listed to find the file.
    fixture
        .enqueue(
            &transfers,
            Direction::Download,
            &downloads.to_string_lossy(),
            vec![TransferItem {
                path: remote_path_join(&closed, "inside.bin"),
                name: "inside.bin".into(),
                is_dir: false,
                size: bytes.len() as u64,
            }],
        )
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    drop(transfers);
    fs.set_permissions(&closed, 0o755).await.unwrap();
    assert_all_done(&list);
    assert_eq!(std::fs::read(downloads.join("inside.bin")).unwrap(), bytes);
    let log = log_messages(&events);
    assert!(
        log.iter().any(|message| message.starts_with(&format!(
            "Could not list {closed} to look for published checksums and signatures"
        ))),
        "{log:#?}"
    );
    fixture.close().await;
}

/// A second account on the test server, named in `POROS_TEST_SFTP_ONLY_USER`, that may only
/// use SFTP (`ForceCommand internal-sftp`), so it runs no checksum command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_read_back_from_servers_without_checksum_commands() {
    let Some(mut server) = server() else { return };
    let Ok(user) = std::env::var("POROS_TEST_SFTP_ONLY_USER") else {
        return;
    };
    server.user = user;
    let fixture = TransferFixture::new(&server, "read-back").await;
    let source = fixture.local.path().join("source");
    write_tree(&source);
    let events = Events::keeping_startup_log();
    let transfers =
        TransferManager::new(fixture.manager.clone(), events.clone(), transfer_settings());
    fixture
        .upload(&transfers, std::slice::from_ref(&source), &fixture.remote)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    let downloads = fixture.local.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let remote_source = remote_path_join(&fixture.remote, "source");
    fixture
        .download(&transfers, &[&remote_source], &downloads)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    assert_eq!(read_tree(&downloads.join("source")), read_tree(&source));
    transfers.clear(&[JobState::Done]);

    // A damaged part of a resumed download is found by reading back, and repaired.
    let large = std::fs::read(source.join("large.bin")).unwrap();
    let mut partial = large[..9 * MEBIBYTE].to_vec();
    partial[5 * MEBIBYTE..5 * MEBIBYTE + 10].fill(0);
    let resumed = downloads.join("resumed");
    std::fs::create_dir_all(&resumed).unwrap();
    std::fs::write(resumed.join("large.bin"), &partial).unwrap();
    transfers.configure(TransferSettings {
        exists_action: ExistsAction::Resume,
        ..transfer_settings()
    });
    let remote_large = remote_path_join(&remote_source, "large.bin");
    fixture
        .download(&transfers, &[&remote_large], &resumed)
        .await;
    assert_all_done(&wait_until_settled(&transfers).await.0);
    assert_eq!(std::fs::read(resumed.join("large.bin")).unwrap(), large);
    drop(transfers);
    let log = log_messages(&events);
    assert!(
        log.iter().any(|message| message.contains(
            "has no sha256sum or sha512sum command, so finished files are read back from it"
        )),
        "{log:#?}"
    );
    assert!(
        log.iter()
            .any(|message| message.contains("in 1 of its 6 parts; sent 4.0 MB of it again")),
        "{log:#?}"
    );
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delta_transfers_send_only_the_changes() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "delta").await;
    let local = fixture.local.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let file = local.join("data.bin");
    let original = pattern(6 * MEBIBYTE + 777, 9);
    std::fs::write(&file, &original).unwrap();
    let transfers = fixture.transfers(transfer_settings());
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert_eq!(list.jobs[0].delta_bytes, None);
    transfers.clear(&[JobState::Done]);

    // A few edits in the middle and a longer tail.
    let mut edited = original.clone();
    edited[MEBIBYTE..MEBIBYTE + 100].fill(7);
    edited.splice(3 * MEBIBYTE..3 * MEBIBYTE, pattern(5000, 10));
    edited.extend(pattern(20_000, 11));
    std::fs::write(&file, &edited).unwrap();
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    let sent = list.jobs[0]
        .delta_bytes
        .expect("the upload did not use rsync");
    assert!(sent < 200_000, "sent {sent} bytes");
    assert_eq!(list.jobs[0].transferred, edited.len() as u64);
    let remote_file = remote_path_join(&fixture.remote, "data.bin");
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    let local_modified = std::fs::metadata(&file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert_eq!(
        fs.stat(&remote_file).await.unwrap().unwrap().modified,
        Some(local_modified)
    );
    transfers.clear(&[JobState::Done]);

    // Downloading over the old version rebuilds the new one from it.
    std::fs::write(&file, &original).unwrap();
    fixture.download(&transfers, &[&remote_file], &local).await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    let received = list.jobs[0]
        .delta_bytes
        .expect("the download did not use rsync");
    assert!(received < 200_000, "received {received} bytes");
    assert_eq!(std::fs::read(&file).unwrap(), edited);
    let leftovers: Vec<_> = std::fs::read_dir(&local)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from("data.bin")]);
    drop(transfers);

    // Workers sharing the browsing connection run rsync on it too.
    std::fs::write(&file, &original).unwrap();
    let transfers = fixture.transfers(TransferSettings {
        separate_connections: false,
        ..transfer_settings()
    });
    fixture.download(&transfers, &[&remote_file], &local).await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert!(list.jobs[0].delta_bytes.is_some());
    assert_eq!(std::fs::read(&file).unwrap(), edited);
    drop(transfers);

    // Without rsync on the server the whole file is copied.
    std::fs::write(&file, &original).unwrap();
    let transfers = fixture.transfers(TransferSettings {
        rsync_path: "/nonexistent/rsync".into(),
        ..transfer_settings()
    });
    fixture
        .upload(&transfers, std::slice::from_ref(&file), &fixture.remote)
        .await;
    let (list, _) = wait_until_settled(&transfers).await;
    assert_all_done(&list);
    assert_eq!(list.jobs[0].delta_bytes, None);
    assert_eq!(fixture.remote_bytes(&remote_file).await, original);
    drop(transfers);
    fixture.close().await;
}

fn sync_request(
    fixture: &TransferFixture,
    local: &Path,
    remote: &str,
    direction: SyncDirection,
    compare: CompareMode,
) -> SyncRequest {
    SyncRequest {
        request_id: "test".into(),
        session_id: fixture.session.id.clone(),
        local_path: local.to_string_lossy().into_owned(),
        remote_path: remote.to_string(),
        direction,
        options: SyncOptions {
            compare,
            delete_extraneous: true,
            excludes: vec!["*.log".into()],
            ..SyncOptions::default()
        },
        arguments: String::new(),
    }
}

fn planned(plan: &SyncPlanView) -> Vec<(String, SyncAction, SyncReason)> {
    plan.items
        .iter()
        .map(|item| (item.path.clone(), item.action, item.reason))
        .collect()
}

/// Runs every item as planned and waits for the queue to be done with the files.
async fn run_as_planned(
    sync: &SyncManager,
    transfers: &TransferManager,
    plan: &SyncPlanView,
) -> (SyncRunSummary, TransferList, SyncReport) {
    let choices = plan
        .items
        .iter()
        .map(|item| SyncChoice {
            id: item.id,
            action: item.action,
        })
        .collect();
    let summary = sync
        .run(
            transfers,
            SyncRunRequest {
                plan_id: plan.plan_id.clone(),
                choices,
            },
        )
        .await
        .unwrap();
    let (list, _) = wait_until_settled(transfers).await;
    let report = sync.finished(&summary.run_id).await.unwrap();
    (summary, list, report)
}

async fn run_everything(sync: &SyncManager, transfers: &TransferManager, plan: &SyncPlanView) {
    let (summary, list, report) = run_as_planned(sync, transfers, plan).await;
    assert!(summary.failures.is_empty(), "{:?}", summary.failures);
    assert_all_done(&list);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_mirrors_folders_both_ways() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "sync").await;
    let local = fixture.local.path().join("site");
    write_tree(&local);
    std::fs::write(local.join("debug.log"), b"log").unwrap();
    let sync = SyncManager::new(fixture.manager.clone(), Events::default());
    let transfers = fixture.transfers(transfer_settings());
    let upload = sync_request(
        &fixture,
        &local,
        &fixture.remote,
        SyncDirection::Upload,
        CompareMode::SizeAndTime,
    );

    let plan = sync.compare(upload.clone()).await.unwrap();
    use SyncAction::{DeleteRemote, Download, Upload};
    use SyncReason::{ContentDiffers, Extraneous, New};
    assert_eq!(
        planned(&plan),
        [
            ("a.txt".into(), Upload, New),
            ("empty folder".into(), Upload, New),
            ("empty.bin".into(), Upload, New),
            ("large.bin".into(), Upload, New),
            ("nested".into(), Upload, New),
        ]
    );
    assert_eq!(plan.counts.excluded, 1);
    assert_eq!(plan.items[4].files, 2);
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);
    let plan = sync.compare(upload.clone()).await.unwrap();
    assert!(plan.items.is_empty(), "{:?}", planned(&plan));
    assert_eq!(plan.counts.unchanged, 5);

    // A changed file, a folder only on the server, and an excluded file there that stays.
    std::fs::write(local.join("a.txt"), pattern(2000, 5)).unwrap();
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    fs.make_dir(&fixture.remote, "old").await.unwrap();
    let kept_log = remote_path_join(&fixture.remote, "keep.log");
    let handle = fs.open_for_write(&kept_log, true, None).await.unwrap();
    fs.write_chunk(&handle, 0, b"server log".to_vec())
        .await
        .unwrap();
    fs.close_handle(handle).await.unwrap();
    let plan = sync.compare(upload.clone()).await.unwrap();
    assert_eq!(
        planned(&plan),
        [
            ("a.txt".into(), Upload, SyncReason::Changed),
            ("old".into(), DeleteRemote, Extraneous),
        ]
    );
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);
    assert!(fs.stat(&kept_log).await.unwrap().is_some());

    // Mirroring the server into an empty folder brings everything but excluded files.
    let mirror = fixture.local.path().join("mirror");
    std::fs::create_dir_all(&mirror).unwrap();
    let download = sync_request(
        &fixture,
        &mirror,
        &fixture.remote,
        SyncDirection::Download,
        CompareMode::SizeAndTime,
    );
    let plan = sync.compare(download.clone()).await.unwrap();
    assert!(plan.items.iter().all(|item| item.action == Download));
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);
    std::fs::remove_file(local.join("debug.log")).unwrap();
    assert_eq!(read_tree(&mirror), read_tree(&local));
    assert!(sync.compare(download).await.unwrap().items.is_empty());

    // Same size and time, different bytes: only a content comparison notices.
    let changed = local.join("nested/b.txt");
    let modified = std::fs::metadata(&changed).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&changed).unwrap();
    bytes[100] ^= 0xff;
    std::fs::write(&changed, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&changed)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(sync.compare(upload.clone()).await.unwrap().items.is_empty());
    let plan = sync
        .compare(SyncRequest {
            options: SyncOptions {
                compare: CompareMode::Checksum,
                ..upload.options.clone()
            },
            ..upload
        })
        .await
        .unwrap();
    assert_eq!(
        planned(&plan),
        [("nested/b.txt".into(), Upload, ContentDiffers)]
    );
    drop(transfers);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_synchronization_counts_only_the_files_it_copied() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "sync-count").await;
    let local = fixture.local.path().join("site");
    std::fs::create_dir_all(&local).unwrap();
    for (seed, name) in ["a.bin", "b.bin", "c.bin"].into_iter().enumerate() {
        std::fs::write(local.join(name), pattern(1000, seed as u64)).unwrap();
    }
    let sync = SyncManager::new(fixture.manager.clone(), Events::default());
    // Completed jobs leave the queue, and the queue waits so that one can be removed first.
    let transfers = fixture.transfers(TransferSettings {
        keep_completed: false,
        auto_start: false,
        ..transfer_settings()
    });
    let request = sync_request(
        &fixture,
        &local,
        &fixture.remote,
        SyncDirection::Upload,
        CompareMode::SizeAndTime,
    );
    let plan = sync.compare(request).await.unwrap();
    assert_eq!(plan.items.len(), 3, "{:?}", planned(&plan));
    let choices = plan
        .items
        .iter()
        .map(|item| SyncChoice {
            id: item.id,
            action: item.action,
        })
        .collect();
    let summary = sync
        .run(
            &transfers,
            SyncRunRequest {
                plan_id: plan.plan_id.clone(),
                choices,
            },
        )
        .await
        .unwrap();
    let list = transfers.list();
    assert_eq!(list.jobs.len(), 3);
    assert!(list.jobs.iter().all(|job| job.state == JobState::Queued));
    let removed = list.jobs.iter().find(|job| job.name == "c.bin").unwrap().id;
    transfers.remove(&[removed]);
    transfers.set_paused(false);

    let report = sync.finished(&summary.run_id).await.unwrap();
    assert_eq!((report.copied, report.failed, report.bytes), (2, 0, 2000));
    assert!(transfers.list().jobs.is_empty());
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    for (name, there) in [("a.bin", true), ("b.bin", true), ("c.bin", false)] {
        let path = remote_path_join(&fixture.remote, name);
        assert_eq!(fs.stat(&path).await.unwrap().is_some(), there, "{name}");
    }
    drop(transfers);
    fixture.close().await;
}

/// Links, permissions, --chmod, a missing target folder, filters typed as arguments, dry runs,
/// backups, delayed deletions and --remove-source-files, against a real server.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_carries_out_rsync_options() {
    use std::os::unix::fs::PermissionsExt;
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "sync-options").await;
    let local = fixture.local.path().join("site");
    std::fs::create_dir_all(local.join("docs")).unwrap();
    std::fs::write(local.join("a.txt"), b"first version").unwrap();
    let big = pattern(2 * MEBIBYTE, 21);
    std::fs::write(local.join("big.bin"), &big).unwrap();
    std::fs::write(local.join("docs/readme.md"), b"read me").unwrap();
    std::fs::write(local.join("skip.tmp"), b"temporary").unwrap();
    std::fs::write(local.join("run.sh"), b"#!/bin/sh\n").unwrap();
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(local.join("run.sh"), mode(0o755)).unwrap();
    std::fs::set_permissions(local.join("a.txt"), mode(0o644)).unwrap();
    std::os::unix::fs::symlink("a.txt", local.join("latest")).unwrap();
    let folder_time = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    std::fs::File::open(local.join("docs"))
        .unwrap()
        .set_modified(folder_time)
        .unwrap();

    let sync = SyncManager::new(fixture.manager.clone(), Events::default());
    let transfers = fixture.transfers(transfer_settings());
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    let target = remote_path_join(&fixture.remote, "opts");
    let remote = |name: &str| remote_path_join(&target, name);
    let upload = SyncRequest {
        options: SyncOptions {
            links: poros_lib::sync::LinkMode::Preserve,
            perms: true,
            chmod: "Fo-r".into(),
            ..SyncOptions::default()
        },
        arguments: "--exclude=*.tmp".into(),
        ..sync_request(
            &fixture,
            &local,
            &target,
            SyncDirection::Upload,
            CompareMode::SizeAndTime,
        )
    };
    let plan = sync.compare(upload.clone()).await.unwrap();
    assert!(plan.creates_target);
    assert!(
        plan.arguments.contains("--chmod=Fo-r"),
        "{}",
        plan.arguments
    );
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);
    let permissions = |stat: Option<poros_lib::sftp::RemoteStat>| {
        stat.and_then(|stat| stat.permissions)
            .map(|mode| mode & 0o7777)
    };
    assert_eq!(
        permissions(fs.stat(&remote("a.txt")).await.unwrap()),
        Some(0o640)
    );
    assert_eq!(
        permissions(fs.stat(&remote("run.sh")).await.unwrap()),
        Some(0o751)
    );
    assert_eq!(fs.read_link(&remote("latest")).await.unwrap(), "a.txt");
    assert!(fs.stat(&remote("skip.tmp")).await.unwrap().is_none());
    assert_eq!(
        fs.stat(&remote("docs")).await.unwrap().unwrap().modified,
        Some(1_600_000_000)
    );
    let plan = sync.compare(upload.clone()).await.unwrap();
    assert!(
        plan.items.is_empty(),
        "{:?}",
        plan.items
            .iter()
            .map(|item| (&item.path, &item.itemized, item.local, item.remote))
            .collect::<Vec<_>>()
    );

    // Changes kept as backups in a folder of the target, a file deleted once copying is
    // done, after a dry run that changes nothing.
    std::fs::write(local.join("a.txt"), b"second version").unwrap();
    let mut changed = big.clone();
    changed[1000..2000].fill(3);
    std::fs::write(local.join("big.bin"), &changed).unwrap();
    // The same size, so a different time is what marks it changed.
    std::fs::File::options()
        .write(true)
        .open(local.join("big.bin"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    std::fs::remove_file(local.join("docs/readme.md")).unwrap();
    let backed_up = SyncRequest {
        arguments: "--exclude=*.tmp --delete-after --backup --backup-dir=old".into(),
        ..upload.clone()
    };
    let dry = SyncRequest {
        arguments: format!("{} -n", backed_up.arguments),
        ..backed_up.clone()
    };
    let plan = sync.compare(dry).await.unwrap();
    assert!(plan.dry_run);
    let summary = sync
        .run(
            &transfers,
            SyncRunRequest {
                plan_id: plan.plan_id.clone(),
                choices: plan
                    .items
                    .iter()
                    .map(|item| SyncChoice {
                        id: item.id,
                        action: item.action,
                    })
                    .collect(),
            },
        )
        .await
        .unwrap();
    assert!(summary.dry_run);
    assert_eq!((summary.queued_files, summary.deleted), (2, 1));
    assert_eq!(
        fixture.remote_bytes(&remote("a.txt")).await,
        b"first version"
    );

    let plan = sync.compare(backed_up.clone()).await.unwrap();
    use SyncAction::{DeleteRemote, Upload};
    use SyncReason::{Changed, Extraneous};
    assert_eq!(
        planned(&plan),
        [
            ("a.txt".into(), Upload, Changed),
            ("big.bin".into(), Upload, Changed),
            ("docs/readme.md".into(), DeleteRemote, Extraneous),
        ]
    );
    run_everything(&sync, &transfers, &plan).await;
    // The server kept the backup itself during the rsync delta transfer.
    let list = transfers.list();
    let big_job = list.jobs.iter().find(|job| job.name == "big.bin").unwrap();
    assert!(big_job.delta_bytes.is_some(), "{big_job:?}");
    transfers.clear(&[JobState::Done]);
    assert_eq!(
        fixture.remote_bytes(&remote("a.txt")).await,
        b"second version"
    );
    assert_eq!(fixture.remote_bytes(&remote("big.bin")).await, changed);
    assert_eq!(
        fixture.remote_bytes(&remote("old/a.txt")).await,
        b"first version"
    );
    assert_eq!(fixture.remote_bytes(&remote("old/big.bin")).await, big);
    assert_eq!(
        fixture.remote_bytes(&remote("old/docs/readme.md")).await,
        b"read me"
    );
    assert!(fs.stat(&remote("docs/readme.md")).await.unwrap().is_none());
    // The backup folder is protected from deletion.
    let plan = sync.compare(backed_up).await.unwrap();
    assert!(plan.items.is_empty(), "{:?}", planned(&plan));
    assert_eq!(plan.counts.protected, 1);

    // Moving files back: each one leaves the server once it is copied.
    let pulled = fixture.local.path().join("pulled");
    let download = SyncRequest {
        options: SyncOptions {
            links: poros_lib::sync::LinkMode::Preserve,
            remove_source_files: true,
            ..SyncOptions::default()
        },
        arguments: String::new(),
        ..sync_request(
            &fixture,
            &pulled,
            &target,
            SyncDirection::Download,
            CompareMode::SizeAndTime,
        )
    };
    let plan = sync.compare(download).await.unwrap();
    assert!(plan.creates_target);
    run_everything(&sync, &transfers, &plan).await;
    assert_eq!(
        std::fs::read(pulled.join("a.txt")).unwrap(),
        b"second version"
    );
    assert_eq!(
        std::fs::read(pulled.join("old/a.txt")).unwrap(),
        b"first version"
    );
    assert_eq!(
        std::fs::read_link(pulled.join("latest")).unwrap(),
        Path::new("a.txt")
    );
    assert!(fs.stat(&remote("a.txt")).await.unwrap().is_none());
    assert!(fs.stat(&remote("old/big.bin")).await.unwrap().is_none());
    assert!(fs.stat(&remote("docs")).await.unwrap().is_some());
    drop(transfers);
    fixture.close().await;
}

fn set_local_time(path: &Path, time: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

/// A sync request for `local` and `remote` that compares by size and time.
fn moving_request(
    fixture: &TransferFixture,
    local: &Path,
    remote: &str,
    direction: SyncDirection,
    remove_source_files: bool,
) -> SyncRequest {
    SyncRequest {
        options: SyncOptions {
            remove_source_files,
            ..SyncOptions::default()
        },
        arguments: String::new(),
        ..sync_request(fixture, local, remote, direction, CompareMode::SizeAndTime)
    }
}

fn assert_left_in_place(failures: &[String], names: &[&str]) {
    assert_eq!(failures.len(), names.len(), "{failures:?}");
    for name in names {
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains(name) && failure.contains("changed")),
            "{name} in {failures:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_source_files_spares_files_changed_since_the_comparison() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "sync-remove-changed").await;
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    let sync = SyncManager::new(fixture.manager.clone(), Events::default());
    let transfers = fixture.transfers(transfer_settings());
    let outbox = fixture.local.path().join("outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    for name in ["same.txt", "edited.txt", "touched.txt"] {
        let path = outbox.join(name);
        std::fs::write(&path, format!("{name} as compared")).unwrap();
        set_local_time(
            &path,
            std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000),
        );
    }
    let target = remote_path_join(&fixture.remote, "inbox");
    let request = |local: &Path, direction, remove_source_files| {
        moving_request(&fixture, local, &target, direction, remove_source_files)
    };
    let plan = sync
        .compare(request(&outbox, SyncDirection::Upload, false))
        .await
        .unwrap();
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);

    // Every file is on the server already, so the upload only removes them here. While the
    // plan is on screen, one of them is edited and one only touched.
    let plan = sync
        .compare(request(&outbox, SyncDirection::Upload, true))
        .await
        .unwrap();
    assert!(plan.items.is_empty(), "{:?}", planned(&plan));
    assert_eq!(plan.removes_unchanged, 3);
    std::fs::write(outbox.join("edited.txt"), b"edited after the comparison").unwrap();
    set_local_time(&outbox.join("touched.txt"), SystemTime::now());
    let (summary, _, _) = run_as_planned(&sync, &transfers, &plan).await;
    assert_eq!(summary.removed_sources, 1);
    assert!(!outbox.join("same.txt").exists());
    assert_eq!(
        std::fs::read(outbox.join("edited.txt")).unwrap(),
        b"edited after the comparison"
    );
    assert!(outbox.join("touched.txt").exists());
    assert_left_in_place(&summary.failures, &["edited.txt", "touched.txt"]);

    // Downloading, the files on the server are the sources.
    let pulled = fixture.local.path().join("pulled");
    let plan = sync
        .compare(request(&pulled, SyncDirection::Download, false))
        .await
        .unwrap();
    run_everything(&sync, &transfers, &plan).await;
    transfers.clear(&[JobState::Done]);
    let plan = sync
        .compare(request(&pulled, SyncDirection::Download, true))
        .await
        .unwrap();
    assert!(plan.items.is_empty(), "{:?}", planned(&plan));
    assert_eq!(plan.removes_unchanged, 3);
    let edited = remote_path_join(&target, "edited.txt");
    let handle = fs.open_for_write(&edited, true, None).await.unwrap();
    fs.write_chunk(&handle, 0, b"edited on the server".to_vec())
        .await
        .unwrap();
    fs.close_handle(handle).await.unwrap();
    let (summary, _, _) = run_as_planned(&sync, &transfers, &plan).await;
    assert_eq!(summary.removed_sources, 2);
    let same = remote_path_join(&target, "same.txt");
    assert!(fs.stat(&same).await.unwrap().is_none());
    assert_eq!(fixture.remote_bytes(&edited).await, b"edited on the server");
    assert_left_in_place(&summary.failures, &["edited.txt"]);
    drop(transfers);
    fixture.close().await;
}

/// Overwrites 64 KiB at the start and at the end of `contents`, as a program saving a file in
/// place does, and returns each piece written with where it goes. `seed` is odd, as `pattern`
/// makes the same bytes from an even seed as from the odd one after it.
fn edits_at_both_ends(contents: &mut [u8], seed: u64) -> [(u64, Vec<u8>); 2] {
    let length = 64 * 1024;
    let end = contents.len() - length;
    let edits = [(0, pattern(length, seed)), (end, pattern(length, seed + 2))];
    for (offset, bytes) in &edits {
        contents[*offset..*offset + length].copy_from_slice(bytes);
    }
    edits.map(|(offset, bytes)| (offset as u64, bytes))
}

/// Waits until the running job for `name` has moved `bytes`.
async fn wait_for_progress(transfers: &TransferManager, name: &str, bytes: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let list = transfers.list();
        let job = list.jobs.iter().find(|job| job.name == name);
        if let Some(job) = job.filter(|job| job.state == JobState::Running) {
            if job.transferred >= bytes {
                return;
            }
        }
        assert!(
            job.is_none_or(|job| matches!(job.state, JobState::Queued | JobState::Running)),
            "{name} ended before it could be changed: {job:?}"
        );
        assert!(Instant::now() < deadline, "{name} made no progress");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_changed_while_rsync_sends_it_is_sent_again_before_it_is_removed() {
    use std::io::{Seek, SeekFrom, Write};
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "sync-delta-changed").await;
    let fs = fixture
        .manager
        .get(&fixture.session.id)
        .await
        .unwrap()
        .sftp()
        .unwrap()
        .clone();
    let sync = SyncManager::new(fixture.manager.clone(), Events::default());
    let size = 4 * MEBIBYTE;
    let outbox = fixture.local.path().join("outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    let file = outbox.join("data.bin");
    std::fs::write(&file, pattern(size, 31)).unwrap();
    set_local_time(
        &file,
        std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000),
    );
    let target = remote_path_join(&fixture.remote, "inbox");
    let remote_file = remote_path_join(&target, "data.bin");
    let request = |local: &Path, direction, remove_source_files| {
        moving_request(&fixture, local, &target, direction, remove_source_files)
    };
    let setup = fixture.transfers(transfer_settings());
    let plan = sync
        .compare(request(&outbox, SyncDirection::Upload, false))
        .await
        .unwrap();
    run_everything(&sync, &setup, &plan).await;
    drop(setup);
    // Slow enough to change the file on its way, with checksums off, as they would notice the
    // change by themselves, and one more try for the file.
    let transfers = fixture.transfers(TransferSettings {
        upload_limit_kib: 1024,
        download_limit_kib: 1024,
        verify_checksums: false,
        retry_attempts: 1,
        retry_delay_secs: 0,
        ..transfer_settings()
    });

    // A new version, which rsync sends as changes to the old one on the server.
    let mut contents = pattern(size, 41);
    std::fs::write(&file, &contents).unwrap();
    set_local_time(
        &file,
        std::time::UNIX_EPOCH + Duration::from_secs(1_650_000_000),
    );
    let plan = sync
        .compare(request(&outbox, SyncDirection::Upload, true))
        .await
        .unwrap();
    assert_eq!(
        planned(&plan),
        [("data.bin".into(), SyncAction::Upload, SyncReason::Changed)]
    );
    let edit = async {
        wait_for_progress(&transfers, "data.bin", MEBIBYTE as u64).await;
        let mut opened = std::fs::File::options().write(true).open(&file).unwrap();
        for (offset, bytes) in edits_at_both_ends(&mut contents, 61) {
            opened.seek(SeekFrom::Start(offset)).unwrap();
            opened.write_all(&bytes).unwrap();
        }
    };
    let ((summary, list, report), ()) =
        tokio::join!(run_as_planned(&sync, &transfers, &plan), edit);
    assert!(summary.failures.is_empty(), "{:?}", summary.failures);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_all_done(&list);
    assert!(list.jobs[0].delta_bytes.is_some(), "{:?}", list.jobs[0]);
    // The source is removed only once the server holds it as it now is.
    assert!(!file.exists());
    assert!(
        fixture.remote_bytes(&remote_file).await == contents,
        "the server holds a copy the change tore"
    );
    assert_eq!(list.jobs[0].attempts, 1, "the change went unnoticed");
    transfers.clear(&[JobState::Done]);

    // Downloading over an older copy, while the file on the server is changed.
    let pulled = fixture.local.path().join("pulled");
    std::fs::create_dir_all(&pulled).unwrap();
    let pulled_file = pulled.join("data.bin");
    std::fs::write(&pulled_file, pattern(size, 51)).unwrap();
    set_local_time(
        &pulled_file,
        std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000),
    );
    let plan = sync
        .compare(request(&pulled, SyncDirection::Download, true))
        .await
        .unwrap();
    assert_eq!(
        planned(&plan),
        [("data.bin".into(), SyncAction::Download, SyncReason::Changed)]
    );
    let edit = async {
        wait_for_progress(&transfers, "data.bin", MEBIBYTE as u64).await;
        let handle = fs.open_for_write(&remote_file, false, None).await.unwrap();
        for (offset, bytes) in edits_at_both_ends(&mut contents, 71) {
            fs.write_chunk(&handle, offset, bytes).await.unwrap();
        }
        fs.close_handle(handle).await.unwrap();
    };
    let ((summary, list, report), ()) =
        tokio::join!(run_as_planned(&sync, &transfers, &plan), edit);
    assert!(summary.failures.is_empty(), "{:?}", summary.failures);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_all_done(&list);
    assert!(list.jobs[0].delta_bytes.is_some(), "{:?}", list.jobs[0]);
    assert!(fs.stat(&remote_file).await.unwrap().is_none());
    assert!(
        std::fs::read(&pulled_file).unwrap() == contents,
        "the download holds a copy the change tore"
    );
    assert_eq!(list.jobs[0].attempts, 1, "the change went unnoticed");
    drop(transfers);
    fixture.close().await;
}

/// A SOCKS5 or HTTP CONNECT proxy on a local port that relays to wherever it is asked, and
/// counts the connections it carried.
async fn start_proxy(kind: ProxyKind) -> (Proxy, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let carried = Arc::new(AtomicUsize::new(0));
    let counter = carried.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let counter = counter.clone();
            tokio::spawn(async move {
                if let Some(mut server) = accept_tunnel(kind, client).await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let (mut client, server) = (server.0, &mut server.1);
                    let _ = tokio::io::copy_bidirectional(&mut client, server).await;
                }
            });
        }
    });
    let proxy = Proxy {
        kind,
        host: "127.0.0.1".into(),
        port,
        username: String::new(),
        password: String::new(),
        remote_dns: true,
    };
    (proxy, carried)
}

/// A SOCKS5 proxy whose connections can all be cut at once, as when the network goes away.
async fn start_cuttable_proxy() -> (Proxy, impl Fn()) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let relays: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
    let kept = relays.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let relay = tokio::spawn(async move {
                if let Some((mut client, mut server)) =
                    accept_tunnel(ProxyKind::Socks5, client).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
            kept.lock().unwrap().push(relay.abort_handle());
        }
    });
    let proxy = Proxy {
        kind: ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port,
        username: String::new(),
        password: String::new(),
        remote_dns: true,
    };
    let cut = move || {
        for relay in relays.lock().unwrap().drain(..) {
            relay.abort();
        }
    };
    (proxy, cut)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_closed_on_purpose_is_not_reported_as_lost() {
    let Some(server) = server() else { return };
    let events = Events::keeping_startup_log();
    let (_known_hosts, manager) = trusted_manager_with(&server, events.clone()).await;
    let (proxy, cut) = start_cuttable_proxy().await;
    let through_proxy = || routed(&server, Some(proxy.clone()), Vec::new());

    let closed = manager.connect(through_proxy(), None, OWNER).await.unwrap();
    list_home(&manager, &closed).await;
    manager.disconnect(&closed.id).await.unwrap();

    // The network goes away under a session that is still open.
    let lost = manager.connect(through_proxy(), None, OWNER).await.unwrap();
    list_home(&manager, &lost).await;
    cut();
    let deadline = Instant::now() + Duration::from_secs(10);
    while manager.is_live(&lost.id).await {
        assert!(
            Instant::now() < deadline,
            "the cut connection still looks open"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let log = events.take_startup_log();
    let losses = |id: &str| {
        log.iter()
            .filter(|record| {
                record.session_id.as_deref() == Some(id)
                    && (record.message.starts_with("Connection lost")
                        || record.message.starts_with("Server closed"))
            })
            .count()
    };
    assert_eq!(losses(&closed.id), 0, "{log:#?}");
    assert!(log.iter().any(
        |record| record.session_id.as_deref() == Some(closed.id.as_str())
            && record.message == "Disconnected"
    ));
    assert_eq!(losses(&lost.id), 1, "{log:#?}");
}

async fn accept_tunnel(kind: ProxyKind, mut client: TcpStream) -> Option<(TcpStream, TcpStream)> {
    let target = match kind {
        ProxyKind::Socks5 => {
            let mut greeting = [0u8; 2];
            client.read_exact(&mut greeting).await.ok()?;
            let mut methods = vec![0u8; usize::from(greeting[1])];
            client.read_exact(&mut methods).await.ok()?;
            client.write_all(&[5, 0]).await.ok()?;
            let mut request = [0u8; 4];
            client.read_exact(&mut request).await.ok()?;
            let host = match request[3] {
                1 => {
                    let mut octets = [0u8; 4];
                    client.read_exact(&mut octets).await.ok()?;
                    std::net::Ipv4Addr::from(octets).to_string()
                }
                3 => {
                    let length = client.read_u8().await.ok()?;
                    let mut name = vec![0u8; usize::from(length)];
                    client.read_exact(&mut name).await.ok()?;
                    String::from_utf8(name).ok()?
                }
                _ => return None,
            };
            let port = client.read_u16().await.ok()?;
            let server = TcpStream::connect((host.as_str(), port)).await.ok()?;
            client
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .ok()?;
            server
        }
        ProxyKind::Http => {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.ok()?);
            }
            let head = String::from_utf8(head).ok()?;
            let authority = head.strip_prefix("CONNECT ")?.split_whitespace().next()?;
            let server = TcpStream::connect(authority).await.ok()?;
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .ok()?;
            server
        }
        _ => return None,
    };
    Some((client, target))
}

fn routed(
    server: &Server,
    proxy: Option<Proxy>,
    jump_hosts: Vec<ConnectProfile>,
) -> ConnectProfile {
    ConnectProfile {
        route: Route { proxy, jump_hosts },
        ..profile(
            server,
            AuthMethod::Password {
                password: server.password.clone(),
            },
        )
    }
}

async fn list_home(manager: &SessionManager, info: &SessionInfo) {
    let session = manager.get(&info.id).await.unwrap();
    let listing = session.files().list_dir(&info.home).await.unwrap();
    assert_eq!(listing.path, info.home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_through_proxies_and_jump_hosts() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager) = trusted_manager(&server).await;
    let manager = Arc::new(manager);
    let password = || AuthMethod::Password {
        password: server.password.clone(),
    };

    for kind in [ProxyKind::Socks5, ProxyKind::Http] {
        let (proxy, carried) = start_proxy(kind).await;
        let info = manager
            .connect(routed(&server, Some(proxy), Vec::new()), None, OWNER)
            .await
            .unwrap_or_else(|error| panic!("{kind:?}: {error}"));
        list_home(&manager, &info).await;
        manager.disconnect(&info.id).await.unwrap();
        assert_eq!(carried.load(Ordering::SeqCst), 1, "{kind:?}");
    }

    // Through a jump host that is itself reached through the proxy. The jump host tunnels to
    // the same server, which is enough to exercise every hop.
    let (proxy, carried) = start_proxy(ProxyKind::Socks5).await;
    let jump_host = profile(&server, password());
    let info = manager
        .connect(routed(&server, Some(proxy), vec![jump_host]), None, OWNER)
        .await
        .unwrap();
    list_home(&manager, &info).await;
    assert_eq!(carried.load(Ordering::SeqCst), 1);

    // Transfer workers open their own connections along the same route.
    let local = tempfile::tempdir().unwrap();
    let file = local
        .path()
        .join(format!("routed-{}.bin", std::process::id()));
    std::fs::write(&file, pattern(300_000, 9)).unwrap();
    let transfers = TransferManager::new(manager.clone(), Events::default(), transfer_settings());
    transfers
        .enqueue(EnqueueRequest {
            session_id: info.id.clone(),
            direction: Direction::Upload,
            target_directory: info.home.clone(),
            items: vec![TransferItem {
                path: file.to_string_lossy().into_owned(),
                name: file.file_name().unwrap().to_string_lossy().into_owned(),
                is_dir: false,
                size: 300_000,
            }],
            source_session_id: None,
        })
        .await
        .unwrap();
    assert_all_done(&wait_until_settled(&transfers).await.0);
    assert!(carried.load(Ordering::SeqCst) > 1);
    let uploaded = remote_path_join(&info.home, &file.file_name().unwrap().to_string_lossy());
    let session = manager.get(&info.id).await.unwrap();
    assert_eq!(
        session.files().stat(&uploaded).await.unwrap().unwrap().size,
        300_000
    );
    session.files().delete(&[uploaded]).await.unwrap();
    drop(transfers);
    manager.disconnect(&info.id).await.unwrap();

    // A jump host the jump server cannot reach past says which hop failed.
    let unreachable = ConnectProfile {
        port: 1,
        ..routed(&server, None, vec![profile(&server, password())])
    };
    let error = manager.connect(unreachable, None, OWNER).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Connection);
    assert!(
        error.message.contains("could not reach"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn a_jump_host_trusted_once_stays_trusted_until_exit() {
    let Some(server) = server() else { return };
    let temp_dir = tempfile::tempdir().unwrap();
    // No system known_hosts, so the server is unknown even on a developer's machine.
    let known_hosts = poros_lib::ssh::known_hosts::KnownHosts::new(
        temp_dir.path().join("known_hosts"),
        Vec::new(),
    );
    let jumped = || {
        routed(
            &server,
            None,
            vec![profile(
                &server,
                AuthMethod::Password {
                    password: server.password.clone(),
                },
            )],
        )
    };
    let error = poros_lib::ssh::connect("test", &jumped(), &known_hosts, None, &Events::default())
        .await
        .err()
        .expect("an unknown jump host asks first");
    let host_key = error.host_key.expect("the question names the jump host");
    let once = HostKeyApproval::of(&host_key, false);
    let connection = poros_lib::ssh::connect(
        "test",
        &jumped(),
        &known_hosts,
        Some(once),
        &Events::default(),
    )
    .await
    .unwrap();
    poros_lib::ssh::disconnect(&connection.handle).await;
    // A transfer connection pins only the server's key, yet gets through the jump host.
    let pinned = HostKeyApproval::for_server(&jumped(), &connection.host_key_fingerprint);
    let worker = poros_lib::ssh::connect(
        "test",
        &jumped(),
        &known_hosts,
        Some(pinned),
        &Events::default(),
    )
    .await
    .unwrap();
    poros_lib::ssh::disconnect(&worker.handle).await;
    assert!(!temp_dir.path().join("known_hosts").exists());
}

async fn connect_with_password(
    server: &Server,
    known_hosts: &poros_lib::ssh::known_hosts::KnownHosts,
    approval: Option<HostKeyApproval>,
) -> AppResult<poros_lib::ssh::Connection> {
    let auth = AuthMethod::Password {
        password: server.password.clone(),
    };
    poros_lib::ssh::connect(
        "test",
        &profile(server, auth),
        known_hosts,
        approval,
        &Events::default(),
    )
    .await
}

/// Needs a server with an RSA host key besides its Ed25519 one, as the CI server has.
#[tokio::test]
async fn a_host_on_record_is_asked_for_the_key_type_on_record() {
    let Some(server) = server() else { return };
    let temp_dir = tempfile::tempdir().unwrap();
    let host = format!("[127.0.0.1]:{}", server.port);

    // Only another RSA key is on record: the server has to show its RSA key, which is then a
    // changed key rather than a new host.
    let system_file = temp_dir.path().join("system_known_hosts");
    let recorded_rsa = std::fs::read_to_string(fixture("rsa.pub")).unwrap();
    std::fs::write(&system_file, format!("{host} {recorded_rsa}")).unwrap();
    let known_hosts = poros_lib::ssh::known_hosts::KnownHosts::new(
        temp_dir.path().join("known_hosts"),
        vec![system_file],
    );
    let error = connect_with_password(&server, &known_hosts, None)
        .await
        .err()
        .expect("the recorded RSA key is not the server's");
    assert_eq!(error.kind, ErrorKind::HostKeyChanged);
    let host_key = error.host_key.unwrap();
    assert_eq!(host_key.algorithm, "ssh-rsa");
    let approval = HostKeyApproval::of(&host_key, true);
    let replaced = connect_with_password(&server, &known_hosts, Some(approval))
        .await
        .unwrap();
    poros_lib::ssh::disconnect(&replaced.handle).await;
    let trusted = connect_with_password(&server, &known_hosts, None)
        .await
        .unwrap();
    poros_lib::ssh::disconnect(&trusted.handle).await;

    // Only a key type the server does not have is on record.
    let ecdsa_file = temp_dir.path().join("ecdsa_known_hosts");
    let recorded_ecdsa = std::fs::read_to_string(fixture("ecdsa256.pub")).unwrap();
    std::fs::write(&ecdsa_file, format!("{host} {recorded_ecdsa}")).unwrap();
    let known_hosts = poros_lib::ssh::known_hosts::KnownHosts::new(ecdsa_file, Vec::new());
    let error = connect_with_password(&server, &known_hosts, None)
        .await
        .err()
        .expect("the server has no ECDSA key");
    assert_eq!(error.kind, ErrorKind::HostKeyChanged);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_commands_on_the_server() {
    let Some(server) = server() else { return };
    let fixture = TransferFixture::new(&server, "commands").await;
    let session = fixture.manager.get(&fixture.session.id).await.unwrap();
    let folder = session
        .files()
        .make_dir(&fixture.remote, "it's here")
        .await
        .unwrap();

    let mut stdout = String::new();
    let mut stderr = String::new();
    let result = remote_command::run_on(
        &session,
        "pwd; printf 'one\\ntwo'; printf oops >&2; exit 3",
        Some(&folder),
        &[],
        &CancellationToken::new(),
        |stream, text| match stream {
            OutputStream::Stdout => stdout.push_str(text),
            OutputStream::Stderr => stderr.push_str(text),
        },
    )
    .await
    .unwrap();
    assert_eq!(stdout, format!("{folder}\none\ntwo"));
    assert_eq!(stderr, "oops");
    assert_eq!(result.exit_status, Some(3));
    assert!(!result.succeeded());

    let stop = CancellationToken::new();
    let stopper = stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        stopper.cancel();
    });
    let started = Instant::now();
    let stopped = remote_command::run_on(&session, "sleep 30", None, &[], &stop, |_, _| {})
        .await
        .unwrap();
    assert!(stopped.stopped);
    assert!(started.elapsed() < Duration::from_secs(10));
    fixture.close().await;
}

/// A SOCKS5 proxy that drops every connection it carries once `cut` is cancelled, as when the
/// network goes away.
async fn start_severable_proxy(cut: CancellationToken) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let cut = cut.clone();
            tokio::spawn(async move {
                if let Some((mut client, mut server)) =
                    accept_tunnel(ProxyKind::Socks5, client).await
                {
                    tokio::select! {
                        _ = cut.cancelled() => {}
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                    }
                }
            });
        }
    });
    Proxy {
        kind: ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port,
        username: String::new(),
        password: String::new(),
        remote_dns: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_cut_off_by_a_lost_connection_is_not_reported_as_finished() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager) = trusted_manager(&server).await;
    let cut = CancellationToken::new();
    let proxy = start_severable_proxy(cut.clone()).await;
    let info = manager
        .connect(routed(&server, Some(proxy), Vec::new()), None, OWNER)
        .await
        .unwrap();
    let session = manager.get(&info.id).await.unwrap();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cut.cancel();
    });
    let started = Instant::now();
    let cut_off = remote_command::run_on(
        &session,
        "sleep 30",
        None,
        &[],
        &CancellationToken::new(),
        |_, _| {},
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(cut_off.exit_status, None);
    assert!(!cut_off.stopped);
    assert!(!cut_off.succeeded());
    assert_eq!(cut_off.describe(), "ended without an exit status");
    let _ = manager.disconnect(&info.id).await;
}

/// Saved connections in these tests use keys, so no secret is ever stored.
struct NoSecrets;

impl SecretStore for NoSecrets {
    fn get(&self, _account: &str) -> AppResult<Option<String>> {
        Ok(None)
    }
    fn set(&self, _account: &str, _secret: &str) -> AppResult<()> {
        Ok(())
    }
    fn delete(&self, _account: &str) -> AppResult<()> {
        Ok(())
    }
}

/// A task as the scheduler would hand it over for a run.
fn scheduled(action: TaskAction) -> ScheduledTask {
    ScheduledTask {
        id: "task".into(),
        name: "Nightly".into(),
        enabled: true,
        trigger: Trigger::Every {
            minutes: 60,
            start: 0,
        },
        action,
        run_missed: true,
        next_run: None,
        last_run: None,
    }
}

/// The test server as a saved connection that signs in with a key, so a task can open it with
/// nothing from a keychain.
fn saved_server(server: &Server) -> (tempfile::TempDir, Arc<ConnectionStore>, String) {
    let store_dir = tempfile::tempdir().unwrap();
    let connections = Arc::new(ConnectionStore::new(
        store_dir.path().join("connections.json"),
        Box::new(NoSecrets),
    ));
    let saved = connections
        .save(
            SavedConnection {
                id: String::new(),
                protocol: Protocol::Sftp,
                name: "test server".into(),
                host: "127.0.0.1".into(),
                port: server.port,
                username: server.user.clone(),
                auth_type: AuthType::PublicKey,
                key_path: Some(fixture("openssh-ed25519")),
                remote_path: None,
                save_secret: false,
                last_used: None,
                ftp_active: false,
                bypass_proxy: false,
                jump_connection_id: None,
                rsync_path: None,
                sync_arguments: None,
                s3: Default::default(),
            },
            None,
        )
        .unwrap();
    (store_dir, connections, saved.id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_tasks_connect_on_their_own() {
    let Some(server) = server() else { return };
    let workspace = TransferFixture::new(&server, "scheduled").await;
    let (_store_dir, connections, connection_id) = saved_server(&server);
    let sync = SyncManager::new(workspace.manager.clone(), Events::default());
    let transfers = workspace.transfers(transfer_settings());
    let events = Events::default();
    let context = TaskContext {
        sessions: &workspace.manager,
        connections,
        connection_settings: ConnectionSettings::default(),
        cloud_settings: Default::default(),
        sync: &sync,
        transfers: &transfers,
        events: &events,
        sign_in: SignIn::default(),
        keep_ended_jobs: true,
    };

    let local = workspace.local.path().join("backup");
    write_tree(&local);
    let upload = scheduled(TaskAction::Sync {
        connection_id: connection_id.clone(),
        local_path: local.to_string_lossy().into_owned(),
        remote_path: workspace.remote.clone(),
        direction: SyncDirection::Upload,
        options: Box::default(),
        arguments: String::new(),
    });
    let first = runner::perform(&upload, &context).await.unwrap();
    assert!(first.succeeded, "{}", first.message);
    assert!(
        first.message.starts_with("5 files copied"),
        "{}",
        first.message
    );
    let again = runner::perform(&upload, &context).await.unwrap();
    assert_eq!(again.message, "The folders already match");

    let command = scheduled(TaskAction::Command {
        connection_id: connection_id.clone(),
        command: "ls | wc -l; echo done-$((1 + 1))".into(),
        directory: Some(workspace.remote.clone()),
    });
    let ran = runner::perform(&command, &context).await.unwrap();
    assert!(ran.succeeded);
    assert_eq!(ran.message, "Command finished: done-2");

    let failing = scheduled(TaskAction::Command {
        connection_id,
        command: "echo nope >&2; exit 1".into(),
        directory: None,
    });
    let failed = runner::perform(&failing, &context).await.unwrap();
    assert!(!failed.succeeded);
    assert_eq!(failed.message, "Command exited with status 1: nope");
    drop(transfers);
    workspace.close().await;
}

/// A few small files in folders, one of them empty.
fn write_small_tree(root: &Path) {
    std::fs::create_dir_all(root.join("css/themes")).unwrap();
    std::fs::create_dir_all(root.join("empty folder")).unwrap();
    std::fs::write(root.join("index.html"), pattern(4000, 5)).unwrap();
    std::fs::write(root.join("css/site.css"), pattern(70_000, 6)).unwrap();
    std::fs::write(root.join("css/themes/dark mode.css"), pattern(900, 7)).unwrap();
}

/// Every file and folder under `root` on the server, relative to it, with file sizes.
async fn remote_tree(workspace: &TransferFixture, root: &str) -> Vec<(String, Option<u64>)> {
    let files = workspace
        .manager
        .get(&workspace.session.id)
        .await
        .unwrap()
        .files();
    let mut items = Vec::new();
    let mut pending = vec![root.to_string()];
    while let Some(folder) = pending.pop() {
        for entry in files.list_dir(&folder).await.unwrap().entries {
            let relative = entry.path[root.len() + 1..].to_string();
            if entry.kind == EntryKind::Dir {
                items.push((relative, None));
                pending.push(entry.path);
            } else {
                items.push((relative, Some(entry.size)));
            }
        }
    }
    items.sort();
    items
}

fn sizes(tree: Vec<(String, Option<Vec<u8>>)>) -> Vec<(String, Option<u64>)> {
    tree.into_iter()
        .map(|(path, contents)| (path, contents.map(|contents| contents.len() as u64)))
        .collect()
}

fn task_item(path: &Path) -> TaskItem {
    TaskItem {
        path: path.to_string_lossy().into_owned(),
        is_dir: path.is_dir(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_transfers_copy_a_saved_list_to_and_from_the_server() {
    let Some(server) = server() else { return };
    let workspace = TransferFixture::new(&server, "scheduled-transfer").await;
    let (_store_dir, connections, connection_id) = saved_server(&server);
    let sync = SyncManager::new(workspace.manager.clone(), Events::default());
    let transfers = workspace.transfers(transfer_settings());
    let events = Events::keeping_startup_log();
    let context = TaskContext {
        sessions: &workspace.manager,
        connections,
        connection_settings: ConnectionSettings::default(),
        cloud_settings: Default::default(),
        sync: &sync,
        transfers: &transfers,
        events: &events,
        sign_in: SignIn::default(),
        keep_ended_jobs: true,
    };

    let site = workspace.local.path().join("site");
    write_small_tree(&site);
    let notes = workspace.local.path().join("notes.txt");
    std::fs::write(&notes, pattern(2000, 9)).unwrap();
    let upload = |exists: ExistsAction, items: Vec<TaskItem>| {
        scheduled(TaskAction::Transfer {
            connection_id: connection_id.clone(),
            source_connection_id: None,
            direction: Direction::Upload,
            items,
            destination: workspace.remote.clone(),
            exists,
            subfolder: "backup-{date}".into(),
        })
    };
    let items = vec![task_item(&site), task_item(&notes)];
    let dated = format!(
        "{}/backup-{}",
        workspace.remote,
        chrono::Local::now().format("%Y-%m-%d")
    );

    let first = runner::perform(&upload(ExistsAction::Overwrite, items.clone()), &context)
        .await
        .unwrap();
    assert!(first.succeeded, "{}", first.message);
    assert_eq!(
        first.message,
        format!("4 files uploaded (75.1 KB) to {dated}")
    );
    assert_eq!(
        remote_tree(&workspace, &format!("{dated}/site")).await,
        sizes(read_tree(&site))
    );
    assert_eq!(
        workspace.remote_bytes(&format!("{dated}/notes.txt")).await,
        pattern(2000, 9)
    );
    // Its files are in the transfer list like any others, under the task's name.
    let jobs = transfers.list().jobs;
    assert_eq!(jobs.len(), 4, "{jobs:#?}");
    assert!(jobs
        .iter()
        .all(|job| job.label.as_deref() == Some("Nightly") && job.state == JobState::Done));
    // The run signed in for itself, and out again when its files were through.
    assert_ne!(jobs[0].session_id, workspace.session.id);
    assert!(!workspace.manager.is_live(&jobs[0].session_id).await);

    // The same day again: what is there is passed over, as the task says.
    let again = runner::perform(&upload(ExistsAction::Skip, items.clone()), &context)
        .await
        .unwrap();
    assert!(again.succeeded, "{}", again.message);
    assert_eq!(
        again.message,
        format!("0 files uploaded (0 B) to {dated}, 4 skipped")
    );
    // A queue no one sees, as the daemon's, lets a run's files go once it has counted them,
    // the skipped and failed ones too.
    let listed = transfers.list().jobs.len();
    let unseen = TaskContext {
        sessions: &workspace.manager,
        connections: context.connections.clone(),
        connection_settings: ConnectionSettings::default(),
        cloud_settings: Default::default(),
        sync: &sync,
        transfers: &transfers,
        events: &events,
        sign_in: SignIn::default(),
        keep_ended_jobs: false,
    };
    let unseen = runner::perform(&upload(ExistsAction::Skip, items.clone()), &unseen)
        .await
        .unwrap();
    assert_eq!(unseen.message, again.message);
    assert_eq!(transfers.list().jobs.len(), listed);

    // An item that is gone is said, and the others still go.
    let mut with_missing = items.clone();
    with_missing.push(TaskItem {
        path: workspace
            .local
            .path()
            .join("gone.txt")
            .to_string_lossy()
            .into_owned(),
        is_dir: false,
    });
    let partial = runner::perform(&upload(ExistsAction::Overwrite, with_missing), &context)
        .await
        .unwrap();
    assert!(!partial.succeeded);
    assert!(
        partial.message.starts_with("4 files uploaded")
            && partial.message.contains("1 item not found")
            && partial.message.contains("gone.txt"),
        "{}",
        partial.message
    );
    assert!(log_messages(&events)
        .iter()
        .any(|line| line.contains("gone.txt is not there any more")));

    // Back from the server into a folder that is made for it.
    let restored = workspace.local.path().join("restored/today");
    let download = scheduled(TaskAction::Transfer {
        connection_id: connection_id.clone(),
        source_connection_id: None,
        direction: Direction::Download,
        items: vec![
            TaskItem {
                path: format!("{dated}/site"),
                is_dir: true,
            },
            TaskItem {
                path: format!("{dated}/notes.txt"),
                is_dir: false,
            },
        ],
        destination: workspace
            .local
            .path()
            .join("restored")
            .to_string_lossy()
            .into_owned(),
        exists: ExistsAction::Overwrite,
        subfolder: "today".into(),
    });
    let fetched = runner::perform(&download, &context).await.unwrap();
    assert!(fetched.succeeded, "{}", fetched.message);
    assert!(
        fetched
            .message
            .starts_with("4 files downloaded (75.1 KB) to "),
        "{}",
        fetched.message
    );
    assert_eq!(read_tree(&restored.join("site")), read_tree(&site));
    assert_eq!(
        std::fs::read(restored.join("notes.txt")).unwrap(),
        pattern(2000, 9)
    );

    // A queue the user paused is left alone: the run says so and copies nothing.
    transfers.set_paused(true);
    std::fs::write(&notes, pattern(3000, 10)).unwrap();
    let held = runner::perform(&upload(ExistsAction::Overwrite, items), &context)
        .await
        .unwrap();
    assert!(!held.succeeded);
    assert_eq!(
        held.message,
        "The transfer queue is paused, so this run was skipped"
    );
    transfers.set_paused(false);
    assert_eq!(
        workspace.remote_bytes(&format!("{dated}/notes.txt")).await,
        pattern(2000, 9)
    );

    drop(transfers);
    workspace.close().await;
}

/// Gives a scheduled run a minute: one that waits for someone to press Start never ends.
async fn within_a_minute<T>(run: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("the scheduled run is still waiting")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_runs_go_while_transfers_wait_for_start() {
    let Some(server) = server() else { return };
    let workspace = TransferFixture::new(&server, "scheduled-start").await;
    let (_store_dir, connections, connection_id) = saved_server(&server);
    let sync = SyncManager::new(workspace.manager.clone(), Events::default());
    let transfers = workspace.transfers(TransferSettings {
        auto_start: false,
        ..transfer_settings()
    });
    let events = Events::default();
    let context = TaskContext {
        sessions: &workspace.manager,
        connections,
        connection_settings: ConnectionSettings::default(),
        cloud_settings: Default::default(),
        sync: &sync,
        transfers: &transfers,
        events: &events,
        sign_in: SignIn::default(),
        keep_ended_jobs: true,
    };
    let site = workspace.local.path().join("site");
    write_small_tree(&site);
    let mirrored = format!("{}/mirrored", workspace.remote);
    let synchronize = scheduled(TaskAction::Sync {
        connection_id: connection_id.clone(),
        local_path: site.to_string_lossy().into_owned(),
        remote_path: mirrored.clone(),
        direction: SyncDirection::Upload,
        options: Box::default(),
        arguments: String::new(),
    });

    // Transfers wait for Start, and nothing else is queued.
    let synced = within_a_minute(runner::perform(&synchronize, &context))
        .await
        .unwrap();
    assert!(synced.succeeded, "{}", synced.message);
    assert!(
        synced.message.starts_with("3 files copied"),
        "{}",
        synced.message
    );
    assert_eq!(
        workspace
            .remote_bytes(&format!("{mirrored}/css/site.css"))
            .await,
        pattern(70_000, 6)
    );
    assert!(!transfers.list().stats.queue_paused);

    // A file the user queues by hand waits for Start, and scheduled runs go past it.
    let mine = workspace.local.path().join("mine.txt");
    std::fs::write(&mine, pattern(500, 11)).unwrap();
    workspace
        .upload(&transfers, std::slice::from_ref(&mine), &workspace.remote)
        .await;
    assert!(transfers.list().stats.queue_paused);
    std::fs::write(site.join("index.html"), pattern(5000, 12)).unwrap();
    let again = within_a_minute(runner::perform(&synchronize, &context))
        .await
        .unwrap();
    assert!(again.succeeded, "{}", again.message);
    assert!(
        again.message.starts_with("1 file copied"),
        "{}",
        again.message
    );
    let upload = scheduled(TaskAction::Transfer {
        connection_id: connection_id.clone(),
        source_connection_id: None,
        direction: Direction::Upload,
        items: vec![task_item(&site)],
        destination: workspace.remote.clone(),
        exists: ExistsAction::Overwrite,
        subfolder: "copies".into(),
    });
    let uploaded = within_a_minute(runner::perform(&upload, &context))
        .await
        .unwrap();
    assert!(uploaded.succeeded, "{}", uploaded.message);
    assert_eq!(
        remote_tree(&workspace, &format!("{}/copies/site", workspace.remote)).await,
        sizes(read_tree(&site))
    );
    let list = transfers.list();
    assert!(list.stats.queue_paused);
    let by_hand: Vec<&JobSnapshot> = list.jobs.iter().filter(|job| job.label.is_none()).collect();
    assert_eq!(by_hand.len(), 1, "{:#?}", list.jobs);
    assert_eq!(by_hand[0].state, JobState::Queued);
    assert!(list
        .jobs
        .iter()
        .filter(|job| job.label.as_deref() == Some("Nightly"))
        .all(|job| job.state == JobState::Done));

    // Start sends the user's file.
    transfers.set_paused(false);
    wait_until_settled(&transfers).await;
    assert_eq!(
        workspace
            .remote_bytes(&format!("{}/mine.txt", workspace.remote))
            .await,
        pattern(500, 11)
    );

    // A queue the user paused is left alone, and the synchronization changes nothing.
    transfers.set_paused(true);
    std::fs::write(site.join("index.html"), pattern(6000, 13)).unwrap();
    let held = within_a_minute(runner::perform(&synchronize, &context))
        .await
        .unwrap();
    assert!(!held.succeeded);
    assert_eq!(
        held.message,
        "The transfer queue is paused, so this run was skipped"
    );
    transfers.set_paused(false);
    assert_eq!(
        workspace
            .remote_bytes(&format!("{mirrored}/index.html"))
            .await,
        pattern(5000, 12)
    );

    drop(transfers);
    workspace.close().await;
}
