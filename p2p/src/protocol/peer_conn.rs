use std::sync::Weak;

use crate::{
    Error, Result,
    protocol::{Broadcaster, ProtocolEvent, ProtocolID},
    session::{PeerSession, SessionInfoRef},
};

/// Per-protocol view of a peer with the protocol id baked in. Built
/// by karyon and handed to the protocol constructor. A protocol can
/// only send and receive on its own id.
pub struct PeerConn {
    info: SessionInfoRef,
    /// Weak, so a `PeerConn` kept after the peer is gone does not keep the
    /// session alive. Its calls then fail with `PeerShutdown`.
    session: Weak<PeerSession>,
    proto_id: ProtocolID,
    broadcaster: Broadcaster,
}

impl PeerConn {
    /// karyon-internal constructor. User code receives a fully-built
    /// `PeerConn` from the protocol constructor closure.
    pub(crate) fn new(
        info: SessionInfoRef,
        session: Weak<PeerSession>,
        proto_id: ProtocolID,
        broadcaster: Broadcaster,
    ) -> Self {
        Self {
            info,
            session,
            proto_id,
            broadcaster,
        }
    }

    /// Send pre-encoded payload bytes to the peer on this protocol.
    /// Waits at most `Config::send_timeout` for space in the send queue,
    /// then stops the peer and returns `Error::Timeout`. Returns
    /// `Error::PeerShutdown` once the session is gone.
    pub async fn send(&self, payload: Vec<u8>) -> Result<()> {
        let session = self.session.upgrade().ok_or(Error::PeerShutdown)?;
        session.send(&self.proto_id, payload).await
    }

    /// Receive the next message bytes. Returns `Err(PeerShutdown)`
    /// when the peer is closing -- callers can treat that as an
    /// orderly end of stream.
    pub async fn recv(&self) -> Result<Vec<u8>> {
        let session = self.session.upgrade().ok_or(Error::PeerShutdown)?;
        match session.recv(&self.proto_id).await? {
            ProtocolEvent::Message(bytes) => Ok(bytes),
            ProtocolEvent::Shutdown => Err(Error::PeerShutdown),
        }
    }

    /// Broadcast pre-encoded bytes to every connected peer on this
    /// protocol, this one included. Does nothing once the node is shut
    /// down. Waits at most `Config::send_timeout` on a peer whose send
    /// queue is full, then stops that peer.
    pub async fn broadcast(&self, payload: Vec<u8>) {
        self.broadcaster.broadcast(&self.proto_id, payload).await
    }

    /// What is known about this session with the remote peer. Cheap to
    /// clone.
    pub fn info(&self) -> &SessionInfoRef {
        &self.info
    }
}
