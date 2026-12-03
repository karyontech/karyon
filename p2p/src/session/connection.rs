use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use async_trait::async_trait;
use log::debug;

use karyon_core::{
    async_runtime::Executor,
    async_util::{AsyncQueue, AsyncQueueRef, TaskGroup, TaskResult},
};
use karyon_net::{FramedReader, FramedWriter};

#[cfg(feature = "quic")]
use karyon_core::async_runtime::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "quic")]
use karyon_net::{StreamMux, framed, quic::QuicConn};

#[cfg(feature = "quic")]
use crate::{conn_direction::ConnDirection, message::StreamInit, util::encode};

use crate::{
    Error, Result,
    codec::PeerNetMsgCodec,
    message::{PeerNetCmd, PeerNetMsg, ProtocolMsg, ShutdownMsg},
    protocol::{ProtocolEvent, ProtocolID},
    queued_conn::QueuedConn,
    util::decode,
};

const SEND_QUEUE_SIZE: usize = 128;
const RECV_QUEUE_SIZE: usize = 128;

/// `Arc` reference to a `Wire`.
pub(crate) type WireRef = Arc<dyn Wire>;

/// Per-peer wire abstraction. Hides single-pipe (TCP/TLS) vs.
/// stream-mux (QUIC) framing from the layers above.
#[async_trait]
pub(crate) trait Wire: Send + Sync {
    /// Send pre-encoded payload bytes for `proto_id`. Waits while the
    /// send queue is full.
    async fn send(&self, proto_id: &ProtocolID, payload: Vec<u8>) -> Result<()>;
    /// Like `send`, but waits at most `timeout` for space in the send
    /// queue, then returns `Error::Timeout`.
    async fn send_with_timeout(
        &self,
        proto_id: &ProtocolID,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<()>;
    /// Pop the next event for `proto_id`. Blocks until a message
    /// arrives or shutdown is broadcast.
    async fn recv(&self, proto_id: &ProtocolID) -> Result<ProtocolEvent>;
    /// Graceful close. Pushes Shutdown to every recv queue and signals
    /// the wire (transport-specific). Waits while a queue is full.
    async fn shutdown(&self) -> Result<()>;
    /// Like `shutdown`, but gives up after `timeout`. The session's tasks
    /// are cancelled right after, so a skipped queue does not matter.
    async fn shutdown_with_timeout(&self, timeout: Duration) -> Result<()>;
    /// Waits until the connection closes and returns why: a read error,
    /// a bad message, or the remote's Shutdown.
    async fn closed(&self) -> Error;
    /// Opens what must be opened with the remote before the protocols
    /// run, and starts its reader and writer tasks. Called once by
    /// `PeerSession::run`. Only QUIC has such a step.
    async fn setup(&self, _task_group: &TaskGroup) -> Result<()> {
        Ok(())
    }
}

/// Build the right `Wire` for the post-handshake `QueuedConn`.
/// Picks `MuxConnection` when QUIC is in use, `SingleConnection` otherwise.
/// Only negotiated protocols get a recv queue, so a message for any other
/// protocol is a protocol violation.
///
/// Never waits for the remote; see `Wire::setup`.
pub(crate) fn from_queued(
    queued: QueuedConn,
    negotiated: &HashSet<ProtocolID>,
    task_group: &TaskGroup,
) -> Result<WireRef> {
    #[cfg(feature = "quic")]
    if queued.quic_conn.is_some() {
        let conn = MuxConnection::from_queued(queued, negotiated, task_group)?;
        return Ok(Arc::new(conn) as WireRef);
    }

    let conn = SingleConnection::from_queued(queued, negotiated, task_group);
    Ok(Arc::new(conn))
}

/// TCP / TLS path: one shared writer drains `send_queue`; a single
/// reader demuxes incoming `PeerNetMsg`s into the matching `recv_queues`.
pub(crate) struct SingleConnection {
    send_queue: AsyncQueueRef<PeerNetMsg>,
    recv_queues: HashMap<ProtocolID, AsyncQueueRef<ProtocolEvent>>,
    executor: Executor,
    /// The reader sends why the connection closed; see `Wire::closed`.
    closed_rx: Receiver<Error>,
}

impl SingleConnection {
    /// Spawn the writer + demux reader and return the connection.
    pub(crate) fn from_queued(
        queued: QueuedConn,
        negotiated: &HashSet<ProtocolID>,
        task_group: &TaskGroup,
    ) -> Self {
        let send_queue = AsyncQueue::new(SEND_QUEUE_SIZE);
        let recv_queues = build_recv_queues(negotiated);
        let (closed_tx, closed_rx) = async_channel::bounded(1);

        spawn_writer_task(task_group, queued.writer, send_queue.clone());
        let reader = demux_reader(queued.reader, recv_queues.clone());
        spawn_reader(task_group, reader, closed_tx);

        Self {
            send_queue,
            recv_queues,
            executor: task_group.executor().clone(),
            closed_rx,
        }
    }
}

#[async_trait]
impl Wire for SingleConnection {
    async fn send(&self, proto_id: &ProtocolID, payload: Vec<u8>) -> Result<()> {
        let msg = protocol_msg(proto_id, payload)?;
        self.send_queue.push(msg).await;
        Ok(())
    }

    async fn send_with_timeout(
        &self,
        proto_id: &ProtocolID,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<()> {
        self.executor
            .timeout(timeout, self.send(proto_id, payload))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn recv(&self, proto_id: &ProtocolID) -> Result<ProtocolEvent> {
        match self.recv_queues.get(proto_id) {
            Some(q) => Ok(q.recv().await),
            None => Err(Error::UnsupportedProtocol(proto_id.clone())),
        }
    }

    async fn shutdown(&self) -> Result<()> {
        let m = PeerNetMsg::new(PeerNetCmd::Shutdown, ShutdownMsg(0))?;
        self.send_queue.push(m).await;
        broadcast_shutdown(&self.recv_queues).await;
        Ok(())
    }

    async fn shutdown_with_timeout(&self, timeout: Duration) -> Result<()> {
        // Best effort: a full queue means the peer is not reading anyway.
        let _ = self.executor.timeout(timeout, self.shutdown()).await;
        Ok(())
    }

    async fn closed(&self) -> Error {
        match self.closed_rx.recv().await {
            Ok(err) => err,
            Err(err) => err.into(),
        }
    }
}

/// QUIC path: one stream per protocol, each with its own writer task.
/// `send_queues` and `recv_queues` are keyed by protocol id.
#[cfg(feature = "quic")]
pub(crate) struct MuxConnection {
    send_queues: HashMap<ProtocolID, AsyncQueueRef<PeerNetMsg>>,
    recv_queues: HashMap<ProtocolID, AsyncQueueRef<ProtocolEvent>>,
    quic_conn: QuicConn,
    direction: ConnDirection,
    executor: Executor,
    /// Given to each stream reader in `setup`; see `Wire::closed`.
    closed_tx: Sender<Error>,
    closed_rx: Receiver<Error>,
}

#[cfg(feature = "quic")]
impl MuxConnection {
    /// Create the queues of every negotiated protocol. The streams are
    /// opened later by `setup`; until then messages wait in the queues.
    pub(crate) fn from_queued(
        queued: QueuedConn,
        negotiated: &HashSet<ProtocolID>,
        task_group: &TaskGroup,
    ) -> Result<Self> {
        let quic_conn = queued
            .quic_conn
            .ok_or_else(|| Error::InvalidMsg("MuxConnection requires a QUIC conn".into()))?;

        let send_queues = negotiated
            .iter()
            .map(|id| (id.clone(), AsyncQueue::new(SEND_QUEUE_SIZE)))
            .collect();

        let (closed_tx, closed_rx) = async_channel::bounded(1);

        Ok(Self {
            send_queues,
            recv_queues: build_recv_queues(negotiated),
            quic_conn,
            direction: queued.direction,
            executor: task_group.executor().clone(),
            closed_tx,
            closed_rx,
        })
    }
}

#[cfg(feature = "quic")]
#[async_trait]
impl Wire for MuxConnection {
    async fn send(&self, proto_id: &ProtocolID, payload: Vec<u8>) -> Result<()> {
        let q = self
            .send_queues
            .get(proto_id)
            .ok_or_else(|| Error::UnsupportedProtocol(proto_id.clone()))?;
        let msg = protocol_msg(proto_id, payload)?;
        q.push(msg).await;
        Ok(())
    }

    async fn send_with_timeout(
        &self,
        proto_id: &ProtocolID,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<()> {
        self.executor
            .timeout(timeout, self.send(proto_id, payload))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn recv(&self, proto_id: &ProtocolID) -> Result<ProtocolEvent> {
        match self.recv_queues.get(proto_id) {
            Some(q) => Ok(q.recv().await),
            None => Err(Error::UnsupportedProtocol(proto_id.clone())),
        }
    }

    async fn shutdown(&self) -> Result<()> {
        self.quic_conn.close(0, b"shutdown");
        broadcast_shutdown(&self.recv_queues).await;
        Ok(())
    }

    async fn shutdown_with_timeout(&self, timeout: Duration) -> Result<()> {
        // Best effort: a full queue means its protocol is not reading.
        let _ = self.executor.timeout(timeout, self.shutdown()).await;
        Ok(())
    }

    async fn closed(&self) -> Error {
        match self.closed_rx.recv().await {
            Ok(err) => err,
            Err(err) => err.into(),
        }
    }

    /// Open / accept one QUIC stream per negotiated protocol and spawn a
    /// reader and a writer task for each.
    async fn setup(&self, task_group: &TaskGroup) -> Result<()> {
        let negotiated: HashSet<ProtocolID> = self.send_queues.keys().cloned().collect();
        let streams = setup_quic_streams(&self.quic_conn, &self.direction, &negotiated).await?;

        for stream in streams {
            let queues = (
                self.send_queues.get(&stream.proto_id),
                self.recv_queues.get(&stream.proto_id),
            );
            // `setup_quic_streams` only returns negotiated protocols.
            let (Some(q_send), Some(q_recv)) = queues else {
                continue;
            };
            spawn_writer_task(task_group, stream.writer, q_send.clone());
            let reader = quic_reader(stream.reader, q_recv.clone());
            spawn_reader(task_group, reader, self.closed_tx.clone());
        }
        Ok(())
    }
}

/// One QUIC protocol stream's halves, returned from `setup_quic_streams`.
#[cfg(feature = "quic")]
struct MuxStream {
    proto_id: ProtocolID,
    reader: FramedReader<PeerNetMsgCodec>,
    writer: FramedWriter<PeerNetMsgCodec>,
}

/// Spawn a task that drains `queue` into `writer`. Exits when the
/// writer fails (peer hung up).
fn spawn_writer_task(
    task_group: &TaskGroup,
    mut writer: FramedWriter<PeerNetMsgCodec>,
    queue: AsyncQueueRef<PeerNetMsg>,
) {
    task_group.spawn_then(
        async move {
            loop {
                let msg = queue.recv().await;
                if writer.send_msg(msg).await.is_err() {
                    break;
                }
            }
            Ok::<(), Error>(())
        },
        |res: TaskResult<Result<()>>| async move {
            debug!("Peer writer task ended: {res}");
        },
    );
}

/// Spawn a reader task. The error it ends with is why the connection
/// closed: it goes to `closed_tx` for `Wire::closed`.
fn spawn_reader<F>(task_group: &TaskGroup, reader: F, closed_tx: Sender<Error>)
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    task_group.spawn_then(reader, |res: TaskResult<Result<()>>| async move {
        debug!("Peer reader task ended: {res}");
        if let TaskResult::Completed(Err(err)) = res {
            let _ = closed_tx.try_send(err);
        }
    });
}

/// The single-pipe reader. Reads `PeerNetMsg`s and routes `Protocol`
/// payloads into the matching recv queue. Ends with a read error,
/// Shutdown or a protocol violation.
async fn demux_reader(
    mut reader: FramedReader<PeerNetMsgCodec>,
    recv_queues: HashMap<ProtocolID, AsyncQueueRef<ProtocolEvent>>,
) -> Result<()> {
    loop {
        let msg = reader.recv_msg().await?;
        match msg.header.command {
            PeerNetCmd::Protocol => {
                let (proto_msg, _): (ProtocolMsg, _) = decode(&msg.payload)?;
                let Some(q) = recv_queues.get(&proto_msg.protocol_id) else {
                    // Not negotiated with this peer.
                    return Err(Error::UnsupportedProtocol(proto_msg.protocol_id));
                };
                q.push(ProtocolEvent::Message(proto_msg.payload)).await;
            }
            PeerNetCmd::Shutdown => return Err(Error::PeerShutdown),
            command => {
                return Err(Error::InvalidMsg(format!("Unexpected msg {command:?}")));
            }
        }
    }
}

/// A per-stream QUIC reader. The stream is already keyed by protocol
/// id, so messages go straight into `recv_queue`. Ends like the TCP
/// reader.
#[cfg(feature = "quic")]
async fn quic_reader(
    mut reader: FramedReader<PeerNetMsgCodec>,
    recv_queue: AsyncQueueRef<ProtocolEvent>,
) -> Result<()> {
    loop {
        let msg = reader.recv_msg().await?;
        match msg.header.command {
            PeerNetCmd::Protocol => {
                let (proto_msg, _): (ProtocolMsg, _) = decode(&msg.payload)?;
                recv_queue
                    .push(ProtocolEvent::Message(proto_msg.payload))
                    .await;
            }
            PeerNetCmd::Shutdown => return Err(Error::PeerShutdown),
            command => {
                return Err(Error::InvalidMsg(format!("Unexpected msg {command:?}")));
            }
        }
    }
}

/// Open / accept one QUIC stream per negotiated protocol and return
/// the reader/writer halves of each.
#[cfg(feature = "quic")]
async fn setup_quic_streams(
    quic_conn: &QuicConn,
    direction: &ConnDirection,
    negotiated: &HashSet<ProtocolID>,
) -> Result<Vec<MuxStream>> {
    let mut streams: Vec<MuxStream> = Vec::new();

    match direction {
        ConnDirection::Outbound => {
            for proto_id in negotiated.iter() {
                let mut stream = quic_conn.open_stream().await?;

                let init = StreamInit {
                    protocol_id: proto_id.clone(),
                };
                let encoded = encode(&init)?;
                // Length-prefix the header so the reader takes exactly these
                // bytes and leaves the protocol messages after it untouched.
                let len = u16::try_from(encoded.len())
                    .map_err(|_| Error::InvalidMsg("StreamInit too large".into()))?;
                stream.write_all(&encode(&len)?).await?;
                stream.write_all(&encoded).await?;
                stream.flush().await?;

                let conn = framed(stream, PeerNetMsgCodec::new());
                let (reader, writer) = conn.split();

                streams.push(MuxStream {
                    proto_id: proto_id.clone(),
                    reader,
                    writer,
                });
            }
        }
        ConnDirection::Inbound => {
            let expected = negotiated.len();
            let mut received = 0;

            while received < expected {
                let mut stream = quic_conn.accept_stream().await?;

                let mut len_buf = [0u8; 2];
                stream.read_exact(&mut len_buf).await?;
                let (len, _): (u16, _) = decode(&len_buf)?;
                let mut header_buf = vec![0u8; usize::from(len)];
                stream.read_exact(&mut header_buf).await?;

                let (init, _): (StreamInit, _) = decode(&header_buf)?;

                // Both sides negotiated the same set, so this is a violation.
                if !negotiated.contains(&init.protocol_id) {
                    return Err(Error::UnsupportedProtocol(init.protocol_id));
                }
                // One stream per protocol: a second one would get a second
                // writer on the same queue.
                if streams.iter().any(|s| s.proto_id == init.protocol_id) {
                    return Err(Error::InvalidMsg("Duplicate protocol stream".into()));
                }

                let conn = framed(stream, PeerNetMsgCodec::new());
                let (reader, writer) = conn.split();

                streams.push(MuxStream {
                    proto_id: init.protocol_id,
                    reader,
                    writer,
                });

                received += 1;
            }
        }
    }

    Ok(streams)
}

/// One bounded recv queue per protocol id.
fn build_recv_queues(
    proto_ids: &HashSet<ProtocolID>,
) -> HashMap<ProtocolID, AsyncQueueRef<ProtocolEvent>> {
    proto_ids
        .iter()
        .map(|id| (id.clone(), AsyncQueue::new(RECV_QUEUE_SIZE)))
        .collect()
}

/// Push `ProtocolEvent::Shutdown` into every recv queue, waking
/// blocked `recv` callers.
async fn broadcast_shutdown(queues: &HashMap<ProtocolID, AsyncQueueRef<ProtocolEvent>>) {
    for q in queues.values() {
        q.push(ProtocolEvent::Shutdown).await;
    }
}

/// Wrap `payload` in a `Protocol` `PeerNetMsg` for `proto_id`.
fn protocol_msg(proto_id: &ProtocolID, payload: Vec<u8>) -> Result<PeerNetMsg> {
    let proto_msg = ProtocolMsg {
        protocol_id: proto_id.clone(),
        payload,
    };
    PeerNetMsg::new(PeerNetCmd::Protocol, &proto_msg)
}
