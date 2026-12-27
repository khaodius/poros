//! `connect` is self-contained (profile in, authenticated handle out) so transfer workers
//! can open extra connections with the same profile, including its proxy and jump hosts.

mod auth;
pub mod exec;
pub mod keys;
pub mod known_hosts;
pub mod proxy;
pub mod sudo;

use std::borrow::Cow;
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::PublicKeyOrCertificate;
use russh::Channel;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpSocket, TcpStream};

use crate::cloud::s3::S3Options;
use crate::error::{AppError, AppResult, ErrorKind, HostKeyInfo};
use crate::events::{Events, LogLevel};
use crate::protocol::Protocol;
use crate::settings::{MAX_SOCKET_BUFFER_KIB, MIN_SOCKET_BUFFER_KIB};
use known_hosts::{fingerprint, HostKeyStatus, KnownHosts};
use proxy::{Destination, Proxy};

pub const DEFAULT_TIMEOUT_SECS: u64 = 20;
pub const DEFAULT_KEEPALIVE_SECS: u64 = 30;
/// Larger than russh's 2 MiB default so a single download channel is not window-bound on
/// high-latency links.
const CHANNEL_WINDOW_BYTES: u32 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AuthMethod {
    Password {
        password: String,
    },
    #[serde(rename_all = "camelCase")]
    PublicKey {
        key_path: String,
        passphrase: Option<String>,
    },
    Agent,
    /// A Google, Microsoft or Box account signed in through the browser. The frontend names a
    /// fresh sign-in by `grant_id`; the refresh token itself stays in the backend.
    #[serde(rename = "oauth", rename_all = "camelCase")]
    OAuth {
        #[serde(default)]
        grant_id: Option<String>,
        #[serde(skip)]
        refresh_token: String,
        /// The app registration to sign in as, filled from Settings before connecting.
        #[serde(skip)]
        client: Option<crate::cloud::OAuthClient>,
    },
}

/// What to connect to and how. Despite living with the SSH code, it describes a connection
/// of any protocol; fields that do not apply to a protocol are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectProfile {
    #[serde(default)]
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    #[serde(default)]
    pub initial_path: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub keepalive_secs: Option<u64>,
    #[serde(default)]
    pub compression: bool,
    /// Fixed TCP receive buffer (SO_RCVBUF); `None` leaves it to the system's auto-tuning.
    #[serde(default)]
    pub receive_buffer_kib: Option<u32>,
    /// Fixed TCP send buffer (SO_SNDBUF); `None` leaves it to the system's auto-tuning.
    #[serde(default)]
    pub send_buffer_kib: Option<u32>,
    /// Fills an empty password or passphrase from the system keychain.
    #[serde(default)]
    pub saved_connection_id: Option<String>,
    /// FTP data connections come from the server to Poros (active mode) instead of the other
    /// way round (passive mode).
    #[serde(default)]
    pub ftp_active: bool,
    /// Connects without the proxy from the connection settings.
    #[serde(default)]
    pub bypass_proxy: bool,
    /// A saved connection to tunnel through, as with OpenSSH's ProxyJump.
    #[serde(default)]
    pub jump_connection_id: Option<String>,
    /// The rsync program on the server, when it is not `rsync` on the server's PATH.
    #[serde(default)]
    pub rsync_path: Option<String>,
    #[serde(default)]
    pub s3: S3Options,
    /// How to reach the server. The backend works it out from the settings and the saved
    /// connections, so secrets never pass through the frontend.
    #[serde(skip)]
    pub route: Route,
}

#[derive(Debug, Clone, Default)]
pub struct Route {
    /// Used for the first connection this computer makes: to the outermost jump host, or to
    /// the server when there is none.
    pub proxy: Option<Proxy>,
    /// Servers to tunnel through, outermost first.
    pub jump_hosts: Vec<ConnectProfile>,
}

impl ConnectProfile {
    /// The password or passphrase is missing, so a saved one may fill it.
    pub fn lacks_secret(&self) -> bool {
        match &self.auth {
            AuthMethod::Password { password } => password.is_empty(),
            AuthMethod::PublicKey { passphrase, .. } => {
                passphrase.as_deref().unwrap_or("").is_empty()
            }
            AuthMethod::Agent => false,
            AuthMethod::OAuth { refresh_token, .. } => refresh_token.is_empty(),
        }
    }

    pub fn set_secret(&mut self, secret: String) {
        match &mut self.auth {
            AuthMethod::Password { password } => *password = secret,
            AuthMethod::PublicKey { passphrase, .. } => *passphrase = Some(secret),
            AuthMethod::Agent => {}
            AuthMethod::OAuth { refresh_token, .. } => *refresh_token = secret,
        }
    }

    /// FTP servers take `anonymous` when no username is given.
    pub fn login_name(&self) -> &str {
        match self.username.trim() {
            "" if self.protocol.is_ftp() => "anonymous",
            username => username,
        }
    }

    /// The host and port the server's host key or certificate is checked under, which a
    /// question about it names. WebDAV and S3 take them from the address typed as the host.
    pub fn server_address(&self) -> (String, u16) {
        crate::cloud::server_address(self)
            .unwrap_or_else(|| (self.host.trim().to_string(), self.port))
    }

    /// Whether Poros itself checks the server's host key or certificate, so that an approval or
    /// a pin can name it. Other servers show none, or only the system checks their certificate.
    pub fn checks_server_key(&self) -> bool {
        match self.protocol {
            Protocol::Sftp | Protocol::Ftps | Protocol::FtpsImplicit => true,
            // An address that does not parse fails on connecting, with its own message.
            Protocol::WebDav | Protocol::WebDavs | Protocol::S3 => {
                crate::cloud::checks_certificate(self).unwrap_or(true)
            }
            _ => false,
        }
    }

    /// The kind of server, as a message names it: the protocol, and plain HTTP where WebDAV or S3
    /// go without TLS.
    pub fn kind_of_server(&self) -> String {
        let name = self.protocol.display_name();
        match self.protocol {
            Protocol::WebDav | Protocol::WebDavs | Protocol::S3
                if crate::cloud::checks_certificate(self) == Some(false) =>
            {
                format!("{name} over plain HTTP")
            }
            _ => name.to_string(),
        }
    }

    pub fn label(&self) -> String {
        if self.protocol.service_host().is_some() {
            return format!("{} ({})", self.protocol.display_name(), self.username);
        }
        let scheme = match self.protocol {
            Protocol::Sftp => "",
            Protocol::Ftp => "ftp://",
            Protocol::WebDav => "dav://",
            Protocol::WebDavs => "davs://",
            Protocol::S3 => {
                // The access key ID says nothing to a reader.
                return format!("S3 ({})", crate::cloud::s3::endpoint_label(self));
            }
            _ => "ftps://",
        };
        if self.protocol.is_webdav() && self.username.trim().is_empty() {
            return format!("{scheme}{}", self.host);
        }
        if self.port == self.protocol.default_port() {
            format!("{scheme}{}@{}", self.login_name(), self.host)
        } else {
            format!("{scheme}{}@{}:{}", self.login_name(), self.host, self.port)
        }
    }

    pub fn validate(&self) -> AppResult<()> {
        match self.protocol {
            Protocol::Cryptomator => return Err(crate::cryptomator::not_a_connection()),
            Protocol::BackblazeB2 if self.username.trim().is_empty() => {
                return Err(AppError::invalid("Application key ID is required"))
            }
            Protocol::S3 if self.username.trim().is_empty() => {
                return Err(AppError::invalid("Access key ID is required"))
            }
            // S3 falls back to Amazon's endpoint.
            Protocol::S3 => {}
            protocol if protocol.service_host().is_some() => return Ok(()),
            _ if self.host.trim().is_empty() => return Err(AppError::invalid("Host is required")),
            _ => {}
        }
        if self.protocol == Protocol::Sftp && self.username.trim().is_empty() {
            return Err(AppError::invalid("Username is required"));
        }
        if self.port == 0 {
            return Err(AppError::invalid("Port must be between 1 and 65535"));
        }
        Ok(())
    }
}

/// The answer to one question about a server's host key or certificate.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKeyApproval {
    /// The server the question named. The answer holds for that server alone: a jump host and
    /// the server behind it are asked about one at a time, and may show the same key.
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    /// Save to the app's known_hosts. `false` trusts the key for this connection only.
    pub remember: bool,
}

impl HostKeyApproval {
    /// The answer that accepts the key a question showed, for the server it named.
    pub fn of(offered: &HostKeyInfo, remember: bool) -> Self {
        Self {
            host: offered.host.clone(),
            port: offered.port,
            fingerprint: offered.fingerprint.clone(),
            remember,
        }
    }

    /// Accepts, for this connection only, the key the server of `profile` showed before: how a
    /// session's further connections get past a key that was trusted for the session alone.
    pub fn for_server(profile: &ConnectProfile, fingerprint: &str) -> Self {
        let (host, port) = profile.server_address();
        Self {
            host,
            port,
            fingerprint: fingerprint.to_string(),
            remember: false,
        }
    }

    /// Whether this is an answer about the server at `host` and `port`.
    pub fn names(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.trim().eq_ignore_ascii_case(host.trim())
    }

    /// Whether this answers the question about the key with `fingerprint` that the server at
    /// `host` and `port` shows.
    pub fn accepts(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        self.names(host, port) && self.fingerprint == fingerprint
    }
}

/// An SSH connection. One closed with [`disconnect`] or let go of is not reported as lost.
pub struct SshHandle {
    handle: Arc<Handle<ClientHandler>>,
    /// Shared with the connection's handler, which reports how the connection ended.
    closing: Arc<AtomicBool>,
    /// Why the connection ended, as the handler heard it, when it was not closed on purpose.
    ended: Arc<Mutex<Option<String>>>,
}

impl SshHandle {
    /// Why the connection ended, once it has and the reason is known: what the server said
    /// when it closed it, or what broke it.
    pub fn end_reason(&self) -> Option<String> {
        self.ended.lock().unwrap().clone()
    }

    /// Opens sessions on this connection for as long as it is open, without keeping it open.
    pub fn opener(&self) -> ChannelOpener {
        ChannelOpener(Arc::downgrade(&self.handle))
    }
}

/// Opens session channels on a connection held elsewhere, once that connection is wanted.
#[derive(Clone)]
pub struct ChannelOpener(Weak<Handle<ClientHandler>>);

impl ChannelOpener {
    pub async fn open(&self) -> AppResult<Channel<Msg>> {
        let handle = self.0.upgrade().ok_or_else(|| {
            AppError::new(ErrorKind::Disconnected, crate::error::CONNECTION_CLOSED)
        })?;
        Ok(handle.channel_open_session().await?)
    }
}

impl Deref for SshHandle {
    type Target = Handle<ClientHandler>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl DerefMut for SshHandle {
    /// Only signing in needs the handle mutably, and it does so before anything opens channels
    /// through an [`opener`](SshHandle::opener).
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::get_mut(&mut self.handle).expect("the connection is shared only once signed in")
    }
}

impl Drop for SshHandle {
    fn drop(&mut self) {
        // The connection ends with its handle, and that is no loss either.
        self.closing.store(true, Ordering::SeqCst);
    }
}

pub struct Connection {
    pub handle: SshHandle,
    /// The key the server proved it holds. Extra connections pin it, so a host key that was
    /// trusted for this session only is still accepted by transfer workers.
    pub host_key_fingerprint: String,
}

/// Whether a connection is the one asked for or a jump host on the way to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hop {
    Server,
    JumpHost,
}

pub struct ClientHandler {
    host: String,
    port: u16,
    hop: Hop,
    session_id: String,
    known_hosts: KnownHosts,
    approval: Option<HostKeyApproval>,
    /// Read by `connect` after a failed handshake to report why the key was rejected.
    rejection: Arc<Mutex<Option<AppError>>>,
    accepted_fingerprint: Arc<Mutex<Option<String>>>,
    events: Events,
    /// The jump host this connection runs through, kept open for as long as it is needed.
    _tunnel: Option<SshHandle>,
    /// Set when the connection is closed on purpose, so its end is not reported as a loss.
    closing: Arc<AtomicBool>,
    /// Why the connection ended, for whoever holds its handle.
    ended: Arc<Mutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_key.public_key();
        let info = HostKeyInfo {
            host: self.host.clone(),
            port: self.port,
            algorithm: key.algorithm().as_str().to_string(),
            fingerprint: fingerprint(&key),
            certificate_problem: None,
            differs_from_pin: false,
        };
        let status = self.known_hosts.check(&self.host, self.port, &key);
        if status == HostKeyStatus::Revoked {
            // Not a question for the user: no approval lets a revoked key in.
            *self.rejection.lock().unwrap() = Some(AppError::new(
                ErrorKind::HostKeyChanged,
                format!(
                    "The host key for {}:{} is revoked in known_hosts ({} {}), so Poros will not connect. Ask the server's administrator for its new key.",
                    info.host, info.port, info.algorithm, info.fingerprint
                ),
            ));
            return Ok(false);
        }
        let pinned = self.known_hosts.pinned(&self.host, self.port);
        if pinned.is_some_and(|pinned| pinned != info.fingerprint) {
            // The only key to accept this server with was given, which outweighs known_hosts
            // and any approval.
            let kind = match status {
                HostKeyStatus::Unknown => ErrorKind::HostKeyUnknown,
                _ => ErrorKind::HostKeyChanged,
            };
            let message = format!(
                "The host key for {}:{} is not the one given to connect with ({} {}).",
                info.host, info.port, info.algorithm, info.fingerprint
            );
            let info = HostKeyInfo {
                differs_from_pin: true,
                ..info
            };
            *self.rejection.lock().unwrap() = Some(AppError {
                message,
                ..AppError::host_key(kind, info)
            });
            return Ok(false);
        }
        if status == HostKeyStatus::Trusted {
            self.log(
                LogLevel::Info,
                format!(
                    "Host key verified ({} {})",
                    info.algorithm, info.fingerprint
                ),
            );
            *self.accepted_fingerprint.lock().unwrap() = Some(info.fingerprint);
            return Ok(true);
        }

        if let Some(approval) = &self.approval {
            if approval.accepts(&self.host, self.port, &info.fingerprint) {
                if approval.remember {
                    if let Err(error) = self.known_hosts.trust(&self.host, self.port, &key) {
                        self.log(LogLevel::Warn, format!("Could not save host key: {error}"));
                    }
                } else if self.hop == Hop::JumpHost {
                    // Transfer connections and the next attempt, which may stop to ask about
                    // the server behind it, have to get through this jump host again.
                    self.known_hosts
                        .trust_until_exit(&self.host, self.port, &key);
                }
                self.log(
                    LogLevel::Info,
                    format!(
                        "Host key accepted by user ({} {})",
                        info.algorithm, info.fingerprint
                    ),
                );
                *self.accepted_fingerprint.lock().unwrap() = Some(info.fingerprint);
                return Ok(true);
            }
        }

        let kind = match status {
            HostKeyStatus::Changed => ErrorKind::HostKeyChanged,
            _ => ErrorKind::HostKeyUnknown,
        };
        *self.rejection.lock().unwrap() = Some(AppError::host_key(kind, info));
        Ok(false)
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let banner = banner.trim_end();
        if !banner.is_empty() {
            self.log(LogLevel::Server, banner.to_string());
        }
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        if self.hop == Hop::JumpHost {
            // The connection through it ends too and reports that itself.
            self.log(
                LogLevel::Info,
                format!("Jump host {}:{} closed", self.host, self.port),
            );
            return Ok(());
        }
        if let Some(text) = self.loss(&reason) {
            *self.ended.lock().unwrap() = Some(text.clone());
            self.log(LogLevel::Warn, text.clone());
            self.events.session_closed(&self.session_id, text);
        }
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(error) => Err(error),
        }
    }
}

impl ClientHandler {
    fn log(&self, level: LogLevel, message: String) {
        self.events.log(level, Some(&self.session_id), message);
    }

    /// What the user is told about a connection that ended. Nothing when it was closed here:
    /// whatever closed it says so, as `SessionManager::disconnect` does.
    fn loss(&self, reason: &client::DisconnectReason<russh::Error>) -> Option<String> {
        if self.closing.load(Ordering::SeqCst) {
            return None;
        }
        Some(match reason {
            client::DisconnectReason::ReceivedDisconnect(info) => {
                format!("Server closed the connection: {}", info.message)
            }
            client::DisconnectReason::Error(error) => format!("Connection lost: {error}"),
        })
    }
}

/// Anything an SSH connection can run over: a TCP socket, or a channel through a jump host.
trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}

pub async fn connect(
    session_id: &str,
    profile: &ConnectProfile,
    known_hosts: &KnownHosts,
    approval: Option<HostKeyApproval>,
    events: &Events,
) -> AppResult<Connection> {
    profile.validate()?;
    let attempt = Attempt {
        session_id,
        profile,
        known_hosts,
        approval,
        events,
    };
    let mut tunnel: Option<(SshHandle, String)> = None;
    for jump_host in &profile.route.jump_hosts {
        jump_host.validate()?;
        let transport = attempt
            .open_transport(jump_host, tunnel.as_ref())
            .await
            .map_err(|error| on_jump_host(jump_host, error))?;
        let previous = tunnel.take().map(|(handle, _)| handle);
        let (handle, _) = attempt
            .establish(Hop::JumpHost, jump_host, transport, previous)
            .await
            .map_err(|error| on_jump_host(jump_host, error))?;
        tunnel = Some((handle, jump_host.label()));
    }

    let transport = attempt.open_transport(profile, tunnel.as_ref()).await?;
    let previous = tunnel.map(|(handle, _)| handle);
    let (handle, host_key_fingerprint) = attempt
        .establish(Hop::Server, profile, transport, previous)
        .await?;
    Ok(Connection {
        handle,
        host_key_fingerprint,
    })
}

/// Says which jump host an error came from; host key questions already name it.
fn on_jump_host(jump_host: &ConnectProfile, mut error: AppError) -> AppError {
    if error.host_key.is_none() {
        error.message = format!("Jump host {}: {}", jump_host.label(), error.message);
    }
    error
}

fn client_config(profile: &ConnectProfile) -> client::Config {
    let keepalive = profile.keepalive_secs.unwrap_or(DEFAULT_KEEPALIVE_SECS);
    let mut preferred = russh::Preferred::default();
    if profile.compression {
        preferred.compression = Cow::Borrowed(&[
            russh::compression::ZLIB_LEGACY,
            russh::compression::ZLIB,
            russh::compression::NONE,
        ]);
    }
    client::Config {
        client_id: russh::SshId::Standard(
            concat!("SSH-2.0-Poros_", env!("CARGO_PKG_VERSION")).into(),
        ),
        keepalive_interval: (keepalive > 0).then(|| Duration::from_secs(keepalive)),
        keepalive_max: 3,
        nodelay: true,
        window_size: CHANNEL_WINDOW_BYTES,
        preferred,
        ..Default::default()
    }
}

fn timeout_of(profile: &ConnectProfile) -> Duration {
    Duration::from_secs(profile.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS))
}

/// One connection attempt along a route: what every hop of it shares.
struct Attempt<'a> {
    session_id: &'a str,
    /// The server asked for; its timeouts, buffers and route apply to every hop.
    profile: &'a ConnectProfile,
    known_hosts: &'a KnownHosts,
    approval: Option<HostKeyApproval>,
    events: &'a Events,
}

impl Attempt<'_> {
    /// The byte stream to `hop`: a channel through the previous jump host, or a TCP connection,
    /// through the proxy when there is one.
    async fn open_transport(
        &self,
        hop: &ConnectProfile,
        tunnel: Option<&(SshHandle, String)>,
    ) -> AppResult<Box<dyn Transport>> {
        let profile = self.profile;
        let host = hop.host.trim();
        let log = |message: String| {
            self.events
                .log(LogLevel::Info, Some(self.session_id), message)
        };
        let timed_out = || {
            AppError::new(
                ErrorKind::Timeout,
                format!(
                    "Timed out after {}s connecting to {host}",
                    timeout_of(profile).as_secs()
                ),
            )
        };

        if let Some((jump_handle, jump_label)) = tunnel {
            log(format!(
                "Connecting to {host}:{} through {jump_label}",
                hop.port
            ));
            let opening =
                jump_handle.channel_open_direct_tcpip(host, u32::from(hop.port), "127.0.0.1", 0);
            let channel = tokio::time::timeout(timeout_of(profile), opening)
                .await
                .map_err(|_| timed_out())?
                .map_err(|error| match error {
                    russh::Error::ChannelOpenFailure(reason) => AppError::new(
                        ErrorKind::Connection,
                        format!(
                            "{jump_label} could not reach {host}:{} ({reason:?})",
                            hop.port
                        ),
                    ),
                    other => other.into(),
                })?;
            return Ok(Box::new(channel.into_stream()));
        }

        match &profile.route.proxy {
            Some(proxy) => {
                log(format!(
                    "Connecting to {host}:{} through the {}",
                    hop.port,
                    proxy.label()
                ));
                let connecting = async {
                    let mut socket = open_socket_to(&proxy.host, proxy.port, profile)
                        .await
                        .map_err(|error| {
                            AppError::new(
                                ErrorKind::Connection,
                                format!("Could not connect to the {}: {error}", proxy.label()),
                            )
                        })?;
                    let destination = Destination::resolve(proxy, host, hop.port).await?;
                    proxy::handshake(&mut socket, proxy, &destination, hop.port).await?;
                    AppResult::Ok(socket)
                };
                let socket = tokio::time::timeout(timeout_of(profile), connecting)
                    .await
                    .map_err(|_| timed_out())??;
                Ok(Box::new(socket))
            }
            None => {
                log(format!("Connecting to {host}:{}", hop.port));
                let socket = tokio::time::timeout(
                    timeout_of(profile),
                    open_socket_to(host, hop.port, profile),
                )
                .await
                .map_err(|_| timed_out())?
                .map_err(|error| {
                    AppError::new(
                        ErrorKind::Connection,
                        format!("Could not connect to {host}:{}: {error}", hop.port),
                    )
                })?;
                Ok(Box::new(socket))
            }
        }
    }

    /// Runs the SSH handshake and authentication for one hop over `transport`.
    async fn establish(
        &self,
        hop: Hop,
        hop_profile: &ConnectProfile,
        transport: Box<dyn Transport>,
        tunnel: Option<SshHandle>,
    ) -> AppResult<(SshHandle, String)> {
        let (session_id, events) = (self.session_id, self.events);
        let timeout = timeout_of(self.profile);
        let rejection = Arc::new(Mutex::new(None));
        let accepted_fingerprint = Arc::new(Mutex::new(None));
        let closing = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Mutex::new(None));
        let host = hop_profile.host.trim().to_string();
        let mut config = client_config(self.profile);
        config.preferred.key = Cow::Owned(self.known_hosts.preferred_algorithms(
            &host,
            hop_profile.port,
            &config.preferred.key,
        ));
        let handler = ClientHandler {
            host,
            port: hop_profile.port,
            hop,
            session_id: session_id.to_string(),
            known_hosts: self.known_hosts.clone(),
            approval: self.approval.clone(),
            rejection: rejection.clone(),
            accepted_fingerprint: accepted_fingerprint.clone(),
            events: events.clone(),
            _tunnel: tunnel,
            closing: closing.clone(),
            ended: ended.clone(),
        };

        let handshake = client::connect_stream(Arc::new(config), transport, handler);
        let mut handle = match tokio::time::timeout(timeout, handshake).await {
            Err(_) => {
                return Err(AppError::new(
                    ErrorKind::Timeout,
                    format!(
                        "Timed out after {}s connecting to {}",
                        timeout.as_secs(),
                        hop_profile.host.trim()
                    ),
                ))
            }
            Ok(Err(error)) => {
                if let Some(rejected) = rejection.lock().unwrap().take() {
                    return Err(rejected);
                }
                return Err(connection_error(error, hop_profile));
            }
            Ok(Ok(handle)) => SshHandle {
                handle: Arc::new(handle),
                closing,
                ended,
            },
        };

        events.log(
            LogLevel::Info,
            Some(session_id),
            format!("Authenticating as {}", hop_profile.username),
        );
        let authenticating = auth::authenticate(&mut handle, hop_profile, events, session_id);
        match tokio::time::timeout(timeout, authenticating).await {
            Err(_) => Err(AppError::new(
                ErrorKind::Timeout,
                "Timed out during authentication",
            )),
            Ok(result) => result,
        }?;
        events.log(
            LogLevel::Info,
            Some(session_id),
            match hop {
                Hop::Server => "Authenticated".to_string(),
                Hop::JumpHost => format!("Authenticated on jump host {}", hop_profile.label()),
            },
        );
        let host_key_fingerprint = accepted_fingerprint
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default();
        Ok((handle, host_key_fingerprint))
    }
}

/// Connects to the first address that answers.
pub(crate) async fn open_socket(profile: &ConnectProfile) -> std::io::Result<TcpStream> {
    open_socket_to(&profile.host, profile.port, profile).await
}

/// Connects to the first address of `host` that answers, with `profile`'s buffer sizes.
async fn open_socket_to(
    host: &str,
    port: u16,
    profile: &ConnectProfile,
) -> std::io::Result<TcpStream> {
    let mut last_error = None;
    for address in tokio::net::lookup_host((host.trim(), port)).await? {
        match connect_socket(address, profile).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "the host name has no address")
    }))
}

/// Buffer sizes are set before connecting so the TCP window scale the handshake negotiates
/// can use them.
pub(crate) async fn connect_socket(
    address: SocketAddr,
    profile: &ConnectProfile,
) -> std::io::Result<TcpStream> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    if let Some(kib) = profile.receive_buffer_kib {
        socket.set_recv_buffer_size(socket_buffer_bytes(kib))?;
    }
    if let Some(kib) = profile.send_buffer_kib {
        socket.set_send_buffer_size(socket_buffer_bytes(kib))?;
    }
    let stream = socket.connect(address).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

fn socket_buffer_bytes(kib: u32) -> u32 {
    kib.clamp(MIN_SOCKET_BUFFER_KIB, MAX_SOCKET_BUFFER_KIB) * 1024
}

fn connection_error(e: russh::Error, profile: &ConnectProfile) -> AppError {
    match e {
        russh::Error::IO(io) => AppError::new(
            ErrorKind::Connection,
            format!(
                "Could not connect to {}:{}: {io}",
                profile.host, profile.port
            ),
        ),
        other => other.into(),
    }
}

pub async fn disconnect(handle: &SshHandle) {
    // Before the message goes, so the end it brings is not taken for a loss.
    handle.closing.store(true, Ordering::SeqCst);
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
}

#[cfg(test)]
mod tests {
    use russh::client::Handler as _;

    use super::*;

    const SERVER_KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

    struct Checked {
        accepted: bool,
        rejection: Option<AppError>,
        recorded: String,
    }

    /// Shows `SERVER_KEY` to the handler of the hop at `host`, port 22, with nothing on record.
    async fn show_key(hop: Hop, host: &str, approval: Option<HostKeyApproval>) -> Checked {
        show_key_with(hop, host, approval, "", |_| {}).await
    }

    /// `show_key` with `system_lines` in the system known_hosts file, and `prepare` run on the
    /// known hosts first.
    async fn show_key_with(
        hop: Hop,
        host: &str,
        approval: Option<HostKeyApproval>,
        system_lines: &str,
        prepare: impl FnOnce(&KnownHosts),
    ) -> Checked {
        let temp_dir = tempfile::tempdir().unwrap();
        let app_file = temp_dir.path().join("known_hosts");
        let system_file = temp_dir.path().join("system_known_hosts");
        std::fs::write(&system_file, system_lines).unwrap();
        let known_hosts = KnownHosts::new(app_file.clone(), vec![system_file]);
        prepare(&known_hosts);
        let rejection = Arc::new(Mutex::new(None));
        let mut handler = ClientHandler {
            host: host.to_string(),
            port: 22,
            hop,
            session_id: "test".to_string(),
            known_hosts,
            approval,
            rejection: rejection.clone(),
            accepted_fingerprint: Arc::default(),
            events: Events::default(),
            _tunnel: None,
            closing: Arc::default(),
            ended: Arc::default(),
        };
        let key = russh::keys::parse_public_key_base64(SERVER_KEY).unwrap();
        let accepted = handler
            .check_server_key(&PublicKeyOrCertificate::from(key))
            .await
            .unwrap();
        let rejection = rejection.lock().unwrap().take();
        Checked {
            accepted,
            rejection,
            recorded: std::fs::read_to_string(app_file).unwrap_or_default(),
        }
    }

    fn approval_for(host: &str, remember: bool) -> HostKeyApproval {
        let key = russh::keys::parse_public_key_base64(SERVER_KEY).unwrap();
        HostKeyApproval {
            host: host.to_string(),
            port: 22,
            fingerprint: fingerprint(&key),
            remember,
        }
    }

    #[tokio::test]
    async fn an_approval_for_a_jump_host_does_not_cover_the_server_behind_it() {
        // The jump host answers for the server too, with the key the user just approved.
        let asked = show_key(Hop::Server, "target", Some(approval_for("bastion", true))).await;
        assert!(!asked.accepted);
        let rejection = asked.rejection.expect("the server is asked about");
        assert_eq!(rejection.kind, ErrorKind::HostKeyUnknown);
        let offered = rejection.host_key.unwrap();
        assert_eq!((offered.host.as_str(), offered.port), ("target", 22));
        assert_eq!(asked.recorded, "", "nothing is remembered for the server");

        // Nor does an approval for the server let a jump host in.
        let asked = show_key(Hop::JumpHost, "bastion", Some(approval_for("target", true))).await;
        assert!(!asked.accepted);
        assert_eq!(asked.recorded, "");
    }

    #[tokio::test]
    async fn an_approval_covers_the_server_it_names() {
        let once = show_key(Hop::Server, "target", Some(approval_for("target", false))).await;
        assert!(once.accepted);
        assert_eq!(once.recorded, "");

        let remembered = show_key(Hop::Server, "Target", Some(approval_for("target", true))).await;
        assert!(remembered.accepted);
        assert!(
            remembered.recorded.starts_with("target ssh-ed25519 "),
            "{}",
            remembered.recorded
        );

        let other_port = HostKeyApproval {
            port: 2222,
            ..approval_for("target", true)
        };
        assert!(
            !show_key(Hop::Server, "target", Some(other_port))
                .await
                .accepted
        );
    }

    #[tokio::test]
    async fn no_approval_lets_a_revoked_key_in() {
        let revoked = format!("@revoked * ssh-ed25519 {SERVER_KEY}\n");
        for hop in [Hop::Server, Hop::JumpHost] {
            let approval = Some(approval_for("target", true));
            let asked = show_key_with(hop, "target", approval, &revoked, |_| {}).await;
            assert!(!asked.accepted);
            assert_eq!(asked.recorded, "", "a revoked key is never saved");
            let rejection = asked.rejection.expect("the refusal says why");
            assert_eq!(rejection.kind, ErrorKind::HostKeyChanged);
            assert!(
                rejection.message.contains("revoked"),
                "{}",
                rejection.message
            );
            // Nothing to approve: the page does not ask about it.
            assert!(rejection.host_key.is_none());
        }
    }

    #[tokio::test]
    async fn a_pinned_key_outweighs_known_hosts_and_approvals() {
        let on_record = format!("target ssh-ed25519 {SERVER_KEY}\n");
        let pin_another = |known_hosts: &KnownHosts| known_hosts.pin("target", 22, "SHA256:not-it");

        let asked = show_key_with(Hop::Server, "target", None, &on_record, pin_another).await;
        assert!(!asked.accepted, "on record, but not the pinned key");
        assert_eq!(asked.rejection.unwrap().kind, ErrorKind::HostKeyChanged);

        let approval = Some(approval_for("target", true));
        let asked = show_key_with(Hop::Server, "target", approval, "", pin_another).await;
        assert!(!asked.accepted, "approved, but not the pinned key");
        let rejection = asked.rejection.unwrap();
        assert_eq!(rejection.kind, ErrorKind::HostKeyUnknown);
        assert!(rejection.host_key.is_some());
        assert_eq!(asked.recorded, "");

        // The pin is the server's: a jump host on the way is asked about as before.
        let approval = Some(approval_for("bastion", false));
        let asked = show_key_with(Hop::JumpHost, "bastion", approval, "", pin_another).await;
        assert!(asked.accepted);

        let key = russh::keys::parse_public_key_base64(SERVER_KEY).unwrap();
        let pin_this = |known_hosts: &KnownHosts| known_hosts.pin("target", 22, &fingerprint(&key));
        let asked = show_key_with(Hop::Server, "target", None, &on_record, pin_this).await;
        assert!(asked.accepted);
        let asked = show_key_with(Hop::Server, "target", None, "", pin_this).await;
        assert!(!asked.accepted, "a pin alone is no approval");
        assert_eq!(asked.rejection.unwrap().kind, ErrorKind::HostKeyUnknown);
    }

    #[test]
    fn only_servers_whose_key_poros_checks_can_be_held_to_one() {
        let checks = |protocol: &str, host: &str| -> (bool, String) {
            let profile: ConnectProfile = serde_json::from_value(serde_json::json!({
                "protocol": protocol,
                "host": host,
                "port": 0,
                "username": "poros",
                "auth": { "type": "password", "password": "" },
            }))
            .unwrap();
            (profile.checks_server_key(), profile.kind_of_server())
        };
        assert!(checks("sftp", "files.example.com").0);
        assert!(checks("ftps", "files.example.com").0);
        assert!(checks("ftpsImplicit", "files.example.com").0);
        assert!(checks("webDavs", "dav.example.com").0);
        assert!(checks("webDav", "https://dav.example.com").0);
        assert!(checks("s3", "").0, "Amazon S3 goes over TLS");
        assert_eq!(checks("ftp", "files.example.com"), (false, "FTP".into()));
        assert_eq!(
            checks("webDav", "dav.example.com"),
            (false, "WebDAV over plain HTTP".into())
        );
        assert_eq!(
            checks("s3", "http://127.0.0.1:9000"),
            (false, "S3 over plain HTTP".into())
        );
        for service in ["backblazeB2", "googleDrive", "oneDrive", "box"] {
            assert!(!checks(service, "").0, "{service}");
        }
    }

    #[test]
    fn a_session_approves_its_key_for_its_own_server_only() {
        let profile = |protocol: &str, host: &str, port: u16| -> ConnectProfile {
            serde_json::from_value(serde_json::json!({
                "protocol": protocol,
                "host": host,
                "port": port,
                "username": "poros",
                "auth": { "type": "password", "password": "" },
            }))
            .unwrap()
        };
        let address = |profile: &ConnectProfile| {
            let approval = HostKeyApproval::for_server(profile, "SHA256:key");
            assert!(!approval.remember);
            assert_eq!(approval.fingerprint, "SHA256:key");
            (approval.host, approval.port)
        };
        assert_eq!(
            address(&profile("sftp", " files.example.com ", 2222)),
            ("files.example.com".to_string(), 2222)
        );
        assert_eq!(
            address(&profile("ftps", "ftp.example.com", 21)),
            ("ftp.example.com".to_string(), 21)
        );
        // The certificate of these is checked under the address typed as the host.
        assert_eq!(
            address(&profile(
                "webDavs",
                "https://dav.example.com:8443/files",
                443
            )),
            ("dav.example.com".to_string(), 8443)
        );
        assert_eq!(
            address(&profile("webDavs", "dav.example.com/files", 443)),
            ("dav.example.com".to_string(), 443)
        );
        assert_eq!(
            address(&profile("s3", "https://Storage.example.com:9000", 443)),
            ("storage.example.com".to_string(), 9000)
        );
    }

    fn handler(closing: &Arc<AtomicBool>) -> ClientHandler {
        ClientHandler {
            host: "example.com".into(),
            port: 22,
            hop: Hop::Server,
            session_id: "session".into(),
            known_hosts: KnownHosts::new(std::env::temp_dir().join("poros-unused"), Vec::new()),
            approval: None,
            rejection: Arc::default(),
            accepted_fingerprint: Arc::default(),
            events: Events::default(),
            _tunnel: None,
            closing: closing.clone(),
            ended: Arc::default(),
        }
    }

    #[test]
    fn a_connection_closed_on_purpose_is_not_reported_as_lost() {
        let closing = Arc::new(AtomicBool::new(false));
        let handler = handler(&closing);
        // A connection that drops, with no message from the server, as russh reports it.
        let dropped = client::DisconnectReason::Error(russh::Error::Disconnect);
        assert_eq!(
            handler.loss(&dropped).as_deref(),
            Some("Connection lost: Disconnected")
        );
        // Closed here, the same end says nothing.
        closing.store(true, Ordering::SeqCst);
        assert_eq!(handler.loss(&dropped), None);
    }
}
