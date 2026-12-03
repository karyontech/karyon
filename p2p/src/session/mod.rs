mod connection;
mod info;

use std::{sync::Arc, time::Duration};

use async_channel::{Receiver, Sender};
use log::{debug, error, trace};

use karyon_core::{
    async_runtime::Executor,
    async_util::{Either, TaskGroup, TaskGroupRef, TaskResult, select},
};

use crate::{
    Error, Result,
    protocol::{Broadcaster, PeerConn, ProtocolEvent, ProtocolID, ResolvedProtocol},
    queued_conn::QueuedConn,
};

use connection::WireRef;

pub use info::{SessionInfo, SessionInfoRef};

/// `Arc` reference to a `PeerSession`.
pub(crate) type PeerSessionRef = Arc<PeerSession>;

/// One admitted connection to a peer, from the handshake until it stops:
/// the wire and its tasks. The PeerPool runs it and `Sessions` keeps it;
/// every `PeerConn` holds a `Weak` to it. Only the session stops itself: the wire
/// readers, the protocols and the sends report to it.
pub(crate) struct PeerSession {
    pub(crate) info: SessionInfoRef,
    /// Unique per connection in the pool. A peer that reconnects or whose
    /// connection is replaced gets a new one, while the id stays the same.
    pub(crate) conn_id: u64,
    /// From the handshake, the same on both nodes. Picks which of two
    /// connections to the same peer stays (see `Sessions::insert`).
    pub(crate) conn_key: u64,
    /// Hides the wire shape (single framed pipe vs. per-protocol streams).
    wire: WireRef,
    /// Max wait on a full send queue, see `Config::send_timeout`.
    send_timeout: Duration,
    /// Session tasks send the reason the session must stop. `run` waits on
    /// `stop_rx` and returns it.
    stop_tx: Sender<Result<()>>,
    stop_rx: Receiver<Result<()>>,
    /// The wire and protocol tasks of this session only.
    task_group: TaskGroupRef,
}

impl PeerSession {
    /// Builds the session and its wire. Does not wait for the remote.
    pub(crate) fn new(
        info: SessionInfoRef,
        conn: QueuedConn,
        conn_id: u64,
        conn_key: u64,
        send_timeout: Duration,
        executor: Executor,
    ) -> Result<PeerSessionRef> {
        let task_group = Arc::new(TaskGroup::with_executor(executor));
        let (stop_tx, stop_rx) = async_channel::bounded::<Result<()>>(1);
        let wire = connection::from_queued(conn, &info.negotiated, &task_group)?;

        Ok(Arc::new(Self {
            info,
            conn_id,
            conn_key,
            wire,
            send_timeout,
            stop_tx,
            stop_rx,
            task_group,
        }))
    }

    /// Sets up the wire, starts the protocols and waits for the reason to
    /// stop. The pool stops the session once this returns.
    pub(crate) async fn run(
        self: &PeerSessionRef,
        protocols: Vec<ResolvedProtocol>,
        broadcaster: Broadcaster,
        setup_timeout: Duration,
    ) -> Result<()> {
        // QUIC opens its protocol streams here. A peer that does not open
        // them in time is stopped, like on any other connection error.
        let setup = self.wire.setup(&self.task_group);
        self.task_group
            .executor()
            .timeout(setup_timeout, setup)
            .await??;

        for (proto_id, constructor) in protocols {
            trace!("peer {} run protocol {proto_id}", self.info.id);
            let peer_conn = PeerConn::new(
                self.info.clone(),
                Arc::downgrade(self),
                proto_id.clone(),
                broadcaster.clone(),
            );
            let protocol = constructor(peer_conn);

            let on_end = {
                let stop_tx = self.stop_tx.clone();
                |result: TaskResult<Result<()>>| async move {
                    if let TaskResult::Completed(res) = result {
                        if res.is_err() {
                            error!("protocol {proto_id} stopped");
                        }
                        let _ = stop_tx.try_send(res);
                    }
                }
            };
            self.task_group.spawn_then(protocol.start(), on_end);
        }

        // Stop on the first reason: from the session itself, or the wire
        // closing.
        match select(self.stop_rx.recv(), self.wire.closed()).await {
            Either::Left(res) => res?,
            Either::Right(err) => Err(err),
        }
    }

    /// Sends on the wire. A send that times out on a full queue stops
    /// the session.
    pub(crate) async fn send(&self, proto_id: &ProtocolID, msg: Vec<u8>) -> Result<()> {
        let res = self
            .wire
            .send_with_timeout(proto_id, msg, self.send_timeout)
            .await;
        if let Err(Error::Timeout) = res {
            debug!("Peer send queue full, stopping the peer");
            let _ = self.stop_tx.try_send(Err(Error::Timeout));
        }
        res
    }

    /// Pops the next event for `proto_id` from the wire.
    pub(crate) async fn recv(&self, proto_id: &ProtocolID) -> Result<ProtocolEvent> {
        self.wire.recv(proto_id).await
    }

    /// Closes the wire, wakes `run` and cancels the session's tasks.
    /// Call it once per session.
    pub(crate) async fn stop(&self) {
        trace!("peer {} shutting down", self.info.id);
        let _ = self.wire.shutdown_with_timeout(self.send_timeout).await;
        let _ = self.stop_tx.try_send(Ok(()));
        self.task_group.cancel().await;
    }
}
