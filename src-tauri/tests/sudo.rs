//! End-to-end tests of sudo against a real SSH server. Skipped unless `POROS_TEST_SSH_PORT`
//! and `POROS_TEST_SUDO_FOLDER` are set.
//!
//! `POROS_TEST_SSH_USER` (default `poros`, password `POROS_TEST_SSH_PASSWORD`) must be allowed
//! every command through sudo with that password. `POROS_TEST_SUDO_FOLDER` names a folder only
//! root may read or write, holding `secret.txt`. `POROS_TEST_SFTP_ONLY_USER`, when set, names an
//! account that may only use SFTP, and `POROS_TEST_NO_SUDO_USER` one with a shell that sudo
//! does not let in; both have the same password. The end-to-end step in
//! `.github/workflows/ci.yml` sets all of this up.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use poros_lib::error::ErrorKind;
use poros_lib::events::Events;
use poros_lib::file_ops::{
    Conflict, DeleteRequest, FileOperations, Location, Mode, MoveCopyRequest,
};
use poros_lib::protocol::Protocol;
use poros_lib::session::{SessionInfo, SessionManager};
use poros_lib::settings::TransferSettings;
use poros_lib::sftp::RemoteFs;
use poros_lib::ssh::{AuthMethod, ConnectProfile, HostKeyApproval, Route};
use poros_lib::transfer::{
    Direction, EnqueueRequest, ExistsAction, JobState, TransferItem, TransferList, TransferManager,
};
use zeroize::Zeroizing;

const OWNER: &str = "main";

struct Server {
    port: u16,
    user: String,
    password: String,
    root_folder: String,
}

fn server() -> Option<Server> {
    Some(Server {
        port: std::env::var("POROS_TEST_SSH_PORT").ok()?.parse().ok()?,
        user: std::env::var("POROS_TEST_SSH_USER").unwrap_or_else(|_| "poros".into()),
        password: std::env::var("POROS_TEST_SSH_PASSWORD").unwrap_or_else(|_| "poros-pass".into()),
        root_folder: std::env::var("POROS_TEST_SUDO_FOLDER").ok()?,
    })
}

fn profile(server: &Server, user: &str) -> ConnectProfile {
    ConnectProfile {
        protocol: Protocol::Sftp,
        host: "127.0.0.1".into(),
        port: server.port,
        username: user.into(),
        auth: AuthMethod::Password {
            password: server.password.clone(),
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

/// A session as `user`, trusting the test server's host key.
async fn connect(
    server: &Server,
    user: &str,
) -> (tempfile::TempDir, Arc<SessionManager>, SessionInfo) {
    let known_hosts = tempfile::tempdir().unwrap();
    let manager = Arc::new(SessionManager::new(
        known_hosts.path().join("known_hosts"),
        Events::default(),
    ));
    let info = match manager.connect(profile(server, user), None, OWNER).await {
        Ok(info) => info,
        Err(error) => {
            let host_key = error
                .host_key
                .expect("only the host key should be asked about");
            manager
                .connect(
                    profile(server, user),
                    Some(HostKeyApproval::of(&host_key, false)),
                    OWNER,
                )
                .await
                .unwrap()
        }
    };
    (known_hosts, manager, info)
}

async fn files(manager: &SessionManager, info: &SessionInfo) -> Arc<RemoteFs> {
    manager.get(&info.id).await.unwrap().sftp().unwrap().clone()
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

fn names(listing: &poros_lib::model::DirListing) -> Vec<String> {
    let mut names: Vec<String> = listing
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn folders_only_root_reads_open_with_the_sudo_password() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager, info) = connect(&server, &server.user).await;
    let fs = files(&manager, &info).await;
    let root_folder = server.root_folder.as_str();

    let refused = fs.list_dir(root_folder).await.unwrap_err();
    assert_eq!(refused.kind, ErrorKind::PermissionDenied);
    assert!(refused.sudo_may_help, "{refused:?}");

    let wrong = manager
        .grant_sudo(&info.id, Zeroizing::new("not-the-password".into()))
        .await
        .unwrap_err();
    assert_eq!(wrong.kind, ErrorKind::WrongPassword, "{wrong:?}");
    assert!(fs.list_dir(root_folder).await.is_err());
    assert!(!manager.get(&info.id).await.unwrap().info().sudo);

    manager
        .grant_sudo(&info.id, Zeroizing::new(server.password.clone()))
        .await
        .unwrap();
    assert!(manager.get(&info.id).await.unwrap().info().sudo);
    let listing = fs.list_dir(root_folder).await.unwrap();
    assert!(names(&listing).contains(&"secret.txt".to_string()));
    let secret = fs
        .read_to_end(&join(root_folder, "secret.txt"), 1024)
        .await
        .unwrap();
    assert_eq!(secret, b"root only\n");

    // Making, renaming and deleting there go through root too.
    let scratch = format!("scratch-{}", std::process::id());
    let made = fs.make_dir(root_folder, &scratch).await.unwrap();
    let file = fs.make_file(&made, "new.txt").await.unwrap();
    let renamed = fs.rename(&file, "renamed.txt").await.unwrap();
    assert_eq!(names(&fs.list_dir(&made).await.unwrap()), ["renamed.txt"]);
    let owner = fs.lstat_entry(&renamed).await.unwrap().unwrap();
    assert_eq!(owner.uid, Some(0));
    fs.delete(std::slice::from_ref(&made)).await.unwrap();

    // What the account may do itself stays its own.
    let own = fs
        .make_file("~", &format!("poros-sudo-own-{}", std::process::id()))
        .await
        .unwrap();
    assert_ne!(fs.lstat_entry(&own).await.unwrap().unwrap().uid, Some(0));
    fs.delete(std::slice::from_ref(&own)).await.unwrap();

    // Other channels on the connection use the password too.
    let session = manager.get(&info.id).await.unwrap();
    let channel = session.open_channel().await.unwrap();
    assert!(channel.list_dir(root_folder).await.is_ok());

    manager.revoke_sudo(&info.id).await.unwrap();
    let refused = fs.list_dir(root_folder).await.unwrap_err();
    assert_eq!(refused.kind, ErrorKind::PermissionDenied);
    assert!(!manager.get(&info.id).await.unwrap().info().sudo);
    manager.disconnect(&info.id).await.unwrap();
}

#[tokio::test]
async fn a_reconnected_session_keeps_using_sudo() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager, info) = connect(&server, &server.user).await;
    manager
        .grant_sudo(&info.id, Zeroizing::new(server.password.clone()))
        .await
        .unwrap();
    let reconnected = manager.reconnect(&info.id, None, OWNER).await.unwrap();
    assert!(reconnected.sudo);
    let fs = files(&manager, &reconnected).await;
    assert!(fs.list_dir(&server.root_folder).await.is_ok());
    manager.disconnect(&info.id).await.unwrap();
    manager.disconnect(&reconnected.id).await.unwrap();
}

/// Copying and deleting on the server would run `cp` and `rm` as the account, so they go over
/// SFTP while sudo is in use. The folder the account may not write to is in its own home, where
/// those commands can start and are then refused.
#[tokio::test]
async fn copies_and_deletes_the_account_is_refused_go_through_with_sudo() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager, info) = connect(&server, &server.user).await;
    let fs = files(&manager, &info).await;
    let operations = FileOperations::new(manager.clone(), Events::default());
    let scratch = fs
        .make_dir(
            &fs.home,
            &format!("poros-sudo-operations-{}", std::process::id()),
        )
        .await
        .unwrap();
    let source = fs.make_file(&scratch, "source.txt").await.unwrap();
    let locked = fs.make_dir(&scratch, "locked").await.unwrap();
    fs.set_attributes(&locked, None, Some(0o555)).await.unwrap();
    manager
        .grant_sudo(&info.id, Zeroizing::new(server.password.clone()))
        .await
        .unwrap();

    let copied = operations
        .move_or_copy(MoveCopyRequest {
            operation_id: uuid::Uuid::new_v4().to_string(),
            location: Location::Remote {
                session_id: info.id.clone(),
            },
            mode: Mode::Copy,
            sources: vec![source],
            target_directory: locked.clone(),
            conflict: Conflict::KeepBoth,
            target_name: None,
        })
        .await
        .unwrap();
    assert!(copied.failures.is_empty(), "{:?}", copied.failures);
    let copy = fs
        .lstat_entry(&join(&locked, "source.txt"))
        .await
        .unwrap()
        .expect("the copy is in the folder the account may not write to");
    assert_eq!(copy.uid, Some(0));

    let deleted = operations
        .delete(DeleteRequest {
            operation_id: uuid::Uuid::new_v4().to_string(),
            session_id: info.id.clone(),
            paths: vec![scratch.clone()],
        })
        .await
        .unwrap();
    assert_eq!(deleted.failed, 0, "{:?}", deleted.failures);
    assert!(fs.lstat_entry(&scratch).await.unwrap().is_none());
    manager.disconnect(&info.id).await.unwrap();
}

async fn wait_until_settled(transfers: &TransferManager) -> TransferList {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let list = transfers.list();
        let counts = &list.stats.counts;
        if counts.queued == 0 && counts.running == 0 {
            return list;
        }
        assert!(
            Instant::now() < deadline,
            "transfers did not finish: {counts:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn write_tree(folder: &Path) {
    std::fs::create_dir_all(folder.join("nested")).unwrap();
    std::fs::write(folder.join("small.txt"), b"small file").unwrap();
    std::fs::write(folder.join("nested/inner.txt"), b"inner file").unwrap();
    let large: Vec<u8> = (0..3 * 1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    std::fs::write(folder.join("large.bin"), large).unwrap();
}

fn read_tree(folder: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in walk(folder) {
        let relative = entry
            .strip_prefix(folder)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        files.push((relative, std::fs::read(&entry).unwrap()));
    }
    files.sort();
    files
}

fn walk(folder: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transfers_refused_to_the_account_go_through_with_sudo() {
    let Some(server) = server() else { return };
    let (_known_hosts, manager, info) = connect(&server, &server.user).await;
    let fs = files(&manager, &info).await;
    let local = tempfile::tempdir().unwrap();
    let name = format!("upload-{}", std::process::id());
    let source = local.path().join(&name);
    write_tree(&source);
    let transfers = TransferManager::new(
        manager.clone(),
        Events::default(),
        TransferSettings {
            workers: 4,
            segment_threshold_mib: 1,
            exists_action: ExistsAction::Overwrite,
            retry_attempts: 0,
            // Workers open connections of their own, which must start their own root channels.
            separate_connections: true,
            ..TransferSettings::default()
        },
    );
    let upload = |items: Vec<TransferItem>, target: &str, direction: Direction| EnqueueRequest {
        session_id: info.id.clone(),
        source_session_id: None,
        direction,
        target_directory: target.to_string(),
        items,
    };
    transfers
        .enqueue(upload(
            vec![TransferItem {
                path: source.to_string_lossy().into_owned(),
                name: name.clone(),
                is_dir: true,
                size: 0,
            }],
            &server.root_folder,
            Direction::Upload,
        ))
        .await
        .unwrap();
    let list = wait_until_settled(&transfers).await;
    let failed: Vec<_> = list
        .jobs
        .iter()
        .filter(|job| job.state == JobState::Failed)
        .collect();
    assert!(!failed.is_empty(), "{:#?}", list.jobs);
    assert!(failed.iter().all(|job| job.sudo_may_help), "{failed:#?}");

    manager
        .grant_sudo(&info.id, Zeroizing::new(server.password.clone()))
        .await
        .unwrap();
    let ids: Vec<_> = failed.iter().map(|job| job.id).collect();
    transfers.resume(&ids);
    let list = wait_until_settled(&transfers).await;
    assert!(
        list.jobs.iter().all(|job| job.state == JobState::Done),
        "{:#?}",
        list.jobs
    );
    let uploaded = join(&server.root_folder, &name);
    let large = fs
        .lstat_entry(&join(&uploaded, "large.bin"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(large.uid, Some(0));
    assert_eq!(large.size, 3 * 1024 * 1024);

    let downloads = tempfile::tempdir().unwrap();
    transfers.clear(&[JobState::Done]);
    transfers
        .enqueue(upload(
            vec![TransferItem {
                path: uploaded.clone(),
                name: name.clone(),
                is_dir: true,
                size: 0,
            }],
            &downloads.path().to_string_lossy(),
            Direction::Download,
        ))
        .await
        .unwrap();
    let list = wait_until_settled(&transfers).await;
    assert!(
        list.jobs.iter().all(|job| job.state == JobState::Done),
        "{:#?}",
        list.jobs
    );
    assert_eq!(read_tree(&downloads.path().join(&name)), read_tree(&source));

    fs.delete(std::slice::from_ref(&uploaded)).await.unwrap();
    drop(transfers);
    manager.disconnect(&info.id).await.unwrap();
}

#[tokio::test]
async fn sudo_says_why_an_account_cannot_use_it() {
    let Some(server) = server() else { return };
    for variable in ["POROS_TEST_SFTP_ONLY_USER", "POROS_TEST_NO_SUDO_USER"] {
        let Ok(user) = std::env::var(variable) else {
            continue;
        };
        let (_known_hosts, manager, info) = connect(&server, &user).await;
        let error = manager
            .grant_sudo(&info.id, Zeroizing::new(server.password.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{variable}: {error:?}");
        let reason = if variable == "POROS_TEST_SFTP_ONLY_USER" {
            "SFTP only"
        } else {
            "sudoers"
        };
        assert!(
            error.message.contains(reason),
            "{variable}: {}",
            error.message
        );
        assert!(!manager.get(&info.id).await.unwrap().info().sudo);
        // The session goes on working as the account.
        let fs = files(&manager, &info).await;
        assert!(fs.list_dir("~").await.is_ok());
        manager.disconnect(&info.id).await.unwrap();
    }
}
