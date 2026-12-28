//! Unfinished transfers saved in `transfers.json`, so closing Poros, a crash or a power cut does
//! not lose the queue. They come back paused. Passwords, passphrases and cloud sign-ins are never
//! written: a restored server takes them from a session the user opens to it. Neither is the
//! route, which is worked out again from the current settings before a restored server
//! connects. Transfers with an unlocked vault are not saved: the vault is locked again by then.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::batch::JobBatch;
use super::conflict::ExistsAction;
use super::options::JobOptions;
use super::queue::{Direction, JobKind, JobSpec, JobState, ResumePoint, Unfinished};
use super::{Login, SessionTarget, Shared};
use crate::cloud::s3::S3Options;
use crate::events::LogLevel;
use crate::protocol::Protocol;
use crate::sftp::SudoAccess;
use crate::ssh::{AuthMethod, ConnectProfile, Route};
use crate::storage;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedQueue {
    servers: Vec<SavedServer>,
    jobs: Vec<SavedJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedServer {
    #[serde(default)]
    protocol: Protocol,
    host: String,
    port: u16,
    username: String,
    auth: SavedAuth,
    timeout_secs: Option<u64>,
    keepalive_secs: Option<u64>,
    compression: bool,
    receive_buffer_kib: Option<u32>,
    send_buffer_kib: Option<u32>,
    saved_connection_id: Option<String>,
    #[serde(default)]
    ftp_active: bool,
    #[serde(default)]
    bypass_proxy: bool,
    #[serde(default)]
    jump_connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rsync_path: Option<String>,
    #[serde(default)]
    s3: S3Options,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum SavedAuth {
    Password,
    #[serde(rename_all = "camelCase")]
    PublicKey {
        key_path: String,
    },
    Agent,
    #[serde(rename = "oauth")]
    OAuth,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedJob {
    /// Index into `servers`.
    server: usize,
    /// The server a copy between servers reads from, as an index into `servers`.
    #[serde(default)]
    source_server: Option<usize>,
    direction: Direction,
    kind: JobKind,
    name: String,
    source: String,
    target: String,
    target_directory: String,
    size: u64,
    #[serde(default)]
    ancestors: Vec<String>,
    #[serde(default)]
    failed: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    resolution: Option<ExistsAction>,
    #[serde(default)]
    resume: Option<ResumePoint>,
    /// A temporary file that failed a check, deleted if the job is removed. Absent from queues
    /// saved before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stale_partial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<JobOptions>,
    /// The scheduled task that queued the job. What the task does with a file that exists is
    /// kept as the job's `resolution`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

impl From<&ConnectProfile> for SavedServer {
    fn from(profile: &ConnectProfile) -> Self {
        Self {
            protocol: profile.protocol,
            host: profile.host.clone(),
            port: profile.port,
            username: profile.username.clone(),
            auth: match &profile.auth {
                AuthMethod::Password { .. } => SavedAuth::Password,
                AuthMethod::PublicKey { key_path, .. } => SavedAuth::PublicKey {
                    key_path: key_path.clone(),
                },
                AuthMethod::Agent => SavedAuth::Agent,
                AuthMethod::OAuth { .. } => SavedAuth::OAuth,
            },
            timeout_secs: profile.timeout_secs,
            keepalive_secs: profile.keepalive_secs,
            compression: profile.compression,
            receive_buffer_kib: profile.receive_buffer_kib,
            send_buffer_kib: profile.send_buffer_kib,
            saved_connection_id: profile.saved_connection_id.clone(),
            ftp_active: profile.ftp_active,
            bypass_proxy: profile.bypass_proxy,
            jump_connection_id: profile.jump_connection_id.clone(),
            rsync_path: profile.rsync_path.clone(),
            s3: profile.s3.clone(),
        }
    }
}

impl SavedServer {
    fn profile(&self) -> ConnectProfile {
        ConnectProfile {
            protocol: self.protocol,
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            auth: match &self.auth {
                SavedAuth::Password => AuthMethod::Password {
                    password: String::new(),
                },
                SavedAuth::PublicKey { key_path } => AuthMethod::PublicKey {
                    key_path: key_path.clone(),
                    passphrase: None,
                },
                SavedAuth::Agent => AuthMethod::Agent,
                SavedAuth::OAuth => AuthMethod::OAuth {
                    grant_id: None,
                    refresh_token: String::new(),
                    client: None,
                },
            },
            initial_path: None,
            timeout_secs: self.timeout_secs,
            keepalive_secs: self.keepalive_secs,
            compression: self.compression,
            receive_buffer_kib: self.receive_buffer_kib,
            send_buffer_kib: self.send_buffer_kib,
            saved_connection_id: self.saved_connection_id.clone(),
            ftp_active: self.ftp_active,
            bypass_proxy: self.bypass_proxy,
            jump_connection_id: self.jump_connection_id.clone(),
            rsync_path: self.rsync_path.clone(),
            s3: self.s3.clone(),
            route: Route::default(),
        }
    }
}

/// The unfinished jobs and their servers, or `None` when saving is off or there is no file.
fn snapshot(shared: &Shared) -> Option<(SavedQueue, &Path)> {
    let file = shared.queue_file.get()?;
    if !shared.settings().keep_queue {
        return Some((SavedQueue::default(), file));
    }
    let unfinished = {
        let mut queue = shared.queue.lock().unwrap();
        queue.unsaved = false;
        queue.unfinished()
    };
    let targets = shared.targets.lock().unwrap();
    let mut saved = SavedQueue::default();
    let mut server_index: HashMap<String, usize> = HashMap::new();
    let mut index_of = |session_id: &str| -> Option<usize> {
        // Transfers into and out of a vault end when Poros closes, as the vault locks. Saved,
        // they would come back as transfers with the vault's server, around its encryption.
        let target = targets
            .get(session_id)
            .filter(|target| !target.is_vault())?;
        Some(
            *server_index
                .entry(target.session_id.clone())
                .or_insert_with(|| {
                    let server = SavedServer::from(&target.login().profile);
                    match saved.servers.iter().position(|known| *known == server) {
                        Some(index) => index,
                        None => {
                            saved.servers.push(server);
                            saved.servers.len() - 1
                        }
                    }
                }),
        )
    };
    let mut jobs = Vec::new();
    for job in unfinished {
        if shared.is_unsaved(&job.spec) {
            continue;
        }
        let Some(server) = index_of(&job.spec.session_id) else {
            continue;
        };
        let source_server = match &job.spec.source_session_id {
            Some(source_id) => match index_of(source_id) {
                Some(index) => Some(index),
                None => continue,
            },
            None => None,
        };
        let spec = job.spec;
        jobs.push(SavedJob {
            server,
            source_server,
            direction: spec.direction,
            kind: spec.kind,
            name: spec.name,
            source: spec.source,
            target: spec.target,
            target_directory: spec.target_directory,
            size: spec.size,
            ancestors: spec.ancestors.to_vec(),
            failed: job.state == JobState::Failed,
            error: job.error,
            resolution: job
                .resolution
                .or(spec.batch.as_ref().and_then(|batch| batch.exists_action)),
            resume: job.resume,
            stale_partial: job.stale_partial,
            options: spec.options.as_deref().cloned(),
            label: spec.batch.as_ref().map(|batch| batch.label.clone()),
        });
    }
    saved.jobs = jobs;
    Some((saved, file))
}

fn write(file: &Path, saved: &SavedQueue) {
    let result = if saved.jobs.is_empty() {
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    } else {
        serde_json::to_string(saved)
            .map_err(|error| crate::error::AppError::invalid(error.to_string()))
            .and_then(|text| storage::write_text(file, &text))
    };
    if let Err(error) = result {
        log::warn!("Could not save the transfer queue: {error}");
    }
}

/// Saves on a blocking thread, skipping the save if one is still being written.
pub(super) fn save_in_background(shared: &Arc<Shared>) {
    if shared.saving.swap(true, Ordering::AcqRel) {
        return;
    }
    let shared = shared.clone();
    crate::runtime::spawn_blocking(move || {
        save(&shared);
        shared.saving.store(false, Ordering::Release);
    });
}

/// Saves one at a time, each from the queue as it stands once the save before it is written,
/// so an older queue never replaces a newer one.
pub(super) fn save(shared: &Shared) {
    let _writing = shared.writing.lock().unwrap();
    if let Some((saved, file)) = snapshot(shared) {
        write(file, &saved);
    }
}

/// Puts the saved jobs back in the queue, paused; returns how many there were.
pub(super) fn restore(shared: &Shared, file: &Path) -> usize {
    let saved: SavedQueue = match storage::read_json(file) {
        Ok(Some(saved)) => saved,
        Ok(None) => return 0,
        Err(problem) => {
            shared.events.log(
                LogLevel::Warn,
                None,
                format!("The saved transfer queue was not restored: {problem}"),
            );
            return 0;
        }
    };
    let session_ids: Vec<String> = saved
        .servers
        .iter()
        .map(|_| format!("restored-{}", uuid::Uuid::new_v4()))
        .collect();
    // The servers and their jobs go in under one lock of the queue, under which servers no job
    // involves are forgotten.
    let mut queue = shared.queue.lock().unwrap();
    let mut targets = shared.targets.lock().unwrap();
    for (server, session_id) in saved.servers.iter().zip(&session_ids) {
        let login = Login {
            profile: server.profile(),
            host_key_fingerprint: String::new(),
            browsing_session: session_id.clone(),
            browsing_files: None,
            vault: None,
            sudo: SudoAccess::default(),
        };
        targets.insert(
            session_id.clone(),
            Arc::new(SessionTarget::new(session_id.clone(), login, true)),
        );
    }
    drop(targets);

    let mut restored = 0;
    for job in saved.jobs {
        let Some(session_id) = session_ids.get(job.server) else {
            continue;
        };
        let source_session_id = match job.source_server {
            Some(index) => match session_ids.get(index) {
                Some(source_id) => Some(source_id.clone()),
                None => continue,
            },
            None => None,
        };
        queue.restore(Unfinished {
            spec: JobSpec {
                session_id: session_id.clone(),
                source_session_id,
                direction: job.direction,
                kind: job.kind,
                name: job.name,
                source: job.source,
                target: job.target,
                target_directory: job.target_directory,
                size: job.size,
                ancestors: job.ancestors.into(),
                options: job.options.map(Arc::new),
                // No one follows it any more, but a folder still hands the task's name and its
                // way with files that exist on to what it holds.
                batch: job
                    .label
                    .map(|label| JobBatch::restored(label, job.resolution)),
            },
            state: if job.failed {
                JobState::Failed
            } else {
                JobState::Paused
            },
            error: job.error,
            resolution: job.resolution,
            resume: job.resume,
            stale_partial: job.stale_partial,
        });
        restored += 1;
    }
    // Nothing changed yet; the file already holds this.
    queue.unsaved = false;
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::proxy::{Proxy, ProxyKind};

    #[test]
    fn saved_servers_never_hold_secrets() {
        let profile = ConnectProfile {
            protocol: Protocol::Sftp,
            host: "example.com".into(),
            port: 22,
            username: "me".into(),
            auth: AuthMethod::Password {
                password: "hunter2".into(),
            },
            initial_path: Some("/home/me".into()),
            timeout_secs: Some(10),
            keepalive_secs: None,
            compression: false,
            receive_buffer_kib: None,
            send_buffer_kib: None,
            saved_connection_id: Some("saved".into()),
            ftp_active: false,
            bypass_proxy: true,
            jump_connection_id: Some("bastion".into()),
            rsync_path: None,
            s3: S3Options::default(),
            route: Route {
                proxy: Some(Proxy {
                    kind: ProxyKind::Socks5,
                    host: "proxy.local".into(),
                    port: 1080,
                    username: "alice".into(),
                    password: "proxy-secret".into(),
                    remote_dns: true,
                }),
                jump_hosts: Vec::new(),
            },
        };
        let saved = SavedServer::from(&profile);
        let text = serde_json::to_string(&saved).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("proxy-secret"));
        let restored = serde_json::from_str::<SavedServer>(&text)
            .unwrap()
            .profile();
        assert_eq!(restored.host, "example.com");
        assert_eq!(restored.saved_connection_id.as_deref(), Some("saved"));
        assert!(restored.bypass_proxy);
        assert_eq!(restored.jump_connection_id.as_deref(), Some("bastion"));
        assert!(restored.route.proxy.is_none());
        assert!(matches!(
            restored.auth,
            AuthMethod::Password { password } if password.is_empty()
        ));

        let key = ConnectProfile {
            auth: AuthMethod::PublicKey {
                key_path: "/keys/id".into(),
                passphrase: Some("secret".into()),
            },
            ..profile
        };
        let text = serde_json::to_string(&SavedServer::from(&key)).unwrap();
        assert!(!text.contains("secret"));
        assert!(text.contains("/keys/id"));

        let drive = ConnectProfile {
            protocol: Protocol::GoogleDrive,
            auth: AuthMethod::OAuth {
                grant_id: None,
                refresh_token: "refresh-token".into(),
                client: None,
            },
            ..key
        };
        let text = serde_json::to_string(&SavedServer::from(&drive)).unwrap();
        assert!(!text.contains("refresh-token"));
        let restored = serde_json::from_str::<SavedServer>(&text)
            .unwrap()
            .profile();
        assert_eq!(restored.protocol, Protocol::GoogleDrive);
        assert!(restored.lacks_secret());
    }

    #[test]
    fn jobs_saved_by_0_7_0_load_and_a_failed_check_keeps_its_temporary_file() {
        let text = r#"{"server":0,"direction":"upload","kind":"file","name":"live.log",
            "source":"/home/me/live.log","target":"/srv/live.log","targetDirectory":"/srv",
            "size":100,"ancestors":[],"failed":true,
            "error":"live.log changed while it was being uploaded","resolution":"overwrite",
            "resume":null}"#;
        let job = serde_json::from_str::<SavedJob>(text).unwrap();
        assert!(job.stale_partial.is_none());
        assert!(!serde_json::to_string(&job)
            .unwrap()
            .contains("stalePartial"));

        let job = SavedJob {
            stale_partial: Some("/srv/.live.log.poros-part".into()),
            ..job
        };
        let text = serde_json::to_string(&job).unwrap();
        let job = serde_json::from_str::<SavedJob>(&text).unwrap();
        assert_eq!(
            job.stale_partial.as_deref(),
            Some("/srv/.live.log.poros-part")
        );
    }

    #[test]
    fn servers_saved_before_other_protocols_load_as_sftp() {
        let text = r#"{"host":"example.com","port":22,"username":"me","auth":{"type":"agent"},
            "timeoutSecs":null,"keepaliveSecs":null,"compression":false,"receiveBufferKib":null,
            "sendBufferKib":null,"savedConnectionId":null}"#;
        let profile = serde_json::from_str::<SavedServer>(text).unwrap().profile();
        assert_eq!(profile.protocol, Protocol::Sftp);
        assert!(!profile.ftp_active);
    }
}
