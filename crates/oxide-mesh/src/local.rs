//! In-process mesh built on `tokio::sync::mpsc` channels.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, RwLock};

use crate::error::{DeliveryFailure, MeshError, Result};
use crate::message::{PeerCapability, PeerId, PeerMessage};

/// Per-peer channel handle.
pub struct PeerHandle {
    /// Receiver for messages routed to this peer (Direct + Broadcast +
    /// Tasks). Tests / agents pop from here.
    pub receiver: mpsc::Receiver<PeerMessage>,
    /// Peer id.
    pub id: PeerId,
}

/// Shared handle returned by [`LocalMesh::join`]. Keeps the channel alive and
/// lets the peer publish back into the mesh.
#[derive(Clone)]
pub struct MeshHandle {
    mesh: Arc<MeshInner>,
    /// Peer id.
    pub id: PeerId,
    /// Which registration of `id` this handle belongs to; see
    /// [`MeshHandle::leave`].
    generation: u64,
}

struct MeshInner {
    peers: RwLock<HashMap<PeerId, PeerEntry>>,
    /// Source of [`PeerEntry::generation`] values.
    next_generation: AtomicU64,
    /// Fan-out deliveries that were dropped (full or closed channel).
    dropped: AtomicU64,
}

struct PeerEntry {
    sender: mpsc::Sender<PeerMessage>,
    /// Unique per registration, so a stale handle cannot remove a newer
    /// registration of the same id.
    generation: u64,
    capabilities: Vec<PeerCapability>,
    /// Topics this peer subscribes to (empty = all).
    topics: Vec<String>,
}

const CHANNEL_CAPACITY: usize = 256;

/// Default in-process mesh. Cheaply cloneable.
#[derive(Clone)]
pub struct LocalMesh {
    inner: Arc<MeshInner>,
}

impl LocalMesh {
    /// Build an empty mesh.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(MeshInner {
                peers: RwLock::new(HashMap::new()),
                next_generation: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// Number of joined peers.
    pub async fn peer_count(&self) -> usize {
        self.inner.peers.read().await.len()
    }

    /// How many fan-out deliveries ([`PeerMessage::Broadcast`],
    /// [`PeerMessage::Hello`], [`PeerMessage::Result`] and
    /// [`PeerMessage::Task`]) were dropped because a recipient's channel was
    /// full or closed, since the mesh was built.
    pub fn dropped_messages(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// Snapshot of every peer's capabilities.
    pub async fn directory(&self) -> Vec<(PeerId, Vec<PeerCapability>)> {
        self.inner
            .peers
            .read()
            .await
            .iter()
            .map(|(id, entry)| (id.clone(), entry.capabilities.clone()))
            .collect()
    }

    /// Join the mesh as `id` with the given capabilities. Returns a
    /// [`PeerHandle`] (the receiver end) and a [`MeshHandle`] used to
    /// publish.
    ///
    /// Subscribing to `topics` is optional; an empty list means "receive all
    /// broadcasts".
    pub async fn join(
        &self,
        id: impl Into<PeerId>,
        capabilities: Vec<PeerCapability>,
        topics: Vec<String>,
    ) -> Result<(PeerHandle, MeshHandle)> {
        let id: PeerId = id.into();
        let mut peers = self.inner.peers.write().await;
        Ok(self.register(&mut peers, id, capabilities, topics))
    }

    /// Join the mesh as `id`, but refuse to replace a live peer.
    ///
    /// Unlike [`LocalMesh::join`], which silently overwrites an existing
    /// entry, this returns [`MeshError::DuplicatePeer`] when `id` is already
    /// registered and its [`PeerHandle`] is still alive. An entry whose
    /// receiver has been dropped is treated as dead and replaced. Network
    /// transports use this so a remote peer cannot take over an id.
    pub async fn try_join(
        &self,
        id: impl Into<PeerId>,
        capabilities: Vec<PeerCapability>,
        topics: Vec<String>,
    ) -> Result<(PeerHandle, MeshHandle)> {
        let id: PeerId = id.into();
        let mut peers = self.inner.peers.write().await;
        if peers.get(&id).is_some_and(|e| !e.sender.is_closed()) {
            return Err(MeshError::DuplicatePeer(id));
        }
        Ok(self.register(&mut peers, id, capabilities, topics))
    }

    fn register(
        &self,
        peers: &mut HashMap<PeerId, PeerEntry>,
        id: PeerId,
        capabilities: Vec<PeerCapability>,
        topics: Vec<String>,
    ) -> (PeerHandle, MeshHandle) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let generation = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
        peers.insert(
            id.clone(),
            PeerEntry {
                sender: tx,
                generation,
                capabilities,
                topics,
            },
        );
        (
            PeerHandle {
                receiver: rx,
                id: id.clone(),
            },
            MeshHandle {
                mesh: self.inner.clone(),
                id,
                generation,
            },
        )
    }

    /// Test hook: hold the registry's read lock so a test can line up
    /// writers (joins and leaves) behind it in a known order.
    #[cfg(test)]
    pub(crate) async fn hold_registry_for_test(&self) -> impl Sized + '_ {
        self.inner.peers.read().await
    }

    /// Disconnect a peer, whichever registration of `id` is current. To
    /// remove only your own registration, use [`MeshHandle::leave`].
    pub async fn leave(&self, id: &PeerId) -> Result<()> {
        self.inner.peers.write().await.remove(id);
        Ok(())
    }
}

impl Default for LocalMesh {
    fn default() -> Self {
        Self::new()
    }
}

fn undeliverable(peer: &PeerId, err: &TrySendError<PeerMessage>) -> MeshError {
    MeshError::Undeliverable {
        peer: peer.clone(),
        reason: match err {
            TrySendError::Full(_) => DeliveryFailure::Full,
            TrySendError::Closed(_) => DeliveryFailure::Closed,
        },
    }
}

impl MeshHandle {
    /// Publish a message to whichever peers it is destined for.
    ///
    /// The message's `from` must be this handle's id; otherwise nothing is
    /// sent and [`MeshError::SenderMismatch`] is returned.
    ///
    /// Routing rules:
    /// - [`PeerMessage::Hello`] / [`PeerMessage::Result`] go to every peer
    ///   except the sender.
    /// - [`PeerMessage::Direct`] goes to `to` only.
    /// - [`PeerMessage::Broadcast`] goes to every peer subscribed to the
    ///   topic (empty subscription list = all topics).
    /// - [`PeerMessage::Task`] goes to every peer except the sender — first
    ///   to claim it wins, by convention.
    ///
    /// Delivery never waits. A [`PeerMessage::Direct`] whose recipient's
    /// channel is full or closed fails with [`MeshError::Undeliverable`].
    /// Fan-out messages are best effort: a recipient whose channel is full
    /// or closed is skipped, logged and counted in
    /// [`LocalMesh::dropped_messages`], and the others still get the
    /// message. A [`PeerMessage::Task`] that had recipients but reached none
    /// of them fails with [`MeshError::Undeliverable`] (for the first
    /// recipient that refused it), since nobody can claim it.
    pub async fn publish(&self, msg: PeerMessage) -> Result<()> {
        if msg.sender() != self.sender() {
            return Err(MeshError::SenderMismatch {
                claimed: msg.sender().clone(),
                peer: self.id.clone(),
            });
        }
        let peers = self.mesh.peers.read().await;
        if let PeerMessage::Direct { to, .. } = &msg {
            let entry = peers
                .get(to)
                .ok_or_else(|| MeshError::UnknownPeer(to.clone()))?;
            return entry
                .sender
                .try_send(msg.clone())
                .map_err(|e| undeliverable(to, &e));
        }
        let mut delivered = 0usize;
        let mut first_failure = None;
        for (id, entry) in peers.iter() {
            if id == self.sender() {
                continue;
            }
            if let PeerMessage::Broadcast { topic, .. } = &msg {
                if !entry.topics.is_empty() && !entry.topics.contains(topic) {
                    continue;
                }
            }
            match entry.sender.try_send(msg.clone()) {
                Ok(()) => delivered += 1,
                Err(e) => {
                    let err = undeliverable(id, &e);
                    self.mesh.dropped.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(from = %self.id, %err, "dropping fan-out message for peer");
                    first_failure.get_or_insert(err);
                }
            }
        }
        match first_failure {
            Some(err) if delivered == 0 && matches!(msg, PeerMessage::Task { .. }) => Err(err),
            _ => Ok(()),
        }
    }

    /// Remove this handle's registration from the mesh. A newer
    /// registration of the same id (for example a peer that reconnected) is
    /// left alone. Returns whether an entry was removed.
    pub async fn leave(&self) -> bool {
        let mut peers = self.mesh.peers.write().await;
        if peers
            .get(&self.id)
            .is_some_and(|e| e.generation == self.generation)
        {
            peers.remove(&self.id);
            true
        } else {
            false
        }
    }

    /// Sender's peer id.
    pub fn sender(&self) -> &PeerId {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn caps(name: &str) -> Vec<PeerCapability> {
        vec![PeerCapability {
            name: name.into(),
            version: None,
        }]
    }

    #[tokio::test]
    async fn join_and_leave_peers() {
        let mesh = LocalMesh::new();
        let (_h, handle_a) = mesh.join("a", caps("browser"), vec![]).await.unwrap();
        let (_h, _handle_b) = mesh.join("b", caps("mirror"), vec![]).await.unwrap();
        assert_eq!(mesh.peer_count().await, 2);
        mesh.leave(&"a".to_string()).await.unwrap();
        assert_eq!(mesh.peer_count().await, 1);
        let _ = handle_a;
    }

    #[tokio::test]
    async fn direct_message_routes_to_one_peer() {
        let mesh = LocalMesh::new();
        let (_h_a, handle_a) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (mut peer_b, _handle_b) = mesh.join("b", caps("x"), vec![]).await.unwrap();
        let (mut peer_c, _handle_c) = mesh.join("c", caps("x"), vec![]).await.unwrap();

        handle_a
            .publish(PeerMessage::direct("a", "b", json!({"hello": 1})))
            .await
            .unwrap();

        let msg = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            peer_b.receiver.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(msg.sender(), "a");

        let no_msg = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            peer_c.receiver.recv(),
        )
        .await;
        assert!(
            no_msg.is_err(),
            "peer c should not have received the direct"
        );
    }

    #[tokio::test]
    async fn broadcast_filters_by_topic() {
        let mesh = LocalMesh::new();
        let (_pa, ha) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (mut pb, _hb) = mesh
            .join("b", caps("x"), vec!["pets".into()])
            .await
            .unwrap();
        let (mut pc, _hc) = mesh
            .join("c", caps("x"), vec!["other".into()])
            .await
            .unwrap();

        ha.publish(PeerMessage::broadcast("a", "pets", json!({"id": 1})))
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), pb.receiver.recv())
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), pc.receiver.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn task_round_trip_uses_direct_or_broadcast() {
        let mesh = LocalMesh::new();
        let (_pa, ha) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (mut pb, hb) = mesh.join("b", caps("x"), vec![]).await.unwrap();
        ha.publish(PeerMessage::task("a", json!({"do": "x"})))
            .await
            .unwrap();
        let msg = pb.receiver.recv().await.unwrap();
        let task_id = match &msg {
            PeerMessage::Task { task_id, .. } => task_id.clone(),
            _ => panic!("expected task"),
        };
        hb.publish(PeerMessage::Result {
            from: "b".into(),
            task_id,
            result: json!({"ok": 1}),
            ok: true,
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn directory_lists_capabilities() {
        let mesh = LocalMesh::new();
        mesh.join("a", caps("browser"), vec![]).await.unwrap();
        mesh.join("b", caps("mirror"), vec![]).await.unwrap();
        let dir = mesh.directory().await;
        assert_eq!(dir.len(), 2);
    }

    #[tokio::test]
    async fn publish_rejects_spoofed_sender() {
        let mesh = LocalMesh::new();
        let (_pa, ha) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (_pb, _hb) = mesh.join("b", caps("x"), vec![]).await.unwrap();
        let (mut pc, _hc) = mesh.join("c", caps("x"), vec![]).await.unwrap();
        // "a" claims to be "b".
        let res = ha
            .publish(PeerMessage::direct("b", "c", json!({"forged": true})))
            .await;
        assert!(
            matches!(res, Err(MeshError::SenderMismatch { ref claimed, ref peer }) if claimed == "b" && peer == "a"),
            "spoofed sender must be rejected: {res:?}"
        );
        assert!(pc.receiver.try_recv().is_err(), "nothing may be delivered");
    }

    #[tokio::test]
    async fn direct_to_full_or_closed_channel_is_an_error() {
        let mesh = LocalMesh::new();
        let (_pa, ha) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (pb, _hb) = mesh.join("b", caps("x"), vec![]).await.unwrap();
        for i in 0..CHANNEL_CAPACITY {
            ha.publish(PeerMessage::direct("a", "b", json!(i)))
                .await
                .unwrap();
        }
        let res = ha
            .publish(PeerMessage::direct("a", "b", json!("one too many")))
            .await;
        assert!(
            matches!(res, Err(MeshError::Undeliverable { ref peer, reason: DeliveryFailure::Full }) if peer == "b"),
            "full channel must surface an error: {res:?}"
        );
        drop(pb);
        let res = ha
            .publish(PeerMessage::direct("a", "b", json!("gone")))
            .await;
        assert!(
            matches!(
                res,
                Err(MeshError::Undeliverable {
                    reason: DeliveryFailure::Closed,
                    ..
                })
            ),
            "closed channel must surface an error: {res:?}"
        );
    }

    #[tokio::test]
    async fn fan_out_skips_and_counts_full_peers() {
        let mesh = LocalMesh::new();
        let (_pa, ha) = mesh.join("a", caps("x"), vec![]).await.unwrap();
        let (_pb, _hb) = mesh.join("b", caps("x"), vec![]).await.unwrap();
        let (mut pc, _hc) = mesh.join("c", caps("x"), vec![]).await.unwrap();
        for i in 0..CHANNEL_CAPACITY {
            ha.publish(PeerMessage::direct("a", "b", json!(i)))
                .await
                .unwrap();
        }
        // "b" is full: the broadcast still reaches "c" and the drop counts.
        ha.publish(PeerMessage::broadcast("a", "t", json!(1)))
            .await
            .unwrap();
        assert_eq!(mesh.dropped_messages(), 1);
        assert!(matches!(
            pc.receiver.try_recv(),
            Ok(PeerMessage::Broadcast { .. })
        ));

        // A task that reaches nobody is an error; one that reaches "c" is not.
        ha.publish(PeerMessage::task("a", json!(1))).await.unwrap();
        drop(pc);
        let res = ha.publish(PeerMessage::task("a", json!(2))).await;
        assert!(
            matches!(res, Err(MeshError::Undeliverable { .. })),
            "{res:?}"
        );
        assert_eq!(mesh.dropped_messages(), 4);
    }

    #[tokio::test]
    async fn stale_handle_leave_keeps_newer_registration() {
        let mesh = LocalMesh::new();
        let (old_peer, old) = mesh.try_join("r", caps("x"), vec![]).await.unwrap();
        drop(old_peer);
        let (_new_peer, new) = mesh.try_join("r", caps("x"), vec![]).await.unwrap();
        assert!(
            !old.leave().await,
            "old handle must not remove the new entry"
        );
        assert_eq!(mesh.peer_count().await, 1);
        assert!(new.leave().await);
        assert_eq!(mesh.peer_count().await, 0);
    }

    #[tokio::test]
    async fn try_join_rejects_live_duplicate_and_replaces_dead() {
        let mesh = LocalMesh::new();
        let (peer, _h) = mesh.try_join("a", caps("x"), vec![]).await.unwrap();
        assert!(matches!(
            mesh.try_join("a", caps("y"), vec![]).await,
            Err(MeshError::DuplicatePeer(id)) if id == "a"
        ));
        drop(peer);
        mesh.try_join("a", caps("y"), vec![]).await.unwrap();
        assert_eq!(mesh.peer_count().await, 1);
    }
}
