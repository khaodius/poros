//! An SFTP session whose requests time out only when the connection stalls. Requests are
//! pipelined, so on a slow link one may wait behind many others before the server even sees it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::client::RawSftpSession;
use russh_sftp::extensions::LimitsExtension;
use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, Name, OpenFlags, Packet, Status, Version,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::stall::Activity;

/// Gives each request of a `RawSftpSession` the same signature it has there, wrapped in
/// `StallGuardedSession::unless_stalled`.
macro_rules! unless_stalled {
    ($(fn $request:ident($($argument:ident: $kind:ty),*) -> $reply:ty;)*) => {
        $(
            pub async fn $request(&self, $($argument: $kind),*) -> Result<$reply, SftpError> {
                self.unless_stalled(self.session.$request($($argument),*)).await
            }
        )*
    };
}

/// A `RawSftpSession` whose requests fail only once the connection stalls, or its channel ends.
pub struct StallGuardedSession {
    session: RawSftpSession,
    activity: Activity,
    /// A request sent just as the channel ended is never answered, nor dropped by the library,
    /// so it fails when the end is seen.
    ended: ChannelEnd,
    /// How far the connection had moved when a request last timed out; `u64::MAX` before one
    /// did. A plain number keeps every connection small.
    stalled_at: AtomicU64,
}

impl StallGuardedSession {
    pub fn new(session: RawSftpSession, activity: Activity, ended: ChannelEnd) -> Self {
        Self {
            session,
            activity,
            ended,
            stalled_at: AtomicU64::new(u64::MAX),
        }
    }

    pub fn set_limits(&mut self, limits: Limits) {
        self.session.set_limits(limits);
    }

    pub fn close_session(&self) -> Result<(), SftpError> {
        self.ended.record("closed by Poros");
        self.session.close_session()
    }

    /// Why the channel stopped carrying requests, once it has.
    pub fn end_reason(&self) -> Option<String> {
        self.ended.reason()
    }

    /// How long since the channel last moved any bytes.
    pub fn quiet_for(&self) -> Duration {
        self.activity.quiet_for()
    }

    async fn unless_stalled<T>(
        &self,
        request: impl Future<Output = Result<T, SftpError>>,
    ) -> Result<T, SftpError> {
        let started = Instant::now();
        tokio::select! {
            biased;
            result = request => result,
            () = self.ended.ended() => Err(channel_closed()),
            () = self.activity.stalled(started) => {
                self.note_stall();
                Err(SftpError::Timeout)
            }
        }
    }

    fn note_stall(&self) {
        self.stalled_at
            .store(self.activity.progress(), Ordering::Relaxed);
    }

    /// Sends requests the server is rightly slow to answer, such as flushing a large file to a
    /// slow disk, which fail only once the connection has moved nothing for `limit`. Where a
    /// request timed out and nothing has moved since, they fail at once.
    pub async fn patiently<'a, T, F>(
        &'a self,
        limit: Duration,
        requests: impl FnOnce(&'a RawSftpSession) -> F,
    ) -> Result<T, SftpError>
    where
        F: Future<Output = T>,
    {
        let stalled_at = self.stalled_at.load(Ordering::Relaxed);
        if stalled_at != u64::MAX && !self.activity.moved_since(stalled_at) {
            return Err(SftpError::Timeout);
        }
        let started = Instant::now();
        tokio::select! {
            biased;
            replies = requests(&self.session) => Ok(replies),
            () = self.ended.ended() => Err(channel_closed()),
            () = self.activity.stalled_for(started, limit) => {
                self.note_stall();
                Err(SftpError::Timeout)
            }
        }
    }

    unless_stalled! {
        fn init() -> Version;
        fn limits() -> LimitsExtension;
        fn realpath(path: impl Into<String>) -> Name;
        fn stat(path: impl Into<String>) -> Attrs;
        fn lstat(path: impl Into<String>) -> Attrs;
        fn setstat(path: impl Into<String>, attributes: FileAttributes) -> Status;
        fn open(path: impl Into<String>, flags: OpenFlags, attributes: FileAttributes) -> Handle;
        fn close(handle: impl Into<String>) -> Status;
        fn read(handle: impl Into<String>, offset: u64, len: u32) -> Data;
        fn write(handle: impl Into<String>, offset: u64, data: Vec<u8>) -> Status;
        fn opendir(path: impl Into<String>) -> Handle;
        fn readdir(handle: impl Into<String>) -> Name;
        fn mkdir(path: impl Into<String>, attributes: FileAttributes) -> Status;
        fn rmdir(path: impl Into<String>) -> Status;
        fn remove(path: impl Into<String>) -> Status;
        fn rename(from: impl Into<String>, to: impl Into<String>) -> Status;
        fn readlink(path: impl Into<String>) -> Name;
        fn symlink(path: impl Into<String>, target: impl Into<String>) -> Status;
        fn extended(request: impl Into<String>, data: Vec<u8>) -> Packet;
    }
}

/// What the library reports for a request whose channel has gone.
fn channel_closed() -> SftpError {
    SftpError::UnexpectedBehavior("session closed".into())
}

/// Why an SFTP channel stopped carrying requests, once it has. Clones share the record, and
/// the first reason given is the one kept.
#[derive(Clone, Default)]
pub struct ChannelEnd(Arc<EndRecord>);

#[derive(Default)]
struct EndRecord {
    reason: Mutex<Option<String>>,
    seen: Notify,
}

impl ChannelEnd {
    pub fn reason(&self) -> Option<String> {
        self.0.reason.lock().unwrap().clone()
    }

    pub fn record(&self, reason: impl Into<String>) {
        let mut kept = self.0.reason.lock().unwrap();
        if kept.is_none() {
            *kept = Some(reason.into());
            drop(kept);
            self.0.seen.notify_waiters();
        }
    }

    /// Completes once the channel has ended.
    pub async fn ended(&self) {
        loop {
            let seen = self.0.seen.notified();
            if self.0.reason.lock().unwrap().is_some() {
                return;
            }
            seen.await;
        }
    }
}

/// The SFTP channel, recording each time bytes go through it, and how it ended.
pub struct TrackedStream<S> {
    inner: S,
    activity: Activity,
    ended: ChannelEnd,
}

impl<S> TrackedStream<S> {
    pub fn new(inner: S, activity: Activity, ended: ChannelEnd) -> Self {
        Self {
            inner,
            activity,
            ended,
        }
    }
}

impl<S> Drop for TrackedStream<S> {
    fn drop(&mut self) {
        // Let go of with no end seen: the session stopped reading, which it does when a reply
        // breaks the protocol.
        self.ended
            .record("the SFTP session stopped after a reply it could not read");
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TrackedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let room = buffer.remaining() > 0;
        let polled = Pin::new(&mut this.inner).poll_read(context, buffer);
        match &polled {
            Poll::Ready(Ok(())) if buffer.filled().len() > before => this.activity.mark_progress(),
            Poll::Ready(Ok(())) if room => this.ended.record("the SFTP channel was closed"),
            Poll::Ready(Err(error)) => this
                .ended
                .record(format!("the SFTP channel failed: {error}")),
            _ => {}
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TrackedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write(context, data);
        match &polled {
            Poll::Ready(Ok(written)) if *written > 0 => this.activity.mark_progress(),
            Poll::Ready(Err(error)) => this
                .ended
                .record(format!("the SFTP channel failed: {error}")),
            _ => {}
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(context)
    }
}
