use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    HostKeyUnknown,
    HostKeyChanged,
    AuthFailed,
    PassphraseRequired,
    Connection,
    Timeout,
    SessionNotFound,
    Disconnected,
    NotFound,
    PermissionDenied,
    AlreadyExists,
    InvalidInput,
    Io,
    Sftp,
    Ssh,
    Rsync,
    Ftp,
    /// A Google Drive or OneDrive request failed.
    Cloud,
    /// The connection's protocol cannot do what was asked, such as rsync over FTP.
    Unsupported,
    /// A finished file failed a size, change or checksum check.
    Integrity,
    /// A download does not match the checksum or signature published beside it. Retrying
    /// brings the same file, so it is not retried.
    Untrusted,
    Cancelled,
    Keychain,
    /// Downloading, verifying or installing an update failed.
    Update,
    /// The password does not open the vault, or sudo did not accept it.
    WrongPassword,
    /// Another request kept the connection for longer than what was asked would wait for it.
    /// Asking again soon will do.
    Busy,
    /// What was asked would have to wait for a transfer that is using the connection.
    Lent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKeyInfo {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    /// Why the system did not trust a TLS certificate; absent for SSH host keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_problem: Option<String>,
    /// The server was held to a key given beforehand, as `poros-cli --host-key` does, and showed
    /// another.
    #[serde(skip)]
    pub differs_from_pin: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_key: Option<Box<HostKeyInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// An SFTP server refused this to the account for lack of permission, which the account's
    /// sudo password may get past.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sudo_may_help: bool,
}

pub type AppResult<T> = Result<T, AppError>;

/// What a request reports when the channel it went over ended under it, with nothing more
/// known about why.
pub const CONNECTION_CLOSED: &str = "The connection was closed";

/// Ends what an SFTP server said when it refused root too, after refusing the account.
pub const REFUSED_EVEN_AS_ROOT: &str = " (even as root)";

impl AppError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            host_key: None,
            path: None,
            sudo_may_help: false,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    pub fn session_not_found() -> Self {
        Self::new(ErrorKind::SessionNotFound, "Session is no longer open")
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "Cancelled")
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    pub fn integrity(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Integrity, message)
    }

    /// Network trouble that a later attempt, on a fresh connection, may not hit.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Timeout
                | ErrorKind::Disconnected
                | ErrorKind::Connection
                | ErrorKind::Ssh
                | ErrorKind::Sftp
                | ErrorKind::Ftp
                | ErrorKind::Cloud
                | ErrorKind::Integrity
        )
    }

    /// The connection carrying the request is unusable and must be reopened.
    pub fn is_connection_lost(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Timeout | ErrorKind::Disconnected | ErrorKind::Connection | ErrorKind::Ssh
        )
    }

    pub fn host_key(kind: ErrorKind, info: HostKeyInfo) -> Self {
        let message = match (kind, &info.certificate_problem) {
            (ErrorKind::HostKeyChanged, Some(_)) => format!(
                "The TLS certificate of {}:{} is not the one you trusted before ({}). This can mean someone is intercepting the connection.",
                info.host, info.port, info.fingerprint
            ),
            (_, Some(problem)) => format!(
                "The TLS certificate of {}:{} is not trusted by this computer ({}). {problem}",
                info.host, info.port, info.fingerprint
            ),
            _ => Self::host_key_message(kind, &info),
        };
        Self {
            kind,
            message,
            host_key: Some(Box::new(info)),
            path: None,
            sudo_may_help: false,
        }
    }

    fn host_key_message(kind: ErrorKind, info: &HostKeyInfo) -> String {
        match kind {
            ErrorKind::HostKeyChanged => format!(
                "The host key for {}:{} has changed ({} {}). This can mean someone is intercepting the connection.",
                info.host, info.port, info.algorithm, info.fingerprint
            ),
            _ => format!(
                "The authenticity of {}:{} can't be established ({} {}).",
                info.host, info.port, info.algorithm, info.fingerprint
            ),
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as Io;
        let kind = match e.kind() {
            Io::NotFound => ErrorKind::NotFound,
            Io::PermissionDenied => ErrorKind::PermissionDenied,
            Io::AlreadyExists => ErrorKind::AlreadyExists,
            Io::TimedOut => ErrorKind::Timeout,
            Io::InvalidInput => ErrorKind::InvalidInput,
            _ => ErrorKind::Io,
        };
        Self::new(kind, e.to_string())
    }
}

impl From<russh::Error> for AppError {
    fn from(e: russh::Error) -> Self {
        let kind = match &e {
            russh::Error::ConnectionTimeout | russh::Error::InactivityTimeout => ErrorKind::Timeout,
            russh::Error::Disconnect
            | russh::Error::HUP
            | russh::Error::SendError
            | russh::Error::RecvError
            | russh::Error::KeepaliveTimeout => ErrorKind::Disconnected,
            russh::Error::IO(_) => ErrorKind::Connection,
            russh::Error::ChannelOpenFailure(reason) => {
                return Self::new(
                    ErrorKind::Ssh,
                    format!(
                        "The server would not open another session on the connection ({reason:?})"
                    ),
                );
            }
            _ => ErrorKind::Ssh,
        };
        Self::new(kind, e.to_string())
    }
}

impl From<russh::keys::Error> for AppError {
    fn from(e: russh::keys::Error) -> Self {
        match e {
            russh::keys::Error::KeyIsEncrypted => Self::new(
                ErrorKind::PassphraseRequired,
                "The private key is encrypted; enter its passphrase",
            ),
            russh::keys::Error::IO(io) => io.into(),
            other => Self::new(
                ErrorKind::AuthFailed,
                format!("Could not load key: {other}"),
            ),
        }
    }
}

impl From<russh_sftp::client::error::Error> for AppError {
    fn from(e: russh_sftp::client::error::Error) -> Self {
        use russh_sftp::client::error::Error as E;
        use russh_sftp::protocol::StatusCode;
        match e {
            E::Status(status) => {
                let kind = match status.status_code {
                    StatusCode::NoSuchFile => ErrorKind::NotFound,
                    StatusCode::PermissionDenied => ErrorKind::PermissionDenied,
                    StatusCode::NoConnection | StatusCode::ConnectionLost => {
                        ErrorKind::Disconnected
                    }
                    _ => ErrorKind::Sftp,
                };
                let message = if status.error_message.trim().is_empty() {
                    status.status_code.to_string()
                } else {
                    status.error_message
                };
                Self {
                    sudo_may_help: kind == ErrorKind::PermissionDenied
                        && !message.ends_with(REFUSED_EVEN_AS_ROOT),
                    ..Self::new(kind, message)
                }
            }
            E::Timeout => Self::new(ErrorKind::Timeout, "The server did not respond in time"),
            // The session stopped reading from its channel, which drops every request still
            // waiting for a reply, or the channel itself refused to carry a request.
            E::UnexpectedBehavior(msg) if channel_ended(&msg) => {
                Self::new(ErrorKind::Disconnected, CONNECTION_CLOSED)
            }
            E::IO(message) => Self::new(ErrorKind::Disconnected, message),
            other => Self::new(ErrorKind::Sftp, other.to_string()),
        }
    }
}

/// What `russh_sftp` says when the channel under a session has gone.
fn channel_ended(message: &str) -> bool {
    message.contains("session closed")
        || message == "sender dropped"
        || message.starts_with("SendError")
        || message.starts_with("RecvError")
}

impl From<tokio::task::JoinError> for AppError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::new(ErrorKind::Io, format!("Background task failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_kind_and_message() {
        let error = AppError::new(ErrorKind::NotFound, "gone").with_path("/tmp/x");
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["kind"], "notFound");
        assert_eq!(json["message"], "gone");
        assert_eq!(json["path"], "/tmp/x");
        assert!(json.get("hostKey").is_none());
    }

    #[test]
    fn host_key_errors_carry_fingerprint() {
        let error = AppError::host_key(
            ErrorKind::HostKeyUnknown,
            HostKeyInfo {
                host: "example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint: "SHA256:abc".into(),
                certificate_problem: None,
                differs_from_pin: false,
            },
        );
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["kind"], "hostKeyUnknown");
        assert_eq!(json["hostKey"]["fingerprint"], "SHA256:abc");
    }

    #[test]
    fn a_dropped_sftp_channel_is_a_lost_connection() {
        use russh_sftp::client::error::Error as SftpError;
        for dropped in [
            SftpError::UnexpectedBehavior("sender dropped".into()),
            SftpError::UnexpectedBehavior("session closed".into()),
            SftpError::UnexpectedBehavior("RecvError: channel closed".into()),
            SftpError::IO("connection reset by peer".into()),
        ] {
            let error = AppError::from(dropped);
            assert_eq!(error.kind, ErrorKind::Disconnected);
            assert!(error.is_connection_lost());
        }
        let refused = AppError::from(SftpError::UnexpectedBehavior("Duplicate version".into()));
        assert_eq!(refused.kind, ErrorKind::Sftp);
    }

    #[test]
    fn only_an_sftp_refusal_for_permission_says_sudo_may_help() {
        use russh_sftp::client::error::Error as SftpError;
        use russh_sftp::protocol::{Status, StatusCode};
        let status = |status_code| {
            AppError::from(SftpError::Status(Status {
                id: 1,
                status_code,
                error_message: "refused".into(),
                language_tag: "en".into(),
            }))
        };
        let denied = status(StatusCode::PermissionDenied);
        assert_eq!(denied.kind, ErrorKind::PermissionDenied);
        assert!(denied.sudo_may_help);
        let to_root = AppError::from(SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::PermissionDenied,
            error_message: format!("Permission denied{REFUSED_EVEN_AS_ROOT}"),
            language_tag: "en".into(),
        }));
        assert_eq!(to_root.kind, ErrorKind::PermissionDenied);
        assert!(!to_root.sudo_may_help);
        assert_eq!(serde_json::to_value(&denied).unwrap()["sudoMayHelp"], true);
        assert!(!status(StatusCode::NoSuchFile).sudo_may_help);
        let local = AppError::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(local.kind, ErrorKind::PermissionDenied);
        assert!(!local.sudo_may_help);
        assert!(serde_json::to_value(&local)
            .unwrap()
            .get("sudoMayHelp")
            .is_none());
    }
}
