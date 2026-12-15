use bytes::Bytes;
use dashmap::DashMap as HashMap;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        Arc,
    },
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
};

use super::{error::Error, runtime, Handler, Outgoing};
use crate::{
    client::{run_outgoing, Config},
    de,
    extensions::{
        self, ExpandPathExtension, FsyncExtension, HardlinkExtension, LimitsExtension,
        PosixRenameExtension, Statvfs, StatvfsExtension,
    },
    protocol::{
        Attrs, Close, Data, Extended, ExtendedReply, FSetStat, FileAttributes, Fstat, Handle, Init,
        Lstat, MkDir, Name, Open, OpenDir, OpenFlags, Packet, Read, ReadDir, ReadLink, RealPath,
        Remove, Rename, RmDir, SetStat, SftpHandle, SftpString, Stat, Status, StatusCode, Symlink,
        Version, Write, WriteRef,
    },
};

pub type SftpResult<T> = Result<T, Error>;
type SharedRequests = HashMap<Option<u32>, oneshot::Sender<SftpResult<Packet>>>;
type Timeout = Pin<Box<dyn Future<Output = SftpResult<()>> + Send + Sync>>;

/// Packet in the write queue. Once written it starts the response timer
/// of its request, so the time spent in the queue is not counted
#[derive(Default)]
struct Queued {
    bytes: Bytes,
    timeout: Duration,
    written: Arc<AtomicUsize>,
    deadline: Option<oneshot::Sender<Timeout>>,
}

impl Outgoing for Queued {
    fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    fn written(self) {
        self.written.fetch_add(1, Ordering::Relaxed);

        if let Some(deadline) = self.deadline {
            let timeout = runtime::timeout(self.timeout, std::future::pending());
            let _ = deadline.send(Box::pin(timeout));
        }
    }
}

pub(crate) struct Request {
    id: Option<u32>,
    requests: Arc<SharedRequests>,
    response: oneshot::Receiver<SftpResult<Packet>>,
    timeout: Timeout,
    completed: bool,
}

impl Future for Request {
    type Output = SftpResult<Packet>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(result) = Pin::new(&mut self.response).poll(cx) {
            self.completed = true;
            return Poll::Ready(
                result.unwrap_or_else(|_| Err(Error::UnexpectedBehavior("sender dropped".into()))),
            );
        }

        let _ = ready!(self.timeout.as_mut().poll(cx));
        self.requests.remove(&self.id);
        self.completed = true;
        Poll::Ready(Err(Error::Timeout))
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if !self.completed {
            self.requests.remove(&self.id);
        }
    }
}

pub(crate) struct SessionInner {
    version: Option<u32>,
    requests: Arc<SharedRequests>,
    closed: Arc<AtomicBool>,
}

impl SessionInner {
    pub fn reply(&mut self, id: Option<u32>, packet: Packet) -> SftpResult<()> {
        if let Some((_, sender)) = self.requests.remove(&id) {
            let validate = if id.is_some() && self.version.is_none() {
                Err(Error::UnexpectedPacket)
            } else if id.is_none() && self.version.is_some() {
                Err(Error::UnexpectedBehavior("Duplicate version".to_owned()))
            } else {
                Ok(())
            };

            // Ignore send error: receiver was dropped (request timed out).
            let _ = sender.send(validate.clone().map(|_| packet));

            return validate;
        }

        // Reads may have been cancelled by seek, a short reply or a timeout.
        if id.is_some() {
            debug!("ignoring reply for completed or cancelled request {:?}", id);
            return Ok(());
        }

        Err(Error::UnexpectedBehavior(format!(
            "Packet {:?} for unknown recipient",
            id
        )))
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        // Wake pending requests when the transport stops and refuse new ones.
        self.closed.store(true, Ordering::SeqCst);
        self.requests.clear();
    }
}

impl Handler for SessionInner {
    type Error = Error;

    async fn version(&mut self, packet: Version) -> Result<(), Self::Error> {
        let version = packet.version;
        self.reply(None, packet.into())?;
        self.version = Some(version);
        Ok(())
    }

    async fn name(&mut self, name: Name) -> Result<(), Self::Error> {
        self.reply(Some(name.id), name.into())
    }

    async fn status(&mut self, status: Status) -> Result<(), Self::Error> {
        self.reply(Some(status.id), status.into())
    }

    async fn handle(&mut self, handle: Handle) -> Result<(), Self::Error> {
        self.reply(Some(handle.id), handle.into())
    }

    async fn data(&mut self, data: Data) -> Result<(), Self::Error> {
        self.reply(Some(data.id), data.into())
    }

    async fn attrs(&mut self, attrs: Attrs) -> Result<(), Self::Error> {
        self.reply(Some(attrs.id), attrs.into())
    }

    async fn extended_reply(&mut self, reply: ExtendedReply) -> Result<(), Self::Error> {
        self.reply(Some(reply.id), reply.into())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub packet_len: Option<u64>,
    pub read_len: Option<u64>,
    pub write_len: Option<u64>,
    pub open_handles: Option<u64>,
}

impl From<LimitsExtension> for Limits {
    fn from(limits: LimitsExtension) -> Self {
        Self {
            packet_len: (limits.max_packet_len > 0).then_some(limits.max_packet_len),
            read_len: (limits.max_read_len > 0).then_some(limits.max_read_len),
            write_len: (limits.max_write_len > 0).then_some(limits.max_write_len),
            open_handles: (limits.max_open_handles > 0).then_some(limits.max_open_handles),
        }
    }
}

/// Sends SFTP requests and receives their replies.
///
/// Methods that return [`Status`], such as [`close`](Self::close), succeed
/// when the server replies with [`StatusCode::Ok`]. Other status codes
/// produce [`Error::Status`].
///
/// Methods that expect a specific packet require that packet for success.
/// For example, [`read`](Self::read) requires [`Data`] and returns
/// [`Error::Status`] for any status reply, even [`StatusCode::Ok`].
pub struct RawSftpSession {
    tx: mpsc::UnboundedSender<Queued>,
    written: Arc<AtomicUsize>,
    requests: Arc<SharedRequests>,
    closed: Arc<AtomicBool>,
    next_req_id: AtomicU32,
    handles: AtomicU32,
    timeout: AtomicU32,
    limits: Limits,
}

macro_rules! into_with_status {
    ($result:ident, $packet:ident) => {
        match $result {
            Packet::$packet(p) => Ok(p),
            Packet::Status(p) => Err(p.into()),
            _ => Err(Error::UnexpectedPacket),
        }
    };
}

macro_rules! into_status {
    ($result:ident) => {
        match $result {
            Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(status),
            Packet::Status(status) => Err(status.into()),
            _ => Err(Error::UnexpectedPacket),
        }
    };
}

/// Pending acknowledgement of a write sent by [`RawSftpSession::write_nowait`].
/// Resolves in the same way as [`RawSftpSession::write`].
/// If dropped before completion the server's reply is discarded
pub struct PendingWrite(Request);

impl Future for PendingWrite {
    type Output = SftpResult<Status>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(Pin::new(&mut self.0).poll(cx))?;
        Poll::Ready(into_status!(result))
    }
}

impl RawSftpSession {
    pub fn new<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::new_with_config(stream, Config::default())
    }

    pub fn new_with_config<S>(stream: S, cfg: Config) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let req_map = Arc::new(HashMap::new());
        let closed = Arc::new(AtomicBool::new(false));
        let inner = SessionInner {
            version: None,
            requests: req_map.clone(),
            closed: closed.clone(),
        };
        let timeout = AtomicU32::new(u32::try_from(cfg.request_timeout_secs).unwrap_or(u32::MAX));

        Self {
            tx: run_outgoing(stream, inner, cfg),
            written: Arc::default(),
            requests: req_map,
            closed,
            next_req_id: AtomicU32::new(1),
            handles: AtomicU32::new(0),
            timeout,
            limits: Limits::default(),
        }
    }

    /// Set the maximum response time in seconds.
    /// Default: 10 seconds
    pub fn set_timeout(&self, secs: u64) {
        self.timeout
            .store(u32::try_from(secs).unwrap_or(u32::MAX), Ordering::Relaxed);
    }

    /// Setting limits. For the `limits@openssh.com` extension
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    fn send(&self, id: Option<u32>, packet: Packet) -> SftpResult<Request> {
        self.send_bytes(id, Bytes::try_from(packet)?)
    }

    fn send_bytes(&self, id: Option<u32>, bytes: Bytes) -> SftpResult<Request> {
        if self.tx.is_closed() {
            return Err(Error::UnexpectedBehavior("session closed".into()));
        }

        if let Some(max_len) = self.limits.packet_len {
            if bytes.len() as u64 > max_len {
                return Err(Error::Limited("packet exceeds server limit".to_owned()));
            }
        }

        let (tx, rx) = oneshot::channel();
        let (deadline_tx, mut deadline_rx) = oneshot::channel();
        let timeout = Duration::from_secs(self.timeout.load(Ordering::Relaxed).into());
        let written = self.written.clone();
        let request = Request {
            id,
            requests: self.requests.clone(),
            response: rx,
            // Until the packet is written, the timer restarts while the queue is moving
            timeout: Box::pin(async move {
                loop {
                    let seen = written.load(Ordering::Relaxed);
                    match runtime::timeout(timeout, &mut deadline_rx).await {
                        Ok(Ok(deadline)) => return deadline.await,
                        // A stopped write half closes the session, that wakes the request
                        Ok(Err(_)) => break,
                        Err(_) if written.load(Ordering::Relaxed) != seen => (),
                        Err(error) => return Err(error),
                    }
                }
                runtime::timeout(timeout, std::future::pending()).await
            }),
            completed: false,
        };
        self.requests.insert(id, tx);

        // The write half may outlive the read half. Checked after the insert,
        // so a stop that comes later wakes the request instead.
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::UnexpectedBehavior("session closed".into()));
        }

        self.tx.send(Queued {
            bytes,
            timeout,
            written: self.written.clone(),
            deadline: Some(deadline_tx),
        })?;

        Ok(request)
    }

    async fn request(&self, id: Option<u32>, packet: Packet) -> SftpResult<Packet> {
        self.send(id, packet)?.await
    }

    fn use_next_id(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Closes the inner channel stream. Called by [`Drop`]
    pub fn close_session(&self) -> SftpResult<()> {
        if self.tx.is_closed() {
            return Ok(());
        }

        Ok(self.tx.send(Queued::default())?)
    }

    pub async fn init(&self) -> SftpResult<Version> {
        let result = self.request(None, Init::default().into()).await?;
        if let Packet::Version(version) = result {
            Ok(version)
        } else {
            Err(Error::UnexpectedPacket)
        }
    }

    pub async fn open<T: Into<SftpString>>(
        &self,
        filename: T,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> SftpResult<Handle> {
        if self
            .limits
            .open_handles
            .is_some_and(|h| u64::from(self.handles.load(Ordering::SeqCst)) >= h)
        {
            return Err(Error::Limited("handle limit reached".to_owned()));
        }

        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Open {
                    id,
                    filename: filename.into(),
                    pflags: flags,
                    attrs,
                }
                .into(),
            )
            .await?;

        if let Packet::Handle(_) = result {
            self.handles.fetch_add(1, Ordering::SeqCst);
        }

        into_with_status!(result, Handle)
    }

    pub async fn close<H: Into<SftpHandle>>(&self, handle: H) -> SftpResult<Status> {
        let result = self.close_nowait(handle.into())?.await?;
        into_status!(result)
    }

    /// Sends a close packet without awaiting the server's acknowledgement.
    pub(crate) fn close_nowait(&self, handle: SftpHandle) -> SftpResult<Request> {
        let id = self.use_next_id();
        let request = self.send(Some(id), Close { id, handle }.into())?;

        let mut handles = self.handles.load(Ordering::SeqCst);
        loop {
            let Some(new) = handles.checked_sub(1) else {
                warn!("attempt to close more handles than exist");
                break;
            };

            match self.handles.compare_exchange_weak(
                handles,
                new,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(current) => handles = current,
            }
        }

        Ok(request)
    }

    pub async fn read<H: Into<SftpHandle>>(
        &self,
        handle: H,
        offset: u64,
        len: u32,
    ) -> SftpResult<Data> {
        if self.limits.read_len.is_some_and(|r| len as u64 > r) {
            return Err(Error::Limited("read limit reached".to_owned()));
        }

        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Read {
                    id,
                    handle: handle.into(),
                    offset,
                    len,
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Data)
    }

    pub async fn write<H: Into<SftpHandle>>(
        &self,
        handle: H,
        offset: u64,
        data: Vec<u8>,
    ) -> SftpResult<Status> {
        if self.limits.write_len.is_some_and(|w| data.len() as u64 > w) {
            return Err(Error::Limited("write limit reached".to_owned()));
        }

        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Write {
                    id,
                    handle: handle.into(),
                    offset,
                    data,
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    /// Sends a borrowed write without awaiting the server's acknowledgement.
    /// Allows writes to be pipelined without copying the data into an owned buffer
    pub fn write_nowait<H: AsRef<[u8]>>(
        &self,
        handle: H,
        offset: u64,
        data: &[u8],
    ) -> SftpResult<PendingWrite> {
        self.write_nowait_from_slice(handle.as_ref(), offset, data)
            .map(PendingWrite)
    }

    /// Sends a borrowed write without awaiting the server's acknowledgement.
    pub(crate) fn write_nowait_from_slice(
        &self,
        handle: &[u8],
        offset: u64,
        data: &[u8],
    ) -> SftpResult<Request> {
        if self
            .limits
            .write_len
            .is_some_and(|limit| data.len() as u64 > limit)
        {
            return Err(Error::Limited("write limit reached".to_owned()));
        }

        let id = self.use_next_id();
        self.send_bytes(
            Some(id),
            Bytes::try_from(WriteRef {
                id,
                handle,
                offset,
                data,
            })?,
        )
    }

    pub(crate) fn read_nowait(
        &self,
        handle: &SftpHandle,
        offset: u64,
        len: u32,
    ) -> SftpResult<Request> {
        if self.limits.read_len.is_some_and(|limit| len as u64 > limit) {
            return Err(Error::Limited("read limit reached".to_owned()));
        }

        let id = self.use_next_id();
        self.send(
            Some(id),
            Read {
                id,
                handle: handle.clone(),
                offset,
                len,
            }
            .into(),
        )
    }

    pub async fn lstat<P: Into<SftpString>>(&self, path: P) -> SftpResult<Attrs> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Lstat {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Attrs)
    }

    pub async fn fstat<H: Into<SftpHandle>>(&self, handle: H) -> SftpResult<Attrs> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Fstat {
                    id,
                    handle: handle.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Attrs)
    }

    pub async fn setstat<P: Into<SftpString>>(
        &self,
        path: P,
        attrs: FileAttributes,
    ) -> SftpResult<Status> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                SetStat {
                    id,
                    path: path.into(),
                    attrs,
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn fsetstat<H: Into<SftpHandle>>(
        &self,
        handle: H,
        attrs: FileAttributes,
    ) -> SftpResult<Status> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                FSetStat {
                    id,
                    handle: handle.into(),
                    attrs,
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn opendir<P: Into<SftpString>>(&self, path: P) -> SftpResult<Handle> {
        if self
            .limits
            .open_handles
            .is_some_and(|h| u64::from(self.handles.load(Ordering::SeqCst)) >= h)
        {
            return Err(Error::Limited("Handle limit reached".to_owned()));
        }

        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                OpenDir {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        if let Packet::Handle(_) = result {
            self.handles.fetch_add(1, Ordering::SeqCst);
        }

        into_with_status!(result, Handle)
    }

    pub async fn readdir<H: Into<SftpHandle>>(&self, handle: H) -> SftpResult<Name> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                ReadDir {
                    id,
                    handle: handle.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Name)
    }

    pub async fn remove<T: Into<SftpString>>(&self, filename: T) -> SftpResult<Status> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Remove {
                    id,
                    filename: filename.into(),
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn mkdir<P: Into<SftpString>>(
        &self,
        path: P,
        attrs: FileAttributes,
    ) -> SftpResult<Status> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                MkDir {
                    id,
                    path: path.into(),
                    attrs,
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn rmdir<P: Into<SftpString>>(&self, path: P) -> SftpResult<Status> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                RmDir {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn realpath<P: Into<SftpString>>(&self, path: P) -> SftpResult<Name> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                RealPath {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Name)
    }

    pub async fn stat<P: Into<SftpString>>(&self, path: P) -> SftpResult<Attrs> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Stat {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Attrs)
    }

    pub async fn rename<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<Status>
    where
        O: Into<SftpString>,
        N: Into<SftpString>,
    {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Rename {
                    id,
                    oldpath: oldpath.into(),
                    newpath: newpath.into(),
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    pub async fn readlink<P: Into<SftpString>>(&self, path: P) -> SftpResult<Name> {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                ReadLink {
                    id,
                    path: path.into(),
                }
                .into(),
            )
            .await?;

        into_with_status!(result, Name)
    }

    pub async fn symlink<P, T>(&self, path: P, target: T) -> SftpResult<Status>
    where
        P: Into<SftpString>,
        T: Into<SftpString>,
    {
        let id = self.use_next_id();
        let result = self
            .request(
                Some(id),
                Symlink {
                    id,
                    linkpath: path.into(),
                    targetpath: target.into(),
                }
                .into(),
            )
            .await?;

        into_status!(result)
    }

    /// Equivalent to `SSH_FXP_EXTENDED`. Allows protocol expansion.
    /// The extension can return any packet, so it's not specific
    pub async fn extended<R: Into<String>>(&self, request: R, data: Vec<u8>) -> SftpResult<Packet> {
        let id = self.use_next_id();
        self.request(
            Some(id),
            Extended {
                id,
                request: request.into(),
                data,
            }
            .into(),
        )
        .await
    }

    pub async fn limits(&self) -> SftpResult<LimitsExtension> {
        match self.extended(extensions::LIMITS, vec![]).await? {
            Packet::ExtendedReply(reply) => {
                Ok(de::from_bytes::<LimitsExtension>(&mut reply.data.into())?)
            }
            Packet::Status(status) if status.status_code != StatusCode::Ok => {
                Err(Error::Status(status))
            }
            _ => Err(Error::UnexpectedPacket),
        }
    }

    pub async fn hardlink<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<Status>
    where
        O: Into<SftpString>,
        N: Into<SftpString>,
    {
        let result = self
            .extended(
                extensions::HARDLINK,
                HardlinkExtension {
                    oldpath: oldpath.into(),
                    newpath: newpath.into(),
                }
                .try_into()?,
            )
            .await?;

        into_status!(result)
    }

    /// Renames with POSIX semantics, atomically replacing `newpath` if it exists.
    pub async fn posix_rename<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<Status>
    where
        O: Into<SftpString>,
        N: Into<SftpString>,
    {
        let result = self
            .extended(
                extensions::POSIX_RENAME,
                PosixRenameExtension {
                    oldpath: oldpath.into(),
                    newpath: newpath.into(),
                }
                .try_into()?,
            )
            .await?;

        into_status!(result)
    }

    pub async fn fsync<H: Into<SftpHandle>>(&self, handle: H) -> SftpResult<Status> {
        let result = self
            .extended(
                extensions::FSYNC,
                FsyncExtension {
                    handle: handle.into(),
                }
                .try_into()?,
            )
            .await?;

        into_status!(result)
    }

    pub async fn statvfs<P>(&self, path: P) -> SftpResult<Statvfs>
    where
        P: Into<SftpString>,
    {
        let result = self
            .extended(
                extensions::STATVFS,
                StatvfsExtension { path: path.into() }.try_into()?,
            )
            .await?;

        match result {
            Packet::ExtendedReply(reply) => Ok(de::from_bytes::<Statvfs>(&mut reply.data.into())?),
            Packet::Status(status) if status.status_code != StatusCode::Ok => {
                Err(Error::Status(status))
            }
            _ => Err(Error::UnexpectedPacket),
        }
    }

    /// Expands `~`/`~user` and canonicalizes the path.
    /// Replies in the same format as [`RawSftpSession::realpath`]
    pub async fn expand_path<P: Into<SftpString>>(&self, path: P) -> SftpResult<Name> {
        let result = self
            .extended(
                extensions::EXPAND_PATH,
                ExpandPathExtension { path: path.into() }.try_into()?,
            )
            .await?;

        into_with_status!(result, Name)
    }
}

impl Drop for RawSftpSession {
    fn drop(&mut self) {
        let _ = self.close_session();
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::utils::read_packet;

    #[tokio::test]
    async fn request_after_read_half_stops_fails() {
        let (client, mut server) = tokio::io::duplex(64);
        let session = RawSftpSession::new(client);
        session.set_timeout(1);

        // The rest is never read, so the write half stays busy with this packet.
        let pending = session.write_nowait("handle", 0, &[0; 1024]).unwrap();
        server.read_exact(&mut [0; 64]).await.unwrap();

        // The read half sees EOF and stops, waking the pending request.
        server.shutdown().await.unwrap();
        assert!(pending.await.is_err());

        assert!(matches!(
            session.stat("file").await,
            Err(Error::UnexpectedBehavior(_))
        ));
    }

    #[tokio::test]
    async fn write_nowait_pipelines_and_maps_status() {
        let (client, mut server) = tokio::io::duplex(1024);
        let session = RawSftpSession::new(client);

        let (version, _) = tokio::join!(session.init(), async {
            read_packet(&mut server, 1024).await.unwrap();
            let version = Bytes::try_from(Packet::Version(Version::new())).unwrap();
            server.write_all(&version).await.unwrap();
        });
        version.unwrap();

        let accepted = session.write_nowait("handle", 0, b"foo").unwrap();
        let rejected = session.write_nowait("handle", 3, b"bar").unwrap();

        for (offset, code) in [(0, StatusCode::Ok), (3, StatusCode::Failure)] {
            let mut bytes = read_packet(&mut server, 1024).await.unwrap();
            let Packet::Write(write) = Packet::try_from(&mut bytes).unwrap() else {
                panic!("expected write packet");
            };
            assert_eq!(write.offset, offset);

            let status = Bytes::try_from(Packet::error(write.id, code)).unwrap();
            server.write_all(&status).await.unwrap();
        }

        assert_eq!(accepted.await.unwrap().status_code, StatusCode::Ok);
        assert!(matches!(
            rejected.await,
            Err(Error::Status(status)) if status.status_code == StatusCode::Failure
        ));
    }
    #[tokio::test]
    async fn timeout_skips_time_in_write_queue() {
        let (client, mut server) = tokio::io::duplex(64);
        let session = RawSftpSession::new(client);
        session.set_timeout(1);

        let (version, _) = tokio::join!(session.init(), async {
            read_packet(&mut server, 1024).await.unwrap();
            let version = Bytes::try_from(Packet::Version(Version::new())).unwrap();
            server.write_all(&version).await.unwrap();
        });
        version.unwrap();

        let mut writes: Vec<_> = (0..6)
            .map(|_| session.write_nowait("handle", 0, b"foo").unwrap())
            .collect();

        // Each packet is answered at once, but the queue is written longer than the timeout.
        let (last, _) = tokio::join!(writes.pop().unwrap(), async {
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let mut bytes = read_packet(&mut server, 1024).await.unwrap();
                let id = Packet::try_from(&mut bytes).unwrap().get_request_id();
                let status = Bytes::try_from(Packet::error(id, StatusCode::Ok)).unwrap();
                server.write_all(&status).await.unwrap();
            }
        });
        assert!(last.is_ok());
    }
}
