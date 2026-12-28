//! Requests go to the account's own SFTP channel. Once the user has given the session's sudo
//! password, a request that channel refuses for lack of permission goes again to a channel on
//! the same connection whose sftp-server sudo started as root, as `sudo` would run a command
//! the account may not. Each handle says which channel opened it, so what is done with it goes
//! there too.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::RawSftpSession;
use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, Name, OpenFlags, Packet, Status, StatusCode,
};
use zeroize::Zeroizing;

use super::stall::StallGuardedSession;
use super::RemoteFs;
use crate::error::{AppError, AppResult, REFUSED_EVEN_AS_ROOT};
use crate::ssh::sudo::start_root_sftp;
use crate::ssh::ChannelOpener;

/// Starts the handles of the account's own channel.
const OWN_HANDLE: char = 'a';
/// Starts the handles of the root channel.
const ROOT_HANDLE: char = 'r';

/// Tells apart the passwords given to sessions, so a connection that could not use one tries
/// again with the next.
static GRANTS: AtomicU64 = AtomicU64::new(1);

/// A session's sudo password, once the user has given it, shared by every connection to the
/// session's server so transfer workers use it too.
#[derive(Clone, Default)]
pub struct SudoAccess(Arc<SudoState>);

#[derive(Default)]
struct SudoState {
    grant: Mutex<Option<Grant>>,
    /// The root channels opened with it, closed when the user stops using sudo.
    roots: Mutex<Vec<Weak<RemoteFs>>>,
}

struct Grant {
    id: u64,
    password: Zeroizing<String>,
}

impl SudoAccess {
    pub fn is_granted(&self) -> bool {
        self.0.grant.lock().unwrap().is_some()
    }

    fn grant(&self, password: Zeroizing<String>) {
        let id = GRANTS.fetch_add(1, Ordering::Relaxed);
        *self.0.grant.lock().unwrap() = Some(Grant { id, password });
    }

    fn current(&self) -> Option<(u64, Zeroizing<String>)> {
        self.0
            .grant
            .lock()
            .unwrap()
            .as_ref()
            .map(|grant| (grant.id, grant.password.clone()))
    }

    /// Forgets the password and closes every root channel opened with it.
    pub fn revoke(&self) {
        self.0.grant.lock().unwrap().take();
        let roots = std::mem::take(&mut *self.0.roots.lock().unwrap());
        for root in roots.iter().filter_map(Weak::upgrade) {
            root.close();
        }
    }

    fn keep(&self, root: &Arc<RemoteFs>) {
        let mut roots = self.0.roots.lock().unwrap();
        roots.retain(|kept| kept.strong_count() > 0);
        roots.push(Arc::downgrade(root));
    }
}

/// How a channel's requests may go to root: the session's password, and the connection to
/// open the root channel on.
struct Elevation {
    access: SudoAccess,
    opener: ChannelOpener,
    root: RwLock<Option<Arc<RemoteFs>>>,
    /// Lets one request open the root channel while the others wait for it.
    opening: tokio::sync::Mutex<()>,
    /// The grant this connection could not open a root channel with. Trying again would only
    /// repeat the failure, and every wrong try counts against the account.
    failed_grant: AtomicU64,
}

impl Elevation {
    /// The root channel while the user lets sudo be used, opened when first needed.
    async fn root(&self) -> Option<Arc<RemoteFs>> {
        if !self.access.is_granted() {
            return None;
        }
        if let Some(root) = self.open_root() {
            return Some(root);
        }
        let _opening = self.opening.lock().await;
        if let Some(root) = self.open_root() {
            return Some(root);
        }
        let (grant, password) = self.access.current()?;
        if self.failed_grant.load(Ordering::Relaxed) == grant {
            return None;
        }
        match self.start(&password).await {
            Ok(root) => Some(root),
            Err(_) => {
                self.failed_grant.store(grant, Ordering::Relaxed);
                None
            }
        }
    }

    /// The root channel, if one is open and has not ended.
    fn open_root(&self) -> Option<Arc<RemoteFs>> {
        self.root
            .read()
            .unwrap()
            .as_ref()
            .filter(|root| root.end_reason().is_none())
            .cloned()
    }

    /// Opens a root channel with `password`, which then carries refused requests.
    async fn start(&self, password: &Zeroizing<String>) -> AppResult<Arc<RemoteFs>> {
        let channel = self.opener.open().await?;
        let channel = start_root_sftp(channel, password).await?;
        let root = Arc::new(RemoteFs::over(channel.into_stream()).await?);
        self.access.keep(&root);
        if let Some(earlier) = self.root.write().unwrap().replace(root.clone()) {
            earlier.close();
        }
        Ok(root)
    }

    fn close(&self) {
        if let Some(root) = self.root.write().unwrap().take() {
            root.close();
        }
    }
}

/// Fails a request on a root handle whose channel is no longer open.
fn root_gone() -> SftpError {
    SftpError::UnexpectedBehavior("session closed".into())
}

/// Says so when root is refused too, as on a read-only or root-squashed file system.
fn even_as_root<T>(result: Result<T, SftpError>) -> Result<T, SftpError> {
    result.map_err(|error| match error {
        SftpError::Status(mut status) if status.status_code == StatusCode::PermissionDenied => {
            say_even_as_root(&mut status);
            SftpError::Status(status)
        }
        other => other,
    })
}

fn say_even_as_root(status: &mut Status) {
    let said = status.error_message.trim();
    let said = if said.is_empty() {
        "Permission denied"
    } else {
        said
    };
    status.error_message = format!("{said}{REFUSED_EVEN_AS_ROOT}");
}

fn refused_for_permission(error: &SftpError) -> bool {
    matches!(error, SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied)
}

/// A request on paths: to the account's channel, and to root's when that refuses it.
macro_rules! by_path {
    ($(fn $request:ident($($argument:ident: $kind:ty => $owned:ty),*) -> $reply:ty;)*) => {
        $(
            pub async fn $request(&self, $($argument: $kind),*) -> Result<$reply, SftpError> {
                if self.sudo.is_none() {
                    return self.own.$request($($argument),*).await;
                }
                $(let $argument: $owned = $argument.into();)*
                let refused = match self.own.$request($($argument.clone()),*).await {
                    Err(error) if refused_for_permission(&error) => error,
                    answered => return answered,
                };
                match self.root().await {
                    Some(root) => even_as_root(root.raw.own.$request($($argument),*).await),
                    None => Err(refused),
                }
            }
        )*
    };
}

/// A request on a handle: to the channel that opened it.
macro_rules! by_handle {
    ($(fn $request:ident(handle: &str $(, $argument:ident: $kind:ty)*) -> $reply:ty;)*) => {
        $(
            pub async fn $request(&self, handle: &str $(, $argument: $kind)*) -> Result<$reply, SftpError> {
                match self.route(handle)? {
                    (Some(root), handle) => root.raw.own.$request(handle $(, $argument)*).await,
                    (None, handle) => self.own.$request(handle $(, $argument)*).await,
                }
            }
        )*
    };
}

/// The requests of a `RemoteFs`, sent where they can be answered.
pub(super) struct Requests {
    pub(super) own: StallGuardedSession,
    // Boxed so a `RemoteFs` without sudo stays small.
    sudo: Option<Box<Elevation>>,
}

impl Requests {
    pub(super) fn new(own: StallGuardedSession) -> Self {
        Self { own, sudo: None }
    }

    /// Lets refused requests go to root over `opener`'s connection once `access` is granted.
    pub(super) fn allow_sudo(&mut self, access: SudoAccess, opener: ChannelOpener) {
        self.sudo = Some(Box::new(Elevation {
            access,
            opener,
            root: RwLock::new(None),
            opening: tokio::sync::Mutex::new(()),
            failed_grant: AtomicU64::new(0),
        }));
    }

    /// Opens a root channel with `password`, and grants the session sudo once it opens.
    pub(super) async fn elevate(&self, password: Zeroizing<String>) -> AppResult<()> {
        let sudo = self.sudo.as_ref().ok_or_else(|| {
            AppError::unsupported("sudo needs an SFTP connection to a server with a shell")
        })?;
        let _opening = sudo.opening.lock().await;
        sudo.start(&password).await?;
        sudo.access.grant(password);
        Ok(())
    }

    pub(super) fn close_session(&self) -> Result<(), SftpError> {
        if let Some(sudo) = &self.sudo {
            sudo.close();
        }
        self.own.close_session()
    }

    async fn root(&self) -> Option<Arc<RemoteFs>> {
        self.sudo.as_ref()?.root().await
    }

    /// The root channel a handle belongs to, or `None` for the account's own, and the handle as
    /// that channel's server gave it.
    pub(super) fn route<'a>(
        &self,
        handle: &'a str,
    ) -> Result<(Option<Arc<RemoteFs>>, &'a str), SftpError> {
        if let Some(own) = handle.strip_prefix(OWN_HANDLE) {
            return Ok((None, own));
        }
        let Some(root_handle) = handle.strip_prefix(ROOT_HANDLE) else {
            return Ok((None, handle));
        };
        let root = self
            .sudo
            .as_deref()
            .and_then(Elevation::open_root)
            .ok_or_else(root_gone)?;
        Ok((Some(root), root_handle))
    }

    pub(super) fn end_reason(&self) -> Option<String> {
        self.own.end_reason()
    }

    pub(super) fn quiet_for(&self) -> Duration {
        self.own.quiet_for()
    }

    pub async fn patiently<'a, T, F>(
        &'a self,
        limit: Duration,
        requests: impl FnOnce(&'a RawSftpSession) -> F,
    ) -> Result<T, SftpError>
    where
        F: std::future::Future<Output = T>,
    {
        self.own.patiently(limit, requests).await
    }

    pub async fn open(
        &self,
        path: impl Into<String>,
        flags: OpenFlags,
        attributes: FileAttributes,
    ) -> Result<Handle, SftpError> {
        let path = path.into();
        let refused = match self.own.open(path.clone(), flags, attributes.clone()).await {
            Ok(reply) => return Ok(tagged(reply, OWN_HANDLE)),
            Err(error) if self.sudo.is_some() && refused_for_permission(&error) => error,
            Err(error) => return Err(error),
        };
        match self.root().await {
            Some(root) => Ok(tagged(
                even_as_root(root.raw.own.open(path, flags, attributes).await)?,
                ROOT_HANDLE,
            )),
            None => Err(refused),
        }
    }

    pub async fn opendir(&self, path: impl Into<String>) -> Result<Handle, SftpError> {
        let path = path.into();
        let refused = match self.own.opendir(path.clone()).await {
            Ok(reply) => return Ok(tagged(reply, OWN_HANDLE)),
            Err(error) if self.sudo.is_some() && refused_for_permission(&error) => error,
            Err(error) => return Err(error),
        };
        match self.root().await {
            Some(root) => Ok(tagged(
                even_as_root(root.raw.own.opendir(path).await)?,
                ROOT_HANDLE,
            )),
            None => Err(refused),
        }
    }

    /// An extended request on paths, such as `posix-rename@openssh.com`. Its server answers a
    /// refusal with a status reply rather than an error.
    pub async fn extended(
        &self,
        request: impl Into<String>,
        data: Vec<u8>,
    ) -> Result<Packet, SftpError> {
        let request = request.into();
        let reply = self.own.extended(request.clone(), data.clone()).await;
        let refused = match reply {
            Ok(Packet::Status(status))
                if self.sudo.is_some() && status.status_code == StatusCode::PermissionDenied =>
            {
                Packet::Status(status)
            }
            answered => return answered,
        };
        match self.root().await {
            Some(root) => match root.raw.own.extended(request, data).await {
                Ok(Packet::Status(mut status))
                    if status.status_code == StatusCode::PermissionDenied =>
                {
                    say_even_as_root(&mut status);
                    Ok(Packet::Status(status))
                }
                answered => answered,
            },
            None => Ok(refused),
        }
    }

    /// An extended request on two handles, such as `copy-data`, built by `request` from them as
    /// their server gave them. Both must be open on the same channel.
    pub async fn extended_on_handles(
        &self,
        name: &str,
        first: &str,
        second: &str,
        request: impl FnOnce(&str, &str) -> Vec<u8>,
    ) -> Result<Packet, SftpError> {
        let (first_root, first) = self.route(first)?;
        let (second_root, second) = self.route(second)?;
        match (first_root, second_root) {
            (None, None) => self.own.extended(name, request(first, second)).await,
            (Some(root), Some(_)) => root.raw.own.extended(name, request(first, second)).await,
            _ => Err(SftpError::Status(Status {
                id: 0,
                status_code: StatusCode::OpUnsupported,
                error_message: "One file is open as root and the other is not".into(),
                language_tag: "en".into(),
            })),
        }
    }

    by_path! {
        fn realpath(path: impl Into<String> => String) -> Name;
        fn stat(path: impl Into<String> => String) -> Attrs;
        fn lstat(path: impl Into<String> => String) -> Attrs;
        fn setstat(path: impl Into<String> => String, attributes: FileAttributes => FileAttributes) -> Status;
        fn mkdir(path: impl Into<String> => String, attributes: FileAttributes => FileAttributes) -> Status;
        fn rmdir(path: impl Into<String> => String) -> Status;
        fn remove(path: impl Into<String> => String) -> Status;
        fn rename(from: impl Into<String> => String, to: impl Into<String> => String) -> Status;
        fn readlink(path: impl Into<String> => String) -> Name;
        fn symlink(path: impl Into<String> => String, target: impl Into<String> => String) -> Status;
    }

    by_handle! {
        fn close(handle: &str) -> Status;
        fn read(handle: &str, offset: u64, len: u32) -> Data;
        fn write(handle: &str, offset: u64, data: Vec<u8>) -> Status;
        fn readdir(handle: &str) -> Name;
    }
}

fn tagged(mut reply: Handle, tag: char) -> Handle {
    reply.handle.insert(0, tag);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_say_which_channel_opened_them() {
        let reply = Handle {
            id: 1,
            handle: "\0\0\0\x01".into(),
        };
        assert_eq!(tagged(reply, ROOT_HANDLE).handle, "r\0\0\0\x01");
    }

    #[test]
    fn only_a_refusal_for_permission_goes_to_root() {
        let status = |status_code| {
            SftpError::Status(Status {
                id: 1,
                status_code,
                error_message: String::new(),
                language_tag: "en".into(),
            })
        };
        assert!(refused_for_permission(&status(
            StatusCode::PermissionDenied
        )));
        assert!(!refused_for_permission(&status(StatusCode::NoSuchFile)));
        assert!(!refused_for_permission(&status(StatusCode::Failure)));
        assert!(!refused_for_permission(&SftpError::Timeout));
    }

    #[test]
    fn a_refusal_to_root_says_so() {
        let refused = even_as_root::<()>(Err(SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::PermissionDenied,
            error_message: String::new(),
            language_tag: "en".into(),
        })));
        let Err(SftpError::Status(status)) = refused else {
            panic!("still refused");
        };
        assert_eq!(status.error_message, "Permission denied (even as root)");
        assert!(matches!(
            even_as_root::<()>(Err(SftpError::Timeout)),
            Err(SftpError::Timeout)
        ));
    }

    #[test]
    fn revoking_forgets_the_password() {
        let access = SudoAccess::default();
        assert!(!access.is_granted());
        access.grant(Zeroizing::new("secret".into()));
        let (first, password) = access.current().unwrap();
        assert_eq!(password.as_str(), "secret");
        access.grant(Zeroizing::new("secret".into()));
        assert_ne!(access.current().unwrap().0, first);
        access.revoke();
        assert!(!access.is_granted());
        assert!(access.current().is_none());
    }
}
