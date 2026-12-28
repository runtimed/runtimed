//! The ZeroMQ sockets of the Jupyter channels.
//!
//! These types hide the transport crate, so that replacing or upgrading it is
//! not a breaking change here. A message is a list of frames.
//!
//! All sockets run on one background thread per process, which the first one
//! starts. The caller needs no particular async runtime.
use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::pin::pin;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use bytes::Bytes;
use futures::future::{select, Either};
use omq_tokio::{Context, Error, Message, Options, ReconnectPolicy, SocketType};
use uuid::Uuid;

use crate::error::ZmqError;
use crate::{Result, RuntimeError};

/// How long a client waits for the kernel to bind its socket.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a closed socket keeps sending what is queued. As in `jupyter_client`.
const LINGER: Duration = Duration::from_secs(1);

/// Messages that wait on either side of a slow peer. At ZeroMQ's usual 1000,
/// a cell with much output loses some of it, or its final `idle` status.
const QUEUED_MESSAGES: u32 = 100_000;

static CONTEXT: LazyLock<Context> = LazyLock::new(|| Context::with_name("jupyter"));

fn open(socket_type: SocketType, options: Options) -> omq_tokio::Socket {
    let options = options
        .linger(LINGER)
        .send_hwm(QUEUED_MESSAGES)
        .recv_hwm(QUEUED_MESSAGES)
        // Each buffer of a message is a part of its own.
        .max_message_parts(None)
        .reconnect(ReconnectPolicy::Exponential {
            min: Duration::from_millis(50),
            max: Duration::from_secs(1),
        });

    CONTEXT.socket(socket_type, options)
}

async fn bind(socket: &omq_tokio::Socket, endpoint: &str) -> Result<()> {
    socket.bind(endpoint).await.map_err(transport_error)?;
    Ok(())
}

/// Connects and waits until the peer is there.
async fn connect(socket: &omq_tokio::Socket, endpoint: &str) -> Result<()> {
    socket.connect(endpoint).await.map_err(transport_error)?;

    match socket.wait_connected(1, CONNECT_TIMEOUT).await {
        Ok(_) => Ok(()),
        Err(Error::Timeout) => Err(ZmqError::ConnectTimeout(CONNECT_TIMEOUT).into()),
        Err(error) => Err(transport_error(error)),
    }
}

fn transport_error(error: Error) -> RuntimeError {
    let error = match error {
        // A ROUTER has no connection with the identity of the message.
        Error::Unroutable => ZmqError::NotConnected,
        error => ZmqError::Transport(Box::new(error)),
    };
    error.into()
}

async fn send(socket: &omq_tokio::Socket, frames: Vec<Bytes>) -> Result<()> {
    socket
        .send(Message::multipart(frames))
        .await
        .map_err(transport_error)
}

/// A client socket that sends only while the kernel is connected.
struct Client {
    socket: omq_tokio::Socket,
    /// The generation of the connections that last had a live one. Asking for
    /// the connections takes a round trip to the background thread.
    connected_at: Option<u64>,
}

impl Client {
    fn new(socket: omq_tokio::Socket) -> Self {
        Self {
            socket,
            connected_at: None,
        }
    }
}

impl Deref for Client {
    type Target = omq_tokio::Socket;

    fn deref(&self) -> &omq_tokio::Socket {
        &self.socket
    }
}

/// Fails if the kernel is gone. OMQ would keep the message for the next kernel
/// at the same address.
async fn send_connected(client: &mut Client, frames: Vec<Bytes>) -> Result<()> {
    let generation = client.connections_generation();

    if client.connected_at != Some(generation) {
        if live_connection(client).await?.is_none() {
            return Err(ZmqError::NotConnected.into());
        }
        client.connected_at = Some(generation);
    }
    send(client, frames).await
}

async fn recv(socket: &omq_tokio::Socket) -> Result<Vec<Bytes>> {
    let message = socket.recv().await.map_err(transport_error)?;
    Ok(message.iter().collect())
}

/// The connection of a client socket, which has one at most.
async fn live_connection(socket: &omq_tokio::Socket) -> Result<Option<u64>> {
    let connections = socket.connections().await.map_err(transport_error)?;

    Ok(connections
        .iter()
        .find(|connection| !connection.ended)
        .map(|connection| connection.connection_id))
}

/// Returns once the connection `id` has ended.
async fn connection_ended(socket: &omq_tokio::Socket, id: u64) -> Result<()> {
    loop {
        let seen = socket.connections_generation();
        if live_connection(socket).await? != Some(id) {
            return Ok(());
        }
        socket
            .connections_changed(seen)
            .await
            .map_err(transport_error)?;
    }
}

mod sealed {
    pub trait Sealed: Send {
        fn transport(&self) -> &omq_tokio::Socket;
    }
}

/// A socket, or one half of a split one.
pub trait Socket: sealed::Sealed {
    /// Closes the socket, after sending what is queued for up to a second.
    ///
    /// Dropping the socket sends the queue too, but in the background. Use this
    /// before the process exits. It also closes the other half of a split socket.
    fn close(self) -> impl Future<Output = Result<()>> + Send
    where
        Self: Sized,
    {
        let socket = self.transport().clone();
        async move { socket.close().await.map_err(transport_error) }
    }
}

/// A socket that sends messages.
pub trait SocketSend: Socket {
    /// Queues a message, given as its frames.
    fn send(&mut self, frames: Vec<Bytes>) -> impl Future<Output = Result<()>> + Send;
}

/// A socket that receives messages.
pub trait SocketRecv: Socket {
    /// Receives the frames of a message. Waits when no peer is connected.
    ///
    /// Cancelling it loses no message.
    fn recv(&mut self) -> impl Future<Output = Result<Vec<Bytes>>> + Send;
}

macro_rules! socket_types {
    ($($(#[$attribute:meta])* $name:ident($inner:ty) $(send($send:ident))? $(recv($recv:ident))?;)*) => {$(
        $(#[$attribute])*
        pub struct $name($inner);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }

        impl sealed::Sealed for $name {
            fn transport(&self) -> &omq_tokio::Socket {
                &self.0
            }
        }

        impl Socket for $name {}

        $(impl SocketSend for $name {
            async fn send(&mut self, frames: Vec<Bytes>) -> Result<()> {
                $send(&mut self.0, frames).await
            }
        })?

        $(impl SocketRecv for $name {
            async fn recv(&mut self) -> Result<Vec<Bytes>> {
                $recv(&self.0).await
            }
        })?
    )*};
}

socket_types! {
    /// The kernel side of IOPub.
    PubSocket(omq_tokio::Socket) send(send);
    /// The kernel side of IOPub that also receives the subscriptions (JEP 65).
    XPubSocket(omq_tokio::Socket) send(send) recv(recv);
    /// The client side of IOPub.
    SubSocket(omq_tokio::Socket) recv(recv);
    /// The kernel side of Shell, Control and Stdin. The first frames of a
    /// message are the identity of its client.
    RouterSocket(omq_tokio::Socket) send(send) recv(recv);
    /// The send half of a [`RouterSocket`].
    #[derive(Clone)]
    RouterSendHalf(omq_tokio::Socket) send(send);
    /// The receive half of a [`RouterSocket`].
    RouterRecvHalf(omq_tokio::Socket) recv(recv);
    /// The client side of Shell, Control and Stdin. Sending fails while the
    /// kernel is not connected.
    DealerSocket(Client) send(send_connected) recv(recv);
    /// The send half of a [`DealerSocket`].
    DealerSendHalf(Client) send(send_connected);
    /// The receive half of a [`DealerSocket`].
    DealerRecvHalf(omq_tokio::Socket) recv(recv);
    /// The kernel side of Heartbeat.
    RepSocket(omq_tokio::Socket) send(send) recv(recv);
}

impl PubSocket {
    pub(crate) async fn bind(endpoint: &str) -> Result<Self> {
        let socket = open(SocketType::Pub, Options::default());
        bind(&socket, endpoint).await?;
        Ok(Self(socket))
    }
}

impl XPubSocket {
    pub(crate) async fn bind(endpoint: &str) -> Result<Self> {
        // Otherwise only the first client that subscribes to a topic is reported.
        let options = Options::default().xpub_verbose(true);
        let socket = open(SocketType::XPub, options);
        bind(&socket, endpoint).await?;
        Ok(Self(socket))
    }
}

impl SubSocket {
    pub(crate) async fn connect(endpoint: &str, topic: &str) -> Result<Self> {
        let socket = open(SocketType::Sub, Options::default());
        socket
            .subscribe(topic.to_owned())
            .await
            .map_err(transport_error)?;
        connect(&socket, endpoint).await?;
        Ok(Self(socket))
    }
}

impl RouterSocket {
    pub(crate) async fn bind(endpoint: &str) -> Result<Self> {
        // Report a client that is gone, instead of dropping the message.
        let options = Options::default().router_mandatory(true);
        let socket = open(SocketType::Router, options);
        bind(&socket, endpoint).await?;
        Ok(Self(socket))
    }

    /// Splits the socket, so that two tasks can send and receive.
    ///
    /// It stays open until both halves are dropped.
    pub fn split(self) -> (RouterSendHalf, RouterRecvHalf) {
        (RouterSendHalf(self.0.clone()), RouterRecvHalf(self.0))
    }
}

impl DealerSocket {
    pub(crate) async fn connect(endpoint: &str, identity: Option<PeerIdentity>) -> Result<Self> {
        let mut options = Options::default();
        if let Some(identity) = identity {
            options = options.identity(identity);
        }
        let socket = open(SocketType::Dealer, options);
        connect(&socket, endpoint).await?;
        Ok(Self(Client::new(socket)))
    }

    /// Splits the socket, so that two tasks can send and receive.
    ///
    /// It stays open until both halves are dropped.
    pub fn split(self) -> (DealerSendHalf, DealerRecvHalf) {
        let receiver = DealerRecvHalf(self.0.socket.clone());
        (DealerSendHalf(self.0), receiver)
    }
}

impl RepSocket {
    pub(crate) async fn bind(endpoint: &str) -> Result<Self> {
        let socket = open(SocketType::Rep, Options::default());
        bind(&socket, endpoint).await?;
        Ok(Self(socket))
    }
}

/// The client side of Heartbeat.
///
/// A DEALER, not a REQ: that one refuses to send again after a ping that got
/// no answer.
pub(crate) struct PingSocket {
    socket: omq_tokio::Socket,
    /// The connection that owes an answer.
    unanswered: Option<u64>,
}

impl PingSocket {
    pub(crate) async fn connect(endpoint: &str) -> Result<Self> {
        let socket = open(SocketType::Dealer, Options::default());
        connect(&socket, endpoint).await?;
        Ok(Self {
            socket,
            unanswered: None,
        })
    }

    /// Waits for the kernel's answer. Fails if the kernel is gone, or goes away.
    pub(crate) async fn ping(&mut self) -> Result<()> {
        let Some(connection) = live_connection(&self.socket).await? else {
            return Err(ZmqError::NotConnected.into());
        };

        // After a ping that was cancelled, wait on for its answer.
        if self.unanswered != Some(connection) {
            while self.socket.try_recv().is_ok() {}

            // A REP expects the empty frame that a REQ adds.
            let ping = vec![Bytes::new(), Bytes::from_static(b"ping")];
            send(&self.socket, ping).await?;
            self.unanswered = Some(connection);
        }

        let answer = pin!(recv(&self.socket));
        let ended = pin!(connection_ended(&self.socket, connection));
        let answered = match select(answer, ended).await {
            Either::Left((answer, _)) => answer.map(drop),
            Either::Right((ended, _)) => ended.and(Err(ZmqError::NotConnected.into())),
        };
        self.unanswered = None;

        answered
    }
}

/// The identity that a client socket gives a kernel, 1 to 255 bytes.
///
/// The kernel sends the replies for a client to its identity. See
/// [`peer_identity_for_session`](crate::peer_identity_for_session).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerIdentity(Bytes);

impl PeerIdentity {
    pub const MAX_LENGTH: usize = 255;

    /// Creates a random identity.
    pub fn new() -> Self {
        Self(Uuid::new_v4().simple().to_string().into())
    }
}

impl Default for PeerIdentity {
    fn default() -> Self {
        Self::new()
    }
}

impl AsRef<[u8]> for PeerIdentity {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Deref for PeerIdentity {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

/// Empty data gives a random identity.
impl TryFrom<Bytes> for PeerIdentity {
    type Error = RuntimeError;

    fn try_from(data: Bytes) -> Result<Self> {
        match data.len() {
            0 => Ok(Self::new()),
            1..=Self::MAX_LENGTH => Ok(Self(data)),
            _ => Err(ZmqError::PeerIdentity.into()),
        }
    }
}

impl TryFrom<&[u8]> for PeerIdentity {
    type Error = RuntimeError;

    fn try_from(data: &[u8]) -> Result<Self> {
        Bytes::copy_from_slice(data).try_into()
    }
}

impl TryFrom<Vec<u8>> for PeerIdentity {
    type Error = RuntimeError;

    fn try_from(data: Vec<u8>) -> Result<Self> {
        Bytes::from(data).try_into()
    }
}

impl FromStr for PeerIdentity {
    type Err = RuntimeError;

    fn from_str(identity: &str) -> Result<Self> {
        identity.as_bytes().try_into()
    }
}

impl From<PeerIdentity> for Bytes {
    fn from(identity: PeerIdentity) -> Self {
        identity.0
    }
}

impl From<PeerIdentity> for Vec<u8> {
    fn from(identity: PeerIdentity) -> Self {
        identity.0.to_vec()
    }
}
