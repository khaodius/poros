use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use russh::client::Msg;
use russh::Channel;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::conflict::{decide, numbered_name, Decision, ExistsAction, FileFacts};
use super::copy::{self, CopyContext};
use super::delta;
use super::hash_shell::ShellSlot;
use super::options::{finished_mode, JobOptions};
use super::pieces::Pieces;
use super::published;
use super::queue::{
    Abandoned, Claim, ConflictInfo, Direction, JobId, JobKind, JobRun, JobSpec, JobState, Plan,
    Release, ResumePoint, Role, RunOutcome, ServerChange, SourceStamp,
};
use super::streamed;
use super::verify::{self, Checked, Copies};
use super::{Login, OpenConnection, SessionTarget, Shared};
use crate::cryptomator::VaultFs;
use crate::error::{AppError, AppResult, ErrorKind, CONNECTION_CLOSED};
use crate::events::{Events, LogLevel};
use crate::format::format_size;
use crate::ftp::FtpFs;
use crate::model::{EntryKind, LinkTarget};
use crate::protocol::{Protocol, RemoteFileSystem};
use crate::settings::TransferSettings;
use crate::sftp::{Opened, RemoteFs, RemoteStat};
use crate::ssh::{self, HostKeyApproval, SshHandle};
use crate::{local, remote_path, session};

const IDLE_POLL: Duration = Duration::from_secs(1);
const IDLE_DISCONNECT: Duration = Duration::from_secs(30);
const MEBIBYTE: u64 = 1024 * 1024;
/// Pieces for a file one worker moves alone: small enough that a resume repeats little.
const SINGLE_WORKER_PIECE: u64 = 8 * MEBIBYTE;
const MIN_SEGMENT_PIECE: u64 = 4 * MEBIBYTE;
const MAX_SEGMENT_PIECE: u64 = 64 * MEBIBYTE;
const MAX_RENAME_ATTEMPTS: u32 = 9999;
/// Added to a file's name, after a leading dot, while it is being written.
const PARTIAL_SUFFIX: &str = ".poros-part";
/// The longest file name most file systems take, in bytes.
const MAX_NAME_BYTES: usize = 255;
/// Bytes compared on both sides before an interrupted file continues, where the server cannot
/// hash the part already transferred.
const RESUME_CHECK_BYTES: u64 = 64 * 1024;
/// FAT stores times in two-second steps.
const LOCAL_TIME_TOLERANCE: i64 = 2;
/// Marks the key of a worker's compressed connection to a server.
const COMPRESSED_KEY: &str = "#compressed";
/// A transfer connection that has moved nothing for this long is asked something small before
/// a file goes over it: one that a router or the server dropped without a word answers nothing.
const PROBE_AFTER_QUIET: Duration = Duration::from_secs(10);
/// How long that question may go unanswered.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The pause before a second try at opening again a connection that dropped under a file.
const REOPEN_PAUSE: Duration = Duration::from_secs(1);
/// How long a worker the server refused a connection waits before asking again, doubling up to
/// `MAX_REFUSED_WAIT` while the server keeps refusing it.
const FIRST_REFUSED_WAIT: Duration = Duration::from_secs(2);
const MAX_REFUSED_WAIT: Duration = Duration::from_secs(30);

pub(super) struct WorkerConnection {
    pub files: Arc<dyn RemoteFileSystem>,
    /// The SFTP channel behind `files`, for the pipelined transfer path.
    pub sftp: Option<Arc<RemoteFs>>,
    /// This worker's own SSH connection; `None` for a channel on the browsing connection.
    pub handle: Option<SshHandle>,
    /// The worker opened `files` itself, as with an FTP connection, and so closes it.
    owns_files: bool,
    /// The server's own files when `files` is a vault on that server. Only the vault reads and
    /// writes through them; they are kept to be closed.
    vault_server: Option<Arc<dyn RemoteFileSystem>>,
    /// The vault `files` shows, to tell when it has been locked.
    vault: Option<Arc<VaultFs>>,
    /// The shell on `handle` that checksum commands run through.
    hash_shell: ShellSlot,
    /// Counts it among the server's open transfer connections.
    _counted: Option<OpenConnection>,
}

impl WorkerConnection {
    fn sftp(fs: RemoteFs, handle: Option<SshHandle>) -> Self {
        let fs = Arc::new(fs);
        Self {
            files: fs.clone(),
            sftp: Some(fs),
            handle,
            owns_files: false,
            vault_server: None,
            vault: None,
            hash_shell: ShellSlot::default(),
            _counted: None,
        }
    }

    fn files(files: Arc<dyn RemoteFileSystem>, owns_files: bool) -> Self {
        Self {
            files,
            sftp: None,
            handle: None,
            owns_files,
            vault_server: None,
            vault: None,
            hash_shell: ShellSlot::default(),
            _counted: None,
        }
    }

    /// Why the connection carries no more files, once it is known to have ended: what the
    /// server or the network did to its SSH connection, or else what ended its SFTP channel.
    fn end_reason(&self) -> Option<String> {
        if let Some(handle) = &self.handle {
            if let Some(reason) = handle.end_reason() {
                return Some(reason);
            }
            if handle.is_closed() {
                return Some("the SSH connection was closed".into());
            }
        }
        self.sftp.as_ref().and_then(|fs| fs.end_reason())
    }

    /// Why the next file should not go over this connection: it has ended, or it has been quiet
    /// for a while and did not answer when asked something small.
    async fn unusable(&self) -> Option<String> {
        if let Some(reason) = self.end_reason() {
            return Some(reason);
        }
        let fs = self.sftp.as_ref()?;
        if fs.quiet_for() < PROBE_AFTER_QUIET {
            return None;
        }
        let unanswered = fs.probe(PROBE_TIMEOUT).await.err()?;
        if !unanswered.is_connection_lost() {
            // An answer, even a refusal, says the connection works.
            return None;
        }
        Some(self.end_reason().unwrap_or_else(|| {
            format!(
                "it had been quiet for {} s and did not answer ({})",
                fs.quiet_for().as_secs(),
                unanswered.message
            )
        }))
    }

    /// The same connection showing the unlocked vault instead of the server's own files. The
    /// SFTP channel is given up with them, so no transfer path can write around the vault.
    fn inside(self, vault: &Arc<VaultFs>) -> Self {
        if self.files.protocol() == Protocol::Cryptomator {
            return Self {
                vault: Some(vault.clone()),
                ..self
            };
        }
        let through = vault.through(self.files.clone());
        Self {
            files: through.clone(),
            // A channel is the worker's own to close, as a connection it opened is.
            owns_files: self.owns_files || self.sftp.is_some(),
            sftp: None,
            vault_server: Some(self.files),
            vault: Some(through),
            handle: self.handle,
            hash_shell: self.hash_shell,
            _counted: self._counted,
        }
    }

    /// The vault this connection shows was locked, so nothing more goes over it. Unlocked
    /// again, the vault is reached through a new connection.
    fn shows_locked_vault(&self) -> bool {
        self.vault.as_ref().is_some_and(|vault| vault.is_locked())
    }

    /// An FTP connection borrowed from the browsing session, which other workers may be
    /// waiting for.
    pub fn borrows_ftp_connection(&self) -> bool {
        !self.owns_files && self.files.transport().is_ftp()
    }

    async fn close(self) {
        if let Some(fs) = &self.sftp {
            fs.close();
        }
        if self.owns_files {
            self.vault_server
                .as_ref()
                .unwrap_or(&self.files)
                .close()
                .await;
        }
        if let Some(handle) = self.handle {
            ssh::disconnect(&handle).await;
        }
    }
}

pub(super) struct Connections {
    worker_index: usize,
    open: HashMap<String, WorkerConnection>,
    last_used: Instant,
    /// Connections in a row a server refused this worker while it carried others.
    refusals: u32,
    /// After a refusal, the worker takes no job before this.
    parked_until: Option<Instant>,
}

impl Connections {
    fn new(worker_index: usize) -> Self {
        Self {
            worker_index,
            open: HashMap::new(),
            last_used: Instant::now(),
            refusals: 0,
            parked_until: None,
        }
    }

    /// The number this worker's connections have in the log.
    fn number(&self) -> usize {
        self.worker_index + 1
    }

    /// This worker's connection to a session's server, checked before it is used again and
    /// opened again when it has dropped. `key` tells apart a second connection to the same
    /// server, for copies within it.
    pub async fn get(
        &mut self,
        shared: &Shared,
        session_id: &str,
        key: &str,
    ) -> AppResult<&WorkerConnection> {
        self.last_used = Instant::now();
        if let Some(connection) = self.open.get(key) {
            let lost = if connection.shows_locked_vault() {
                Some(None)
            } else {
                connection.unusable().await.map(Some)
            };
            if let Some(reason) = lost {
                self.drop_connection(key).await;
                if let Some(reason) = reason {
                    shared.events.log(
                        LogLevel::Warn,
                        Some(session_id),
                        format!(
                            "Transfer connection {} to {} had dropped ({reason}); reconnecting before the next file",
                            self.number(),
                            label_of(shared, session_id)
                        ),
                    );
                }
            }
        }
        if !self.open.contains_key(key) {
            let target = shared.target(session_id)?;
            target.adopt_live_session(&shared.sessions).await;
            let compress = key.ends_with(COMPRESSED_KEY);
            let mut connection =
                open_connection(shared, &target, self.worker_index, compress).await?;
            connection._counted = Some(target.count_connection());
            self.open.insert(key.to_string(), connection);
        }
        Ok(&self.open[key])
    }

    /// Opens, or checks, every connection a job needs before it starts. On failure, the session
    /// whose connection could not be opened, with why.
    async fn prepare(
        &mut self,
        shared: &Shared,
        keys: &[(String, String)],
    ) -> Result<(), (String, AppError)> {
        for (session_id, key) in keys {
            if let Err(error) = self.get(shared, session_id, key).await {
                return Err((session_id.clone(), error));
            }
        }
        self.refusals = 0;
        Ok(())
    }

    /// What becomes of a job whose connection could not be opened. While the server carries
    /// other transfer connections it is refusing more, not out of reach: the job goes back in
    /// line for a worker that has a connection, and this worker waits before asking again.
    /// Otherwise the job fails like any other, or waits for the server to come back.
    fn refused(&mut self, shared: &Shared, session_id: &str, error: AppError) -> RunOutcome {
        let Ok(target) = shared.target(session_id) else {
            return RunOutcome::Failed(error);
        };
        let carrying = target.open_connections();
        if !error.is_connection_lost() || carrying == 0 {
            return RunOutcome::Failed(error);
        }
        let wait = FIRST_REFUSED_WAIT
            .saturating_mul(1 << self.refusals.min(5))
            .min(MAX_REFUSED_WAIT);
        self.refusals += 1;
        self.parked_until = Some(Instant::now() + wait);
        if target.log_refusal() {
            shared.events.log(
                LogLevel::Warn,
                Some(session_id),
                format!(
                    "{} did not accept transfer connection {} ({}); its files go over the {carrying} transfer {} it accepted, and the workers it refused ask again later",
                    target.label,
                    self.number(),
                    error.message,
                    if carrying == 1 { "connection" } else { "connections" },
                ),
            );
        }
        RunOutcome::Stopped
    }

    /// Why the first of these connections that is known to have ended did.
    fn end_reason(&self, keys: &[(String, String)]) -> Option<String> {
        keys.iter()
            .find_map(|(_, key)| self.open.get(key).and_then(WorkerConnection::end_reason))
    }

    fn existing(&self, key: &str) -> Option<&RemoteFs> {
        self.open
            .get(key)
            .and_then(|connection| connection.sftp.as_deref())
    }

    pub async fn drop_connection(&mut self, key: &str) {
        if let Some(connection) = self.open.remove(key) {
            connection.close().await;
        }
    }

    async fn close_all(&mut self) {
        for (_, connection) in self.open.drain() {
            connection.close().await;
        }
    }
}

/// The key of the connection a job's file moves over: a compressed one of its own when the
/// job asks for compression.
pub(super) fn connection_key(spec: &JobSpec) -> String {
    if spec
        .options
        .as_ref()
        .is_some_and(|options| options.compress)
    {
        format!("{}{COMPRESSED_KEY}", spec.session_id)
    } else {
        spec.session_id.clone()
    }
}

async fn open_connection(
    shared: &Shared,
    target: &SessionTarget,
    worker_index: usize,
    compress: bool,
) -> AppResult<WorkerConnection> {
    target
        .resolve_restored_route(shared.route_resolver.get())
        .await?;
    let login = target.login();
    let Some(vault) = &login.vault else {
        return open_server_connection(shared, target, &login, worker_index, compress).await;
    };
    // No connection is worth opening for a vault that was locked since the transfer was queued.
    vault.check_unlocked()?;
    let connection = open_server_connection(shared, target, &login, worker_index, compress).await?;
    Ok(connection.inside(vault))
}

/// A connection to the server itself, which for a vault's transfers is the server it is on.
async fn open_server_connection(
    shared: &Shared,
    target: &SessionTarget,
    login: &Login,
    worker_index: usize,
    compress: bool,
) -> AppResult<WorkerConnection> {
    let protocol = login.profile.protocol;
    if protocol.is_http() {
        // HTTP services take any number of requests over the browsing session's client.
        return match login.browsing_files.clone() {
            Some(files) => Ok(WorkerConnection::files(files, false)),
            None if target.is_restored() => Err(connect_first(target)),
            None => Err(AppError::session_not_found()),
        };
    }
    let browsing = shared.sessions.get(&login.browsing_session).await.ok();
    let separate = shared.settings().separate_connections && target.takes_separate_connections();
    // Without a browsing connection to share, a connection of its own is the only way.
    if separate || browsing.is_none() {
        let refusal =
            match connect_directly(shared, target, login, worker_index + 1, compress).await {
                Ok(connection) => {
                    if separate && target.accepted_separate_connection() {
                        shared.events.log(
                            LogLevel::Info,
                            Some(&target.session_id),
                            format!(
                                "{} accepts transfer connections of their own again",
                                target.label
                            ),
                        );
                    }
                    return Ok(connection);
                }
                Err(error) if error.kind == ErrorKind::HostKeyChanged => return Err(error),
                Err(error) if target.is_restored() && needs_login(&error) => {
                    return Err(connect_first(target))
                }
                Err(error) => error,
            };
        // With nothing else connected, the server is out of reach rather than refusing more.
        if browsing.is_none() {
            return Err(refusal);
        }
        if separate && target.refused_separate_connection() {
            shared.events.log(
                LogLevel::Warn,
                Some(&target.session_id),
                if protocol.is_ftp() {
                    format!(
                        "The server did not accept another connection ({}); transfers share the browsing connection",
                        refusal.message
                    )
                } else {
                    format!(
                        "The server did not accept another connection ({}); transfers share the browsing connection for now, and ask for their own again in {} s",
                        refusal.message,
                        super::SEPARATE_RETRY_AFTER.as_secs()
                    )
                },
            );
        }
    }
    let session = browsing.ok_or_else(AppError::session_not_found)?;
    match protocol {
        Protocol::Sftp => {
            // A vault's session has no connection of its own: the channel opens on its server's.
            let carrier = match session.server_session() {
                Some(server_session) => shared.sessions.get(server_session).await?,
                None => session,
            };
            Ok(WorkerConnection::sftp(carrier.open_channel().await?, None))
        }
        _ => Ok(WorkerConnection::files(session.files(), false)),
    }
}

async fn connect_directly(
    shared: &Shared,
    target: &SessionTarget,
    login: &Login,
    number: usize,
    compress: bool,
) -> AppResult<WorkerConnection> {
    let approval = (!login.host_key_fingerprint.is_empty())
        .then(|| HostKeyApproval::for_server(&login.profile, &login.host_key_fingerprint));
    let mut profile = login.profile.clone();
    profile.compression |= compress;
    let connection_id = if compress {
        format!("{}#{number}z", target.session_id)
    } else {
        format!("{}#{number}", target.session_id)
    };
    // Workers log one line each, not every handshake step.
    let quiet = Events::default();
    let _handshake = target.handshakes.acquire().await.ok();
    let connection = if login.profile.protocol.is_ftp() {
        let (files, _) = FtpFs::connect(
            &connection_id,
            &profile,
            &shared.sessions.certificates,
            approval,
            &quiet,
        )
        .await?;
        WorkerConnection::files(files, true)
    } else {
        let connection = ssh::connect(
            &connection_id,
            &profile,
            &shared.sessions.known_hosts,
            approval,
            &quiet,
        )
        .await?;
        match session::open_sftp(&connection.handle, &login.sudo).await {
            Ok(fs) => WorkerConnection::sftp(fs, Some(connection.handle)),
            Err(error) => {
                ssh::disconnect(&connection.handle).await;
                return Err(error);
            }
        }
    };
    shared.events.log(
        LogLevel::Info,
        Some(&target.session_id),
        if compress {
            format!(
                "Compressed transfer connection {number} to {} opened",
                target.label
            )
        } else {
            format!("Transfer connection {number} to {} opened", target.label)
        },
    );
    Ok(connection)
}

fn connect_first(target: &SessionTarget) -> AppError {
    AppError::new(
        ErrorKind::AuthFailed,
        format!(
            "Connect to {} to continue the transfers saved from last time",
            target.label
        ),
    )
}

/// Errors a saved login without its password or a confirmed host key runs into.
fn needs_login(error: &AppError) -> bool {
    matches!(
        error.kind,
        ErrorKind::AuthFailed | ErrorKind::PassphraseRequired | ErrorKind::HostKeyUnknown
    )
}

pub(super) async fn run(shared: Arc<Shared>, index: usize) {
    let mut connections = Connections::new(index);
    loop {
        {
            let mut live = shared.live_workers.lock().unwrap();
            let stopping = shared.stopping.load(Ordering::Relaxed);
            if stopping || index >= shared.settings.read().unwrap().workers as usize {
                live.remove(&index);
                break;
            }
        }
        if let Some(until) = connections.parked_until {
            let left = until.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                tokio::time::sleep(left.min(IDLE_POLL)).await;
                continue;
            }
            connections.parked_until = None;
        }
        let notified = shared.work.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let claim = shared.queue.lock().unwrap().claim(Instant::now());
        match claim {
            Some(claim) => execute(&shared, &mut connections, claim).await,
            None => {
                let _ = tokio::time::timeout(IDLE_POLL, notified).await;
                if !connections.open.is_empty() && connections.last_used.elapsed() > IDLE_DISCONNECT
                {
                    connections.close_all().await;
                }
            }
        }
    }
    connections.close_all().await;
}

/// The parts of a running job every transfer path needs.
pub(super) struct JobRef<'a> {
    pub shared: &'a Shared,
    pub id: JobId,
    pub run: &'a JobRun,
    pub spec: &'a JobSpec,
    pub settings: &'a TransferSettings,
}

impl JobRef<'_> {
    pub fn exists_action(&self, resolution: Option<ExistsAction>) -> ExistsAction {
        resolution
            .or(self
                .spec
                .batch
                .as_ref()
                .and_then(|batch| batch.exists_action))
            .or(self.shared.queue.lock().unwrap().conflict_override)
            .unwrap_or(self.settings.exists_action)
    }

    /// Marks what was written as untrustworthy, so the next attempt starts from the beginning.
    pub fn restart(&self, message: String) -> AppError {
        self.run.restart.store(true, Ordering::Relaxed);
        AppError::integrity(message)
    }

    pub fn retarget(&self, target: &str, name: String) {
        self.shared
            .queue
            .lock()
            .unwrap()
            .retarget(self.id, target.to_string(), name);
    }

    /// Records where the bytes go and, when the file can be split and is large enough, lets
    /// idle workers join.
    pub fn begin(&self, plan: Plan, start: u64, end: u64, splittable: bool) {
        let _ = self.run.plan.set(plan);
        let remaining = end.saturating_sub(start);
        let segmented =
            splittable && self.settings.segmented && remaining >= self.settings.segment_threshold();
        let piece_size = if segmented {
            (remaining / (u64::from(self.settings.max_segments) * 4))
                .clamp(MIN_SEGMENT_PIECE, MAX_SEGMENT_PIECE)
        } else {
            SINGLE_WORKER_PIECE
        };
        self.run.transferred.store(start, Ordering::Relaxed);
        self.run.start_pieces(Pieces::new(start, end, piece_size));
        if segmented {
            self.shared
                .queue
                .lock()
                .unwrap()
                .open_segments(self.id, self.settings.max_segments);
            self.shared.work.notify_waiters();
        }
    }

    pub fn log_starting_over(&self) {
        self.shared.events.log(
            LogLevel::Warn,
            Some(&self.spec.session_id),
            format!(
                "The part of {} already transferred does not match the source; starting it over",
                self.spec.name
            ),
        );
    }
}

pub(super) struct JobContext<'a> {
    pub shared: &'a Shared,
    pub fs: &'a RemoteFs,
    /// This worker's own connection; `None` when it borrows a channel of the browsing one.
    pub handle: Option<&'a SshHandle>,
    /// Where the shell on `handle` for checksum commands is kept.
    pub hash_shell: Option<&'a ShellSlot>,
    id: JobId,
    pub run: &'a JobRun,
    pub spec: &'a JobSpec,
    pub settings: &'a TransferSettings,
}

impl JobContext<'_> {
    pub(super) fn job(&self) -> JobRef<'_> {
        JobRef {
            shared: self.shared,
            id: self.id,
            run: self.run,
            spec: self.spec,
            settings: self.settings,
        }
    }

    fn copy_context(&self) -> CopyContext<'_> {
        let direction = self.spec.direction;
        CopyContext {
            fs: self.fs,
            run: self.run,
            limiter: self.shared.limiter_for(direction),
            job_limiter: self.shared.job_limiter(self.spec),
            total: self.shared.total_for(direction),
            request_size: self.settings.request_size(),
            requests_in_flight: self.settings.requests_in_flight as usize,
        }
    }

    fn exists_action(&self, resolution: Option<ExistsAction>) -> ExistsAction {
        self.job().exists_action(resolution)
    }

    /// A channel for running a command on the server: on this worker's connection, or on the
    /// browsing one when the worker borrows its channels.
    pub async fn command_channel(&self) -> AppResult<Channel<Msg>> {
        match self.handle {
            Some(handle) => Ok(handle.channel_open_session().await?),
            None => {
                let target = self.shared.target(&self.spec.session_id)?;
                let session = self
                    .shared
                    .sessions
                    .get(&target.login().browsing_session)
                    .await?;
                session.open_command_channel().await
            }
        }
    }

    fn restart(&self, message: String) -> AppError {
        self.job().restart(message)
    }

    fn retarget(&self, target: &str, name: String) {
        self.job().retarget(target, name);
    }

    /// How a handle this transfer wrote to is closed.
    pub(super) fn written(&self) -> Opened {
        Opened::ForWriting {
            sync: self.settings.flush_to_disk,
        }
    }

    /// What the first worker read as it closed, worth keeping only if no other worker joined.
    fn keep_closing_stat(&self, stat: Option<RemoteStat>) {
        if let Some(stat) = stat.filter(|_| !self.run.is_segmented()) {
            let _ = self.run.closing_stat.set(stat);
        }
    }

    fn begin(&self, plan: Plan, start: u64, end: u64) {
        self.job().begin(plan, start, end, true);
    }
}

async fn execute(shared: &Shared, connections: &mut Connections, claim: Claim) {
    let Claim {
        id,
        role,
        run,
        spec,
        resolution,
        resume,
    } = claim;
    let settings = shared.job_settings(&spec);
    let job = JobRef {
        shared,
        id,
        run: &run,
        spec: &spec,
        settings: &settings,
    };

    let streamed = streamed::applies(shared, &spec);
    let keys = job_connections(&spec, streamed);
    // A job that goes back in line because of its connection says so in a log line of its own.
    let mut back_in_line = false;
    let outcome = match connections.prepare(shared, &keys).await {
        Err((session_id, error)) => {
            let outcome = connections.refused(shared, &session_id, error);
            back_in_line = matches!(outcome, RunOutcome::Stopped);
            outcome
        }
        Ok(()) => {
            let result = if streamed {
                streamed::run(&job, connections, role, resolution, resume).await
            } else {
                run_sftp(&job, connections, role, resolution, resume).await
            };
            let outcome = result.unwrap_or_else(|error| {
                if error.kind == ErrorKind::Cancelled {
                    RunOutcome::Stopped
                } else {
                    RunOutcome::Failed(error)
                }
            });
            recover(&job, connections, &keys, outcome).await
        }
    };
    back_in_line |= matches!(outcome, RunOutcome::Interrupted(_));

    let release = shared.queue.lock().unwrap().release(id, &outcome);
    let outcome = match release {
        Release::Others => {
            shared.work.notify_waiters();
            return;
        }
        Release::Finalize => {
            let finalized = if streamed {
                streamed::finalize(&job, connections).await
            } else {
                finalize_sftp(&job, connections).await
            };
            match finalized {
                Ok(()) => RunOutcome::Completed,
                Err(error) if error.kind == ErrorKind::Cancelled => RunOutcome::Stopped,
                Err(error) => {
                    let outcome =
                        recover(&job, connections, &keys, RunOutcome::Failed(error)).await;
                    back_in_line |= matches!(outcome, RunOutcome::Interrupted(_));
                    outcome
                }
            }
        }
        Release::Settle => {
            if !run.restart.load(Ordering::Relaxed) {
                trim_partial(connections.existing(&connection_key(&spec)), &run, &spec).await;
            }
            run.unfinalized(outcome)
        }
    };

    let (settled, change, abandoned) = {
        let mut queue = shared.queue.lock().unwrap();
        let change = queue.settle(id, outcome, &settings, Instant::now());
        let settled = queue.job(id).map(|job| {
            (
                job.state,
                job.error.clone(),
                job.spec.clone(),
                job.reconnecting,
            )
        });
        (settled, change, shared.take_abandoned(&mut queue))
    };
    let error = settled.as_ref().and_then(|(_, error, _, _)| error.clone());
    if let Some((state, error, spec, false)) = settled {
        if !(back_in_line && state == JobState::Queued) {
            log_result(shared, &settings, state, error, &spec);
        }
    }
    if let Some(change) = change {
        log_server_change(shared, &spec.session_id, change, error.as_deref());
    }
    discard_partials(shared, connections, abandoned).await;
    shared.work.notify_waiters();
}

/// The connections a job's bytes move over, each as the session it reaches and its key.
fn job_connections(spec: &JobSpec, streamed: bool) -> Vec<(String, String)> {
    let key = if streamed {
        spec.session_id.clone()
    } else {
        connection_key(spec)
    };
    let mut keys = vec![(spec.session_id.clone(), key)];
    if let (Some(source_id), Some(source_key)) =
        (&spec.source_session_id, streamed::source_key(spec))
    {
        keys.push((source_id.clone(), source_key));
    }
    keys
}

async fn drop_job_connections(connections: &mut Connections, keys: &[(String, String)]) {
    for (_, key) in keys {
        connections.drop_connection(key).await;
    }
}

/// After a job failed because a connection dropped under it: opens the connection again right
/// away, so the job goes back in line without using up a retry, and says why it dropped. When
/// the server cannot be reached again, the job fails, or waits for the server, as before.
async fn recover(
    job: &JobRef<'_>,
    connections: &mut Connections,
    keys: &[(String, String)],
    outcome: RunOutcome,
) -> RunOutcome {
    let RunOutcome::Failed(error) = outcome else {
        return outcome;
    };
    if !error.is_connection_lost() {
        return RunOutcome::Failed(error);
    }
    let shared = job.shared;
    let reason = connections.end_reason(keys);
    let error = explained(error, reason.as_deref());
    drop_job_connections(connections, keys).await;
    // HTTP services have no connection of a worker's own to open again.
    let reopens = keys.iter().all(|(session_id, _)| {
        shared
            .target(session_id)
            .is_ok_and(|target| !target.protocol().is_http())
    });
    if !reopens {
        return RunOutcome::Failed(error);
    }
    let mut reopened = connections.prepare(shared, keys).await;
    if reopened.is_err() {
        tokio::time::sleep(REOPEN_PAUSE).await;
        reopened = connections.prepare(shared, keys).await;
    }
    let refusal = match reopened {
        Ok(()) => None,
        Err((session_id, refusal)) => Some((session_id, refusal)),
    };
    if let Some((session_id, refusal)) = refusal {
        // Out of reach: the queue waits for the server, or the job fails.
        if !matches!(
            connections.refused(shared, &session_id, refusal),
            RunOutcome::Stopped
        ) {
            return RunOutcome::Failed(error);
        }
    }
    let session_id = &job.spec.session_id;
    shared.events.log(
        LogLevel::Warn,
        Some(session_id),
        format!(
            "Transfer connection {} to {} dropped during {} ({}); {}",
            connections.number(),
            label_of(shared, session_id),
            job.spec.name,
            reason.as_deref().unwrap_or(&error.message),
            if connections.parked_until.is_some() {
                "the file goes back in line for another connection"
            } else {
                "reconnected, and the file goes again"
            }
        ),
    );
    RunOutcome::Interrupted(error)
}

/// The error a dropped connection left, with why it dropped when that is known.
fn explained(mut error: AppError, reason: Option<&str>) -> AppError {
    let Some(reason) = reason else {
        return error;
    };
    if error.message.contains(reason) {
        return error;
    }
    error.message = if error.message == CONNECTION_CLOSED {
        let mut letters = reason.chars();
        letters
            .next()
            .map(|first| first.to_uppercase().chain(letters).collect())
            .unwrap_or_default()
    } else {
        format!("{} ({reason})", error.message)
    };
    error
}

/// The name a session's server goes by in the log.
fn label_of(shared: &Shared, session_id: &str) -> String {
    shared
        .target(session_id)
        .map(|target| target.label.clone())
        .unwrap_or_else(|_| "the server".into())
}

/// The pipelined path for SFTP uploads and downloads.
async fn run_sftp(
    job: &JobRef<'_>,
    connections: &mut Connections,
    role: Role,
    resolution: Option<ExistsAction>,
    resume: Option<ResumePoint>,
) -> AppResult<RunOutcome> {
    let spec = job.spec;
    let connection = connections
        .get(job.shared, &spec.session_id, &connection_key(spec))
        .await?;
    let context = sftp_context(job, connection)?;
    match (spec.kind, role, spec.direction) {
        (JobKind::Folder, _, _) => expand_folder(job, context.fs, None).await,
        (JobKind::File, Role::Primary, Direction::Download) => {
            download(&context, resolution, resume).await
        }
        (JobKind::File, Role::Primary, _) => upload(&context, resolution, resume).await,
        (JobKind::File, Role::Helper, _) => help(&context).await,
    }
}

async fn finalize_sftp(job: &JobRef<'_>, connections: &mut Connections) -> AppResult<()> {
    let spec = job.spec;
    let connection = connections
        .get(job.shared, &spec.session_id, &connection_key(spec))
        .await?;
    let context = sftp_context(job, connection)?;
    match spec.direction {
        Direction::Download => finalize_download(&context).await?,
        Direction::Upload | Direction::Relay => finalize_upload(&context).await?,
    }
    finish_file(&context).await;
    Ok(())
}

fn sftp_context<'a>(
    job: &JobRef<'a>,
    connection: &'a WorkerConnection,
) -> AppResult<JobContext<'a>> {
    let fs = connection
        .sftp
        .as_deref()
        .ok_or_else(|| AppError::unsupported("This transfer needs an SFTP connection"))?;
    Ok(JobContext {
        shared: job.shared,
        fs,
        handle: connection.handle.as_ref(),
        hash_shell: connection.handle.as_ref().map(|_| &connection.hash_shell),
        id: job.id,
        run: job.run,
        spec: job.spec,
        settings: job.settings,
    })
}

fn log_server_change(shared: &Shared, session_id: &str, change: ServerChange, error: Option<&str>) {
    let label = label_of(shared, session_id);
    let reason = error
        .and_then(|error| error.strip_suffix(" (reconnecting)"))
        .unwrap_or("connection lost");
    let (level, message) = match change {
        ServerChange::Lost { retry_in } => (
            LogLevel::Warn,
            format!(
                "Lost the connection to {label} ({reason}); its transfers continue when it is back, trying again in {} s",
                retry_in.as_secs()
            ),
        ),
        ServerChange::Back => (
            LogLevel::Info,
            format!("Reconnected to {label}; its transfers continue"),
        ),
        ServerChange::GaveUp { failed } => (
            LogLevel::Error,
            format!(
                "Could not reconnect to {label}; {failed} {} failed",
                if failed == 1 { "transfer" } else { "transfers" }
            ),
        ),
    };
    shared.events.log(level, Some(session_id), message);
}

/// Deletes the temporary files of transfers removed from the queue before they finished, and
/// says which folders changed.
async fn discard_partials(
    shared: &Shared,
    connections: &Connections,
    abandoned: Vec<(Abandoned, Option<Arc<SessionTarget>>)>,
) {
    for (partial, target) in abandoned {
        match partial.direction {
            Direction::Download => {
                let _ = tokio::fs::remove_file(&partial.path).await;
            }
            Direction::Upload | Direction::Relay => {
                let paths = std::slice::from_ref(&partial.path);
                match (connections.existing(&partial.session_id), target) {
                    (Some(fs), _) => {
                        let _ = fs.delete(paths).await;
                    }
                    (None, Some(target)) => {
                        super::discard_with_browsing_session(shared, &target, &partial).await
                    }
                    (None, None) => {}
                }
            }
        }
        shared.queue.lock().unwrap().deleted(&partial);
    }
}

fn log_result(
    shared: &Shared,
    settings: &TransferSettings,
    state: JobState,
    error: Option<String>,
    spec: &JobSpec,
) {
    let (verb, past) = match spec.direction {
        Direction::Upload => ("Upload", "Uploaded"),
        Direction::Download => ("Download", "Downloaded"),
        Direction::Relay => ("Copy", "Copied"),
    };
    let session = Some(spec.session_id.as_str());
    match state {
        JobState::Failed => shared.events.log(
            LogLevel::Error,
            session,
            format!(
                "{verb} of {} failed: {}",
                spec.source,
                error.unwrap_or_default()
            ),
        ),
        JobState::Queued if error.is_some() => shared.events.log(
            LogLevel::Warn,
            session,
            format!(
                "{verb} of {} interrupted: {}",
                spec.source,
                error.unwrap_or_default()
            ),
        ),
        JobState::Done if settings.log_each_file && spec.kind == JobKind::File => {
            shared.events.log(
                LogLevel::Info,
                session,
                format!(
                    "{past} {} to {} ({})",
                    spec.source,
                    spec.target,
                    format_size(spec.size)
                ),
            )
        }
        JobState::Skipped if settings.log_each_file => shared.events.log(
            LogLevel::Info,
            session,
            format!("Skipped {}: {}", spec.source, error.unwrap_or_default()),
        ),
        _ => {}
    }
}

/// Lists a folder and queues its contents. `remote` is the server of an upload or download,
/// or the target of a relay; `source` is the server a relay reads from.
pub(super) async fn expand_folder(
    job: &JobRef<'_>,
    remote: &dyn RemoteFileSystem,
    source: Option<&dyn RemoteFileSystem>,
) -> AppResult<RunOutcome> {
    let spec = job.spec;
    let listing = match spec.direction {
        Direction::Download => remote.list_dir(&spec.source).await?,
        Direction::Upload => {
            let source = spec.source.clone();
            tokio::task::spawn_blocking(move || local::list_dir(&source)).await??
        }
        Direction::Relay => {
            source
                .ok_or_else(AppError::session_not_found)?
                .list_dir(&spec.source)
                .await?
        }
    };
    if spec.ancestors.contains(&listing.path) {
        return Ok(RunOutcome::Skipped(format!(
            "{} links back to a folder above it",
            spec.source
        )));
    }
    match spec.direction {
        Direction::Download => {
            let target = spec.target.clone();
            tokio::task::spawn_blocking(move || std::fs::create_dir_all(&target))
                .await?
                .map_err(|error| AppError::from(error).with_path(spec.target.clone()))?;
        }
        Direction::Upload | Direction::Relay => remote.ensure_dir(&spec.target).await?,
    }

    let mut ancestors = spec.ancestors.to_vec();
    ancestors.push(listing.path.clone());
    let ancestors: Arc<[String]> = ancestors.into();
    let mut entries = listing.entries;
    entries.sort_by(|left, right| {
        left.is_dir_like()
            .cmp(&right.is_dir_like())
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut skipped = 0;
    let mut children = Vec::with_capacity(entries.len());
    for entry in entries {
        let is_dir = entry.is_dir_like();
        let is_file = entry.kind == EntryKind::File || entry.link_target == Some(LinkTarget::File);
        // A server could send names that climb out of the target folder.
        let valid_name = local::validate_name(&entry.name).is_ok();
        if !(is_dir || is_file) || !valid_name {
            skipped += 1;
            continue;
        }
        let target = match spec.direction {
            Direction::Upload | Direction::Relay => remote_path::join(&spec.target, &entry.name),
            Direction::Download => Path::new(&spec.target)
                .join(&entry.name)
                .to_string_lossy()
                .into_owned(),
        };
        children.push(JobSpec {
            session_id: spec.session_id.clone(),
            source_session_id: spec.source_session_id.clone(),
            direction: spec.direction,
            kind: if is_dir {
                JobKind::Folder
            } else {
                JobKind::File
            },
            source: entry.path,
            target,
            target_directory: spec.target.clone(),
            size: if is_dir { 0 } else { entry.size },
            ancestors: ancestors.clone(),
            options: spec.options.clone(),
            batch: spec.batch.clone(),
            name: entry.name,
        });
    }
    if skipped > 0 {
        job.shared.events.log(
            LogLevel::Warn,
            Some(&spec.session_id),
            format!(
                "Skipped {skipped} {} in {} that {} not regular files or folders",
                if skipped == 1 { "item" } else { "items" },
                spec.source,
                if skipped == 1 { "is" } else { "are" },
            ),
        );
    }
    Ok(RunOutcome::Expanded(children))
}

/// Where a file's bytes go and from which offset.
pub(super) struct Destination {
    pub target: String,
    /// A temporary file renamed over `target` once complete; `None` writes the target itself.
    pub partial: Option<String>,
    pub start: u64,
}

impl Destination {
    pub fn in_place(target: &str, start: u64) -> Self {
        Self {
            target: target.to_string(),
            partial: None,
            start,
        }
    }

    pub fn write_path(&self) -> &str {
        self.partial.as_deref().unwrap_or(&self.target)
    }
}

/// Whether a file name is that of a download or upload still under way.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub(crate) fn is_partial_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(PARTIAL_SUFFIX)
}

/// `.name.poros-part`, unless that would be too long a name.
fn partial_name(name: &str) -> Option<String> {
    let partial = format!(".{name}{PARTIAL_SUFFIX}");
    (partial.len() <= MAX_NAME_BYTES).then_some(partial)
}

fn local_partial(target: &str) -> Option<String> {
    let path = Path::new(target);
    let name = partial_name(&path.file_name()?.to_string_lossy())?;
    Some(path.with_file_name(name).to_string_lossy().into_owned())
}

fn remote_partial(target: &str) -> Option<String> {
    let parent = remote_path::parent(target)?;
    Some(remote_path::join(
        &parent,
        &partial_name(remote_path::file_name(target))?,
    ))
}

/// A new local file: through a temporary file, unless that is turned off or the target is a
/// link, which must be written through rather than replaced.
pub(super) async fn fresh_download(settings: &TransferSettings, target: String) -> Destination {
    let wanted = settings.temporary_files && !delta::is_local_symlink(Path::new(&target)).await;
    Destination {
        partial: wanted.then(|| local_partial(&target)).flatten(),
        target,
        start: 0,
    }
}

async fn fresh_upload(
    context: &JobContext<'_>,
    target: String,
    replaces: bool,
) -> AppResult<Destination> {
    let wanted =
        context.settings.temporary_files && !(replaces && context.fs.is_symlink(&target).await?);
    Ok(Destination {
        partial: wanted.then(|| remote_partial(&target)).flatten(),
        target,
        start: 0,
    })
}

/// `stamp` is a local source's, compared when the resume point has one too.
pub(super) fn source_changed(
    resume: &ResumePoint,
    source: FileFacts,
    stamp: Option<SourceStamp>,
) -> bool {
    resume.source_size != source.size
        || resume.source_modified != source.modified
        || matches!((resume.source_stamp, stamp), (Some(then), Some(now)) if then != now)
}

/// Whether a local source differs from when its transfer started, by size, time or stamp.
pub(super) async fn local_source_changed(source: &str, plan: &Plan) -> AppResult<bool> {
    let then = FileFacts {
        size: plan.source_size,
        modified: plan.source_modified,
    };
    local_source_differs(source, then, plan.source_stamp).await
}

/// Whether a local source differs from `then` by size, time or `stamp`.
pub(super) async fn local_source_differs(
    source: &str,
    then: FileFacts,
    stamp: Option<SourceStamp>,
) -> AppResult<bool> {
    let metadata = match tokio::fs::metadata(source).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(AppError::from(error).with_path(source)),
    };
    Ok(metadata.len() != then.size
        || modified_seconds(&metadata) != then.modified
        || stamp.is_some_and(|stamp| stamp != SourceStamp::of(&metadata)))
}

async fn download(
    context: &JobContext<'_>,
    resolution: Option<ExistsAction>,
    resume: Option<ResumePoint>,
) -> AppResult<RunOutcome> {
    let spec = context.spec;
    let source = context.fs.stat(&spec.source).await?.ok_or_else(|| {
        AppError::new(
            ErrorKind::NotFound,
            format!("{} no longer exists", spec.source),
        )
        .with_path(spec.source.clone())
    })?;
    if source.is_dir {
        return Err(AppError::invalid(format!("{} is a folder", spec.source)));
    }
    let source_facts = FileFacts {
        size: source.size,
        modified: source.modified,
    };

    let fresh = |target: String| fresh_download(context.settings, target);
    let existing = local_facts(&spec.target).await?;
    let mut destination = match (resume, existing) {
        (Some(resume), _) if source_changed(&resume, source_facts, None) => {
            fresh(spec.target.clone()).await
        }
        (Some(resume), existing) => {
            let written = match &resume.partial {
                Some(partial) => local_facts(partial).await?,
                None => existing,
            };
            let on_disk = written.map_or(0, |(_, facts)| facts.size);
            Destination {
                target: spec.target.clone(),
                partial: resume.partial,
                start: resume.offset.min(on_disk).min(source.size),
            }
        }
        (None, None) => fresh(spec.target.clone()).await,
        (None, Some((true, _))) => return Err(folder_in_the_way(spec)),
        (None, Some((false, target_facts))) => {
            match decide(
                context.exists_action(resolution),
                source_facts,
                target_facts,
            ) {
                Decision::Ask => return Ok(conflict(source_facts, target_facts)),
                Decision::Skip => return Ok(RunOutcome::Skipped("Already exists".into())),
                Decision::Rename => {
                    let (target, name) = free_local_name(&spec.target).await?;
                    context.retarget(&target, name);
                    fresh(target).await
                }
                Decision::Write { offset: 0 } => {
                    if let Some(outcome) =
                        delta::try_download(context, &source, target_facts).await?
                    {
                        return Ok(outcome);
                    }
                    fresh(spec.target.clone()).await
                }
                Decision::Write { offset } => Destination::in_place(&spec.target, offset),
            }
        }
    };

    let write_path = destination.write_path().to_string();
    let mut file = OpenOptions::new()
        .write(true)
        .read(true)
        .create(true)
        .truncate(destination.start == 0)
        .open(&write_path)
        .await
        .map_err(|error| AppError::from(error).with_path(write_path.clone()))?;
    if destination.start > 0 {
        let copies = Copies {
            remote: &spec.source,
            local: &write_path,
            length: destination.start,
        };
        let start = match resume_point_checked(context, &copies, source.size).await? {
            Some(start) => start,
            None => {
                let window = check_window(destination.start);
                let theirs = context
                    .fs
                    .read_range(&spec.source, window.start, window.len)
                    .await?;
                let ours = read_local_range(&mut file, window.start, window.len).await?;
                if theirs == ours {
                    destination.start
                } else {
                    context.job().log_starting_over();
                    0
                }
            }
        };
        if start < destination.start {
            file.set_len(start).await?;
            destination.start = start;
        }
    }
    context.begin(
        Plan {
            target: write_path,
            rename_to: destination.partial.is_some().then_some(destination.target),
            source_size: source.size,
            source_modified: source.modified,
            source_permissions: source.permissions,
            source_stamp: None,
            replaced_permissions: None,
        },
        destination.start,
        source.size,
    );
    let handle = context.fs.open_for_read(&spec.source).await?;
    let copied = copy::download(&context.copy_context(), &handle, &mut file).await;
    let (stat, _) = context
        .fs
        .close_and_stat(handle, Opened::ForReading, &context.run.cancel)
        .await;
    copied?;
    context.keep_closing_stat(stat);
    Ok(RunOutcome::Completed)
}

async fn upload(
    context: &JobContext<'_>,
    resolution: Option<ExistsAction>,
    resume: Option<ResumePoint>,
) -> AppResult<RunOutcome> {
    let spec = context.spec;
    let metadata = tokio::fs::metadata(&spec.source)
        .await
        .map_err(|error| AppError::from(error).with_path(spec.source.clone()))?;
    if metadata.is_dir() {
        return Err(AppError::invalid(format!("{} is a folder", spec.source)));
    }
    let source_facts = FileFacts {
        size: metadata.len(),
        modified: modified_seconds(&metadata),
    };
    let source_stamp = SourceStamp::of(&metadata);

    let fs = context.fs;
    let fresh = |target: String, replaces: bool| fresh_upload(context, target, replaces);
    let existing = fs.stat(&spec.target).await?;
    let mut destination = match (resume, existing) {
        (Some(resume), existing) if source_changed(&resume, source_facts, Some(source_stamp)) => {
            fresh(spec.target.clone(), existing.is_some()).await?
        }
        (Some(resume), existing) => {
            let written = match &resume.partial {
                Some(partial) => fs.stat(partial).await?,
                None => existing,
            };
            let on_server = written.map_or(0, |stat| stat.size);
            Destination {
                target: spec.target.clone(),
                partial: resume.partial,
                start: resume.offset.min(on_server).min(source_facts.size),
            }
        }
        (None, None) => fresh(spec.target.clone(), false).await?,
        (None, Some(stat)) if stat.is_dir => return Err(folder_in_the_way(spec)),
        (None, Some(stat)) => {
            let target_facts = FileFacts {
                size: stat.size,
                modified: stat.modified,
            };
            match decide(
                context.exists_action(resolution),
                source_facts,
                target_facts,
            ) {
                Decision::Ask => return Ok(conflict(source_facts, target_facts)),
                Decision::Skip => return Ok(RunOutcome::Skipped("Already exists".into())),
                Decision::Rename => {
                    let (target, name) = free_remote_name(fs, &spec.target).await?;
                    context.retarget(&target, name);
                    fresh(target, false).await?
                }
                Decision::Write { offset: 0 } => {
                    if let Some(outcome) =
                        delta::try_upload(context, &metadata, source_facts, &stat).await?
                    {
                        return Ok(outcome);
                    }
                    fresh(spec.target.clone(), true).await?
                }
                Decision::Write { offset } => Destination::in_place(&spec.target, offset),
            }
        }
    };

    let source_permissions = local_permissions(&metadata);
    let replaced_permissions = existing.and_then(|stat| stat.permissions);
    let permissions = if context.settings.preserve_permissions {
        source_permissions
    } else {
        replaced_permissions
    };
    let mut file = File::open(&spec.source)
        .await
        .map_err(|error| AppError::from(error).with_path(spec.source.clone()))?;
    let truncate = destination.start == 0;
    let handle = match fs
        .open_for_write(destination.write_path(), truncate, permissions)
        .await
    {
        // A folder may let files be replaced but not created.
        Err(error)
            if destination.partial.is_some() && error.kind == ErrorKind::PermissionDenied =>
        {
            destination = Destination::in_place(&spec.target, 0);
            fs.open_for_write(&spec.target, true, permissions).await?
        }
        opened => opened?,
    };
    if destination.start > 0 {
        let copies = Copies {
            remote: destination.write_path(),
            local: &spec.source,
            length: destination.start,
        };
        let start = match resume_point_checked(context, &copies, source_facts.size).await? {
            Some(start) => start,
            None => {
                let window = check_window(destination.start);
                let theirs = fs
                    .read_range(destination.write_path(), window.start, window.len)
                    .await?;
                let ours = read_local_range(&mut file, window.start, window.len).await?;
                if theirs == ours {
                    destination.start
                } else {
                    context.job().log_starting_over();
                    0
                }
            }
        };
        if start < destination.start {
            fs.truncate(destination.write_path(), start).await?;
            destination.start = start;
        }
    }
    let write_path = destination.write_path().to_string();
    context.begin(
        Plan {
            target: write_path,
            rename_to: destination.partial.is_some().then_some(destination.target),
            source_size: source_facts.size,
            source_modified: source_facts.modified,
            source_permissions,
            source_stamp: Some(source_stamp),
            replaced_permissions,
        },
        destination.start,
        source_facts.size,
    );
    let copied = copy::upload(&context.copy_context(), &mut file, &handle).await;
    let (stat, closed) = fs
        .close_and_stat(handle, context.written(), &context.run.cancel)
        .await;
    copied?;
    closed?;
    context.keep_closing_stat(stat);
    Ok(RunOutcome::Completed)
}

/// Where a resumed file continues once the part already transferred is compared part by part
/// on both sides; `None` when that is turned off or the server cannot do it.
async fn resume_point_checked(
    context: &JobContext<'_>,
    copies: &Copies<'_>,
    file_length: u64,
) -> AppResult<Option<u64>> {
    if !context.settings.verify_resume {
        return Ok(None);
    }
    let Some(start) = verify::resume_from(context, copies, file_length).await? else {
        return Ok(None);
    };
    if start < copies.length {
        let message = if start == 0 {
            format!(
                "The part of {} already transferred does not match the source; starting it over",
                context.spec.name
            )
        } else {
            format!(
                "The part of {} already transferred differs from the source after {}; continuing from there",
                context.spec.name,
                format_size(start)
            )
        };
        context
            .shared
            .events
            .log(LogLevel::Warn, Some(&context.spec.session_id), message);
    }
    Ok(Some(start))
}

/// Compares a finished file with its source and sends again the parts that differ, when they
/// are few. The file is still under its temporary name. A server that can hash nothing, with
/// reading back turned off, passes on the size check alone. `true` when parts were repaired.
async fn check_contents(context: &JobContext<'_>, copies: &Copies<'_>) -> AppResult<bool> {
    let Checked::Different { parts, damaged } = verify::compare(context, copies).await? else {
        return Ok(false);
    };
    let spec = context.spec;
    let mismatch = match spec.direction {
        Direction::Download => format!(
            "The downloaded copy of {} does not match the server's copy",
            spec.name
        ),
        Direction::Upload | Direction::Relay => format!(
            "The copy of {} on the server does not match the local file",
            spec.name
        ),
    };
    if !(context.settings.repair_parts && verify::repairable(parts, copies.length, &damaged)) {
        return Err(context.restart(mismatch));
    }
    let rewritten = verify::repair(context, copies, parts, &damaged).await?;
    if !matches!(verify::compare(context, copies).await?, Checked::Same) {
        return Err(context.restart(mismatch));
    }
    context.shared.events.log(
        LogLevel::Warn,
        Some(&spec.session_id),
        format!(
            "{mismatch} in {} of its {} parts; sent {} of it again, and it matches now",
            damaged.len(),
            parts.count(copies.length),
            format_size(rewritten)
        ),
    );
    Ok(true)
}

/// The bytes just before `start` that both sides must agree on before a file continues.
pub(super) struct CheckWindow {
    pub start: u64,
    pub len: u32,
}

pub(super) fn check_window(start: u64) -> CheckWindow {
    let len = start.min(RESUME_CHECK_BYTES);
    CheckWindow {
        start: start - len,
        len: len as u32,
    }
}

pub(super) async fn read_local_range(file: &mut File, offset: u64, len: u32) -> AppResult<Vec<u8>> {
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut data = Vec::with_capacity(len as usize);
    file.take(u64::from(len)).read_to_end(&mut data).await?;
    Ok(data)
}

/// A worker joining a large file the first worker already opened.
async fn help(context: &JobContext<'_>) -> AppResult<RunOutcome> {
    let Some(plan) = context.run.plan.get() else {
        return Ok(RunOutcome::Completed);
    };
    let spec = context.spec;
    match spec.direction {
        Direction::Download => {
            let mut file = OpenOptions::new()
                .write(true)
                .open(&plan.target)
                .await
                .map_err(|error| AppError::from(error).with_path(plan.target.clone()))?;
            let handle = context.fs.open_for_read(&spec.source).await?;
            let copied = copy::download(&context.copy_context(), &handle, &mut file).await;
            let _ = context.fs.close_handle(handle).await;
            copied?;
        }
        Direction::Upload | Direction::Relay => {
            let mut file = File::open(&spec.source)
                .await
                .map_err(|error| AppError::from(error).with_path(spec.source.clone()))?;
            let handle = context.fs.open_for_write(&plan.target, false, None).await?;
            let copied = copy::upload(&context.copy_context(), &mut file, &handle).await;
            let (_, closed) = context
                .fs
                .close_and_stat(handle, context.written(), &context.run.cancel)
                .await;
            copied?;
            closed?;
        }
    }
    Ok(RunOutcome::Completed)
}

/// Checks the finished file, sets its time and permissions and moves it into place.
async fn finalize_download(context: &JobContext<'_>) -> AppResult<()> {
    let (run, spec, settings) = (context.run, context.spec, context.settings);
    let Some(plan) = run.plan.get().cloned() else {
        return Ok(());
    };
    let source = match run.closing_stat.get() {
        Some(stat) => Some(*stat),
        None => context.fs.stat(&spec.source).await?,
    };
    let end = downloaded_end(&context.job(), &plan, source)?;
    let target = plan.target.clone();
    let truncate = if settings.verify_checksums {
        let written = target.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&written)?
                .set_len(end)
        })
        .await?
        .map_err(|error| AppError::from(error).with_path(target.clone()))?;
        let copies = Copies {
            remote: &spec.source,
            local: &target,
            length: end,
        };
        // A copy that matches what the server holds now is whole. One that took repairing
        // may be of a source that changed since, which starts over.
        if check_contents(context, &copies).await? {
            let source = context.fs.stat(&spec.source).await?;
            downloaded_end(&context.job(), &plan, source)?;
        }
        false
    } else {
        true
    };
    if settings.check_published {
        let source = published::Source::Sftp(context.fs);
        check_published(&context.job(), source, &plan, end, truncate).await?;
    }
    let backup = spec
        .options
        .as_ref()
        .and_then(|options| options.backup.as_ref())
        .map(|backup| backup.local_path(&spec.target));
    complete_download(&context.job(), plan, end, truncate, backup).await
}

/// Checks a download against the checksums and signatures published beside its source. A file
/// that fails is not saved: its temporary file is deleted, and so is a file written in place
/// that holds only this attempt's bytes. One resumed onto what was already there, or written
/// through a link, is left where it is, and the error says so.
pub(super) async fn check_published(
    job: &JobRef<'_>,
    source: published::Source<'_>,
    plan: &Plan,
    end: u64,
    truncate: bool,
) -> AppResult<()> {
    if truncate {
        let written = plan.target.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&written)?
                .set_len(end)
        })
        .await?
        .map_err(|error| AppError::from(error).with_path(plan.target.clone()))?;
    }
    let checked = published::check(job, source, &job.spec.source, Path::new(&plan.target)).await;
    let Err(error) = checked else {
        return Ok(());
    };
    if error.kind != ErrorKind::Untrusted {
        return Err(error);
    }
    job.run.restart.store(true, Ordering::Relaxed);
    let only_this_attempt = plan.rename_to.is_some()
        || (job.run.start() == Some(0) && !delta::is_local_symlink(Path::new(&plan.target)).await);
    if only_this_attempt {
        let _ = tokio::fs::remove_file(&plan.target).await;
        return Err(published::rejected(error, None));
    }
    Err(published::rejected(error, Some(&plan.target)))
}

/// Where the downloaded file ends, once the source is known not to have changed meanwhile.
pub(super) fn downloaded_end(
    job: &JobRef<'_>,
    plan: &Plan,
    source: Option<RemoteStat>,
) -> AppResult<u64> {
    let end = job.run.end().unwrap_or(0);
    let unchanged = source
        .is_some_and(|stat| stat.size == plan.source_size && stat.modified == plan.source_modified)
        && end == plan.source_size;
    if !unchanged {
        return Err(job.restart(format!(
            "{} changed on the server while it was being downloaded",
            job.spec.name
        )));
    }
    Ok(end)
}

/// Sets the time and permissions of a downloaded file and moves it into place. `truncate`
/// cuts it to `end` first.
pub(super) async fn complete_download(
    job: &JobRef<'_>,
    plan: Plan,
    end: u64,
    truncate: bool,
    backup: Option<PathBuf>,
) -> AppResult<()> {
    let settings = job.settings;
    let modified = settings
        .preserve_timestamps
        .then_some(plan.source_modified)
        .flatten();
    let preserve_permissions = settings.preserve_permissions;
    let flush = settings.flush_to_disk;
    let check_metadata = settings.check_metadata;
    let target = plan.target.clone();
    let complete = move || -> std::io::Result<Vec<String>> {
        let file = std::fs::OpenOptions::new().write(true).open(&plan.target)?;
        // Workers write pieces out of order, and a resumed file may be longer than its source.
        if truncate {
            file.set_len(end)?;
        }
        if let Some(seconds) = modified.and_then(|seconds| u64::try_from(seconds).ok()) {
            file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))?;
        }
        let permissions = if preserve_permissions {
            plan.source_permissions
        } else {
            // A file replaced through a temporary one keeps its permissions.
            plan.rename_to
                .as_ref()
                .and_then(|replaced| std::fs::metadata(replaced).ok())
                .and_then(|metadata| local_permissions(&metadata))
        };
        set_local_permissions(&file, permissions)?;
        if flush {
            file.sync_all()?;
        }
        drop(file);
        let finished = match &plan.rename_to {
            Some(replaced) => {
                if let Some(backup) = &backup {
                    keep_local_backup(Path::new(replaced), backup)?;
                }
                std::fs::rename(&plan.target, replaced)?;
                if flush {
                    sync_folder(Path::new(replaced));
                }
                replaced.as_str()
            }
            None => plan.target.as_str(),
        };
        if !check_metadata {
            return Ok(Vec::new());
        }
        let metadata = std::fs::metadata(finished)?;
        Ok(metadata_problems(
            Some((end, metadata.len())),
            modified.zip(modified_seconds(&metadata)),
            permissions.zip(local_permissions(&metadata)),
            LOCAL_TIME_TOLERANCE,
        ))
    };
    let problems = tokio::task::spawn_blocking(complete)
        .await?
        .map_err(|error| AppError::from(error).with_path(target))?;
    log_metadata_problems(job, "This computer", &problems);
    Ok(())
}

/// Makes a rename durable: on Unix the folder entry is flushed too. Best effort.
pub(super) fn sync_folder(path: &Path) {
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        if let Ok(folder) = std::fs::File::open(folder) {
            let _ = folder.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// What differs between a finished file and what was asked of it: each pair is (expected,
/// found). Times within `tolerance` seconds count as kept, for file systems that store them
/// coarsely (FAT keeps two-second steps).
pub(super) fn metadata_problems(
    size: Option<(u64, u64)>,
    modified: Option<(i64, i64)>,
    permissions: Option<(u32, u32)>,
    tolerance: i64,
) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some((expected, found)) = size.filter(|(expected, found)| expected != found) {
        problems.push(format!(
            "a size of {} instead of {}",
            format_size(found),
            format_size(expected)
        ));
    }
    if let Some((expected, found)) =
        modified.filter(|(expected, found)| (expected - found).abs() > tolerance)
    {
        problems.push(format!(
            "a modification time {} seconds {} the source's",
            (expected - found).abs(),
            if found < expected { "before" } else { "after" }
        ));
    }
    if let Some((expected, found)) =
        permissions.filter(|(expected, found)| expected & 0o7777 != found & 0o7777)
    {
        problems.push(format!(
            "permissions {:04o} instead of {:04o}",
            found & 0o7777,
            expected & 0o7777
        ));
    }
    problems
}

pub(super) fn log_metadata_problems(job: &JobRef<'_>, side: &str, problems: &[String]) {
    if problems.is_empty() {
        return;
    }
    job.shared.events.log(
        LogLevel::Warn,
        Some(&job.spec.session_id),
        format!(
            "{side} did not keep everything asked for {}: it has {}",
            job.spec.name,
            problems.join(" and ")
        ),
    );
}

async fn finalize_upload(context: &JobContext<'_>) -> AppResult<()> {
    let (fs, run, spec, settings) = (context.fs, context.run, context.spec, context.settings);
    let Some(plan) = run.plan.get() else {
        return Ok(());
    };
    let end = run.end().unwrap_or(0);
    let size = match run.closing_stat.get() {
        Some(stat) if stat.size == end => end,
        _ => fs.stat(&plan.target).await?.map_or(0, |stat| stat.size),
    };
    if size < end {
        return Err(context.restart(format!(
            "The server holds {} of the {} sent for {}",
            format_size(size),
            format_size(end),
            spec.name
        )));
    }
    if size > end {
        fs.truncate(&plan.target, end).await?;
    }
    let changed = || context.restart(format!("{} changed while it was being uploaded", spec.name));
    if local_source_changed(&spec.source, plan).await? {
        return Err(changed());
    }
    if settings.verify_checksums {
        let copies = Copies {
            remote: &plan.target,
            local: &spec.source,
            length: end,
        };
        check_contents(context, &copies).await?;
        // The source was read again for its checksum, and must still be the one sent.
        if local_source_changed(&spec.source, plan).await? {
            return Err(changed());
        }
    }

    let modified = settings
        .preserve_timestamps
        .then_some(plan.source_modified)
        .flatten();
    let permissions = if settings.preserve_permissions {
        plan.source_permissions
    } else {
        plan.rename_to.as_ref().and(plan.replaced_permissions)
    };
    if let (Some(replaced), Some(backup)) = (
        &plan.rename_to,
        spec.options
            .as_ref()
            .and_then(|options| options.backup.as_ref()),
    ) {
        keep_remote_backup(fs, replaced, &backup.remote_path(replaced)).await?;
    }
    let attributes = fs.set_attributes(&plan.target, modified, permissions);
    let finished = plan.rename_to.as_deref().unwrap_or(&plan.target);
    let read_back = async {
        match settings.check_metadata {
            true => fs.stat(finished).await,
            false => Ok(None),
        }
    };
    // Sent together: servers apply them in order, so this costs one round trip.
    let (attributes, replaced, stored) = match &plan.rename_to {
        Some(replaced) => {
            tokio::join!(attributes, fs.replace(&plan.target, replaced), read_back)
        }
        None => {
            let (attributes, stored) = tokio::join!(attributes, read_back);
            (attributes, Ok(()), stored)
        }
    };
    replaced?;
    match attributes {
        Ok(()) => {
            if let Ok(Some(stored)) = stored {
                let problems = metadata_problems(
                    Some((end, stored.size)),
                    modified.zip(stored.modified),
                    permissions.zip(stored.permissions),
                    0,
                );
                log_metadata_problems(&context.job(), "The server", &problems);
            }
        }
        // Some servers refuse attribute changes; the file itself is complete.
        Err(error) => context.shared.events.log(
            LogLevel::Warn,
            Some(&spec.session_id),
            format!(
                "Could not set the time or permissions of {}: {}",
                spec.target, error.message
            ),
        ),
    }
    Ok(())
}

/// Moves the local file a copy replaces to its backup path, creating folders on the way.
pub(crate) fn keep_local_backup(replaced: &Path, backup: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(replaced) {
        Ok(metadata) if !metadata.is_dir() => {}
        _ => return Ok(()),
    }
    if let Some(folder) = backup.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::rename(replaced, backup)
}

/// Moves the file on the server a copy replaces to its backup path.
pub(crate) async fn keep_remote_backup(
    fs: &RemoteFs,
    replaced: &str,
    backup: &str,
) -> AppResult<()> {
    match fs.lstat_entry(replaced).await? {
        Some(stat) if stat.kind != EntryKind::Dir => {}
        _ => return Ok(()),
    }
    if let Some(folder) = remote_path::parent(backup) {
        ensure_remote_folders(fs, &folder).await?;
    }
    fs.replace(replaced, backup).await
}

/// Creates `path` on the server along with the folders above it that are missing.
pub(crate) async fn ensure_remote_folders(fs: &RemoteFs, path: &str) -> AppResult<()> {
    let mut missing = Vec::new();
    let mut current = path.to_string();
    loop {
        if fs.stat(&current).await?.is_some() {
            break;
        }
        missing.push(current.clone());
        match remote_path::parent(&current) {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    for folder in missing.iter().rev() {
        fs.ensure_dir(folder).await?;
    }
    Ok(())
}

/// What a synchronization asks for once a file is in place: its permissions, owner and
/// group, and removing the source. The file itself is complete, so problems here are logged
/// rather than failing it.
pub(super) async fn finish_file(context: &JobContext<'_>) {
    let spec = context.spec;
    let Some(options) = spec.options.as_deref().filter(|options| options.finishes()) else {
        return;
    };
    let finished = match spec.direction {
        Direction::Download => finish_local_file(context, options).await,
        Direction::Upload | Direction::Relay => finish_remote_file(context, options).await,
    };
    if let Err(error) = finished {
        context.shared.events.log(
            LogLevel::Warn,
            Some(&spec.session_id),
            format!("{}: {}", spec.name, error.message),
        );
    }
}

async fn finish_remote_file(context: &JobContext<'_>, options: &JobOptions) -> AppResult<()> {
    let (fs, spec) = (context.fs, context.spec);
    if options.executability || !options.chmod.is_empty() {
        if let Some(current) = fs
            .stat(&spec.target)
            .await?
            .and_then(|stat| stat.permissions)
        {
            let source = tokio::fs::metadata(&spec.source)
                .await
                .ok()
                .and_then(|metadata| local_permissions(&metadata));
            let mode = finished_mode(
                current,
                source,
                options,
                context.settings.preserve_permissions,
            );
            if mode != current & 0o7777 {
                fs.set_permissions(&spec.target, mode).await?;
            }
        }
    }
    if options.owner.is_some() || options.group.is_some() {
        let current = fs.lstat_entry(&spec.target).await?;
        let uid = options.owner.or(current.and_then(|stat| stat.uid));
        let gid = options.group.or(current.and_then(|stat| stat.gid));
        if let (Some(uid), Some(gid)) = (uid, gid) {
            let unchanged =
                current.is_some_and(|stat| stat.uid == Some(uid) && stat.gid == Some(gid));
            if !unchanged {
                fs.set_owner(&spec.target, uid, gid).await?;
            }
        }
    }
    if options.remove_source {
        tokio::fs::remove_file(&spec.source)
            .await
            .map_err(|error| AppError::from(error).with_path(spec.source.clone()))?;
    }
    Ok(())
}

async fn finish_local_file(context: &JobContext<'_>, options: &JobOptions) -> AppResult<()> {
    let spec = context.spec;
    let changes_mode = options.executability || !options.chmod.is_empty();
    if changes_mode || options.owner.is_some() || options.group.is_some() {
        let source = if options.executability {
            context
                .fs
                .stat(&spec.source)
                .await?
                .and_then(|stat| stat.permissions)
        } else {
            None
        };
        let target = spec.target.clone();
        let options = options.clone();
        let copied = context.settings.preserve_permissions;
        tokio::task::spawn_blocking(move || finish_local(&target, source, &options, copied))
            .await?
            .map_err(|error| AppError::from(error).with_path(spec.target.clone()))?;
    }
    if options.remove_source {
        context.fs.remove_file(&spec.source).await?;
    }
    Ok(())
}

#[cfg(unix)]
fn finish_local(
    target: &str,
    source: Option<u32>,
    options: &JobOptions,
    permissions_copied: bool,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if options.executability || !options.chmod.is_empty() {
        let current = std::fs::metadata(target)?.permissions().mode() & 0o7777;
        let mode = finished_mode(current, source, options, permissions_copied);
        if mode != current {
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode))?;
        }
    }
    if options.owner.is_some() || options.group.is_some() {
        std::os::unix::fs::chown(target, options.owner, options.group)?;
    }
    Ok(())
}

/// Windows files have no Unix permissions or owners to set.
#[cfg(not(unix))]
fn finish_local(
    _target: &str,
    _source: Option<u32>,
    _options: &JobOptions,
    _permissions_copied: bool,
) -> std::io::Result<()> {
    Ok(())
}

/// Cuts an interrupted target back to its complete prefix, so a later resume by size is safe
/// even though workers wrote pieces out of order.
async fn trim_partial(fs: Option<&RemoteFs>, run: &JobRun, spec: &JobSpec) {
    let (Some(plan), Some(prefix)) = (run.plan.get(), run.complete_prefix()) else {
        return;
    };
    match spec.direction {
        Direction::Download => {
            let target = plan.target.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let file = std::fs::OpenOptions::new().write(true).open(&target)?;
                if file.metadata()?.len() > prefix {
                    file.set_len(prefix)?;
                }
                std::io::Result::Ok(())
            })
            .await;
        }
        Direction::Upload | Direction::Relay => {
            if let Some(fs) = fs {
                let _ = fs.truncate(&plan.target, prefix).await;
            }
        }
    }
}

pub(super) fn conflict(source: FileFacts, target: FileFacts) -> RunOutcome {
    RunOutcome::Conflict(ConflictInfo {
        source_size: source.size,
        source_modified: source.modified,
        target_size: target.size,
        target_modified: target.modified,
    })
}

pub(super) fn folder_in_the_way(spec: &JobSpec) -> AppError {
    AppError::new(
        ErrorKind::AlreadyExists,
        format!("A folder named {} is in the way", spec.name),
    )
    .with_path(spec.target.clone())
}

/// `None` when nothing is there; otherwise whether it is a folder, and its size and time.
pub(super) async fn local_facts(path: &str) -> AppResult<Option<(bool, FileFacts)>> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(Some((
            metadata.is_dir(),
            FileFacts {
                size: metadata.len(),
                modified: modified_seconds(&metadata),
            },
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::from(error).with_path(path)),
    }
}

pub(super) fn modified_seconds(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since_epoch| since_epoch.as_secs() as i64)
}

#[cfg(unix)]
pub(super) fn local_permissions(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
pub(super) fn local_permissions(_metadata: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
pub(super) fn set_local_permissions(
    file: &std::fs::File,
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match mode {
        Some(mode) => file.set_permissions(std::fs::Permissions::from_mode(mode)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
pub(super) fn set_local_permissions(
    _file: &std::fs::File,
    _mode: Option<u32>,
) -> std::io::Result<()> {
    Ok(())
}

pub(super) async fn free_local_name(target: &str) -> AppResult<(String, String)> {
    let path = Path::new(target);
    let parent = path.parent().unwrap_or(Path::new(""));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    for number in 1..=MAX_RENAME_ATTEMPTS {
        let candidate_name = numbered_name(&name, number);
        let candidate = parent.join(&candidate_name);
        if !tokio::fs::try_exists(&candidate).await? {
            return Ok((candidate.to_string_lossy().into_owned(), candidate_name));
        }
    }
    Err(no_free_name(target))
}

pub(super) async fn free_remote_name(
    fs: &dyn RemoteFileSystem,
    target: &str,
) -> AppResult<(String, String)> {
    let parent = remote_path::parent(target).unwrap_or_else(|| "/".into());
    let name = remote_path::file_name(target);
    for number in 1..=MAX_RENAME_ATTEMPTS {
        let candidate_name = numbered_name(name, number);
        let candidate = remote_path::join(&parent, &candidate_name);
        if fs.stat(&candidate).await?.is_none() {
            return Ok((candidate, candidate_name));
        }
    }
    Err(no_free_name(target))
}

fn no_free_name(target: &str) -> AppError {
    AppError::new(
        ErrorKind::AlreadyExists,
        format!("No free name next to {target}"),
    )
    .with_path(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_files_sit_hidden_beside_their_targets() {
        assert_eq!(
            remote_partial("/srv/data/report.pdf").as_deref(),
            Some("/srv/data/.report.pdf.poros-part")
        );
        assert_eq!(
            remote_partial("/report.pdf").as_deref(),
            Some("/.report.pdf.poros-part")
        );
        let local = local_partial("/home/me/report.pdf").unwrap();
        assert_eq!(
            Path::new(&local),
            Path::new("/home/me/.report.pdf.poros-part")
        );
        // Too long a name would be refused, so such files are written in place.
        assert!(partial_name(&"x".repeat(MAX_NAME_BYTES)).is_none());
    }

    #[test]
    fn resuming_compares_the_bytes_just_before_the_resume_point() {
        let near_start = check_window(1000);
        assert_eq!((near_start.start, near_start.len), (0, 1000));
        let further = check_window(RESUME_CHECK_BYTES * 3);
        assert_eq!(
            (further.start, u64::from(further.len)),
            (RESUME_CHECK_BYTES * 2, RESUME_CHECK_BYTES)
        );
    }
}
