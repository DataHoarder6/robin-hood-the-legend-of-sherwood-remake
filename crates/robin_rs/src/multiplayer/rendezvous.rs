//! Serverless DHT rendezvous for the matchmaking gossip topic.
//!
//! Peers meet through the BitTorrent Mainline DHT with no broker or
//! configuration: every peer derives the same throwaway ed25519
//! keypair for the current unix minute from the (public-by-design)
//! topic string and publishes a BEP-44 mutable record listing gossip
//! endpoint ids under that shared slot.  Reading the slots for the
//! current and previous minute yields live endpoint ids to bootstrap
//! iroh-gossip with; once the swarm is joined, gossip membership takes
//! over, but the DHT slot is still re-read periodically (see
//! matchmaking) so a single answering neighbor cannot permanently
//! suppress fresh bootstrap candidates.
//!
//! The slot is world-writable on purpose — anyone who derives the key
//! from the topic string can publish.  That is the same trust model as
//! the gossip topic itself (the game list is broadcast unauthenticated),
//! and a garbage record can at worst delay discovery: ids that don't
//! parse are skipped, ids that don't answer simply fail to bootstrap.
//! Reads are still hardened against eclipse: items whose BEP-44
//! sequence falls outside a window around the slot minute are dropped
//! (a far-future seq would otherwise stick on storing nodes), and the
//! merged id set is capped with a deterministic strided sample so a
//! flood cannot crowd honest ids out by arrival order alone.
//!
//! Records rotate minutely, so stale peers age out of the DHT on their
//! own; announcing peers re-publish every [`ANNOUNCE_INTERVAL`].

use anyhow::{Context, Result};
use mainline::{MutableItem, SigningKey, async_dht::AsyncDht};
use sha2::Digest;

/// How often an announcing peer re-publishes its record (and re-reads
/// the slot to find peers to join — every round while it has no gossip
/// neighbors, periodically otherwise).
pub const ANNOUNCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Domain-separation tags for the derived slot key and salt.
const KEY_TAG: &[u8] = b"robinhood/rendezvous/slot-key/0";
const SALT_TAG: &[u8] = b"robinhood/rendezvous/slot-salt/0";

/// BEP-44 caps values at 1000 bytes; 30 ids × 32 bytes = 960.
const MAX_RECORD_IDS: usize = 30;

/// Accepted BEP-44 sequence deviation from a slot's minute start, in
/// seconds (inclusive on both sides), used only when reading.
///
/// Justification: honest writers set `seq = unix_seconds` at publish
/// time (see [`TopicRendezvous::announce`]), right after deriving the
/// slot minute from that same clock, so an honest seq lies in
/// `[minute*60, minute*60+59]`, plus at most the read that precedes
/// publishing in `announce` (bounded by `DHT_OP_TIMEOUT`, 15s) if
/// the minute rolls over mid-announce.  ±300s is ~4x that worst case:
/// it comfortably absorbs scheduling delays and modest clock
/// disagreement between a writer's seq and the minute it published
/// into, while rejecting far-future poison (which BEP-44 storing
/// nodes prefer by highest seq, so it would otherwise stick and
/// crowd honest records out) and stale records from minutes away.
const SEQ_WINDOW_SECS: i64 = 300;

/// Cap on ids collected from the DHT (one slot read, or the merged
/// current+previous-minute bootstrap set) before they are handed to
/// gossip as bootstrap/`join_peers` candidates.
///
/// Justification: one honest record carries at most
/// [`MAX_RECORD_IDS`] (30) ids, and raced records on different DHT
/// nodes can each carry a disjoint honest set, so 64 covers more
/// than two full honest records' worth of distinct ids while
/// bounding per-round `join_peers` fan-out to 64 endpoints.
const MAX_COLLECTED_IDS: usize = 64;

/// Whether `seq` is within [`SEQ_WINDOW_SECS`] of `minute`'s start
/// (`minute * 60`).  `i128` arithmetic so `i64::MIN`/`MAX` sequences
/// and huge minutes cannot overflow.
fn seq_in_window(minute: u64, seq: i64) -> bool {
    let slot_start = i128::from(minute) * 60;
    let window = i128::from(SEQ_WINDOW_SECS);
    (slot_start - window..=slot_start + window).contains(&i128::from(seq))
}

/// Sort, deduplicate, and — if over `cap` — deterministically sample
/// exactly `cap` ids at evenly strided indices spanning the whole
/// sorted range (first and last included).
///
/// Strided-over-sorted beats first-N under adversarial ordering:
/// first-N depends on DHT return/arrival order, which an attacker
/// controls (publish the flood first, honest ids never reach the
/// sample).  Sorting makes the input order irrelevant, and striding
/// then picks representatives across the entire id range, so a flood
/// concentrated at the start of the arrival order — or in one
/// lexicographic region — cannot by itself occupy the whole sample.
/// Note this is not Sybil resistance: an attacker minting ids
/// uniformly across the keyspace can still dilute honest ids to
/// roughly `cap/total` survival probability; the cap bounds fan-out
/// and removes the ordering advantage, nothing more.
fn bounded_sample(mut ids: Vec<[u8; 32]>, cap: usize) -> Vec<[u8; 32]> {
    ids.sort_unstable();
    ids.dedup();
    if ids.len() <= cap {
        return ids;
    }
    if cap == 0 {
        return Vec::new();
    }
    if cap == 1 {
        return vec![ids[ids.len() / 2]];
    }
    let last = ids.len() - 1;
    // len > cap ⇒ step (last / (cap-1)) > 1, so indices strictly increase.
    (0..cap).map(|k| ids[k * last / (cap - 1)]).collect()
}

/// Merge one slot's returned items into the bounded id set: drop
/// items whose seq is outside the slot-minute window, drop the local
/// id, ignore any trailing partial chunk (as before), then sort/
/// dedup/sample to [`MAX_COLLECTED_IDS`].
fn merge_slot_values<'a>(
    minute: u64,
    me: &[u8; 32],
    items: impl IntoIterator<Item = (i64, &'a [u8])>,
) -> Vec<[u8; 32]> {
    let mut ids = Vec::new();
    let mut dropped_out_of_window = 0usize;
    for (seq, value) in items {
        if !seq_in_window(minute, seq) {
            dropped_out_of_window += 1;
            continue;
        }
        for &id in value.as_chunks::<32>().0 {
            if id != *me {
                ids.push(id);
            }
        }
    }
    if dropped_out_of_window > 0 {
        tracing::debug!(
            minute,
            dropped_out_of_window,
            "rendezvous slot read dropped items outside the sequence window"
        );
    }
    bounded_sample(ids, MAX_COLLECTED_IDS)
}

/// Merge the current- and previous-minute slot reads for bootstrap,
/// capped to [`MAX_COLLECTED_IDS`] the same way as a single slot.
fn merge_bootstrap_ids(current: Vec<[u8; 32]>, previous: Vec<[u8; 32]>) -> Vec<[u8; 32]> {
    let mut ids = current;
    ids.extend(previous);
    bounded_sample(ids, MAX_COLLECTED_IDS)
}

/// Ids to publish in our own record: ourselves first (preserving the
/// honest announce shape), then a strided sample of the advertised
/// ids filling the rest of [`MAX_RECORD_IDS`].  Replaces the old
/// truncate-to-first-30, which let a flood-first ordering crowd
/// honest ids out of read-merge-write propagation.
fn record_ids(me: [u8; 32], advertised: Vec<[u8; 32]>) -> Vec<[u8; 32]> {
    let others: Vec<[u8; 32]> = advertised.into_iter().filter(|id| *id != me).collect();
    let mut ids = vec![me];
    ids.extend(bounded_sample(others, MAX_RECORD_IDS - 1));
    ids
}

/// Every DHT round trip is bounded so a dead network can't wedge the
/// announce loop.
const DHT_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// One rendezvous handle per gossip topic.
pub struct TopicRendezvous {
    dht: AsyncDht,
    topic_hash: [u8; 32],
    /// The local gossip endpoint id published in records.
    me: [u8; 32],
}

impl TopicRendezvous {
    pub fn new(topic: &str, me: [u8; 32]) -> Result<Self> {
        let dht = mainline::Dht::builder()
            .build()
            .context("start mainline DHT client")?
            .as_async();
        let topic_hash: [u8; 32] = sha2::Sha256::digest(topic.as_bytes()).into();
        Ok(Self {
            dht,
            topic_hash,
            me,
        })
    }

    fn unix_seconds_at(now: std::time::SystemTime) -> Result<u64> {
        Ok(now
            .duration_since(std::time::UNIX_EPOCH)
            .context("system clock precedes the Unix epoch")?
            .as_secs())
    }

    fn unix_seconds() -> Result<u64> {
        Self::unix_seconds_at(std::time::SystemTime::now())
    }

    fn unix_minute() -> Result<u64> {
        Ok(Self::unix_seconds()? / 60)
    }

    /// The shared per-minute slot keypair.  Deliberately derivable by
    /// every topic member — the slot is a public meeting point, not an
    /// identity.
    fn slot_signing_key(&self, minute: u64) -> SigningKey {
        let mut h = sha2::Sha512::new();
        h.update(KEY_TAG);
        h.update(self.topic_hash);
        h.update(minute.to_be_bytes());
        let seed: [u8; 32] = h.finalize()[..32].try_into().expect("sha512 is 64 bytes");
        SigningKey::from_bytes(&seed)
    }

    fn slot_salt(&self, minute: u64) -> [u8; 16] {
        let mut h = sha2::Sha512::new();
        h.update(SALT_TAG);
        h.update(self.topic_hash);
        h.update(minute.to_be_bytes());
        h.finalize()[..16].try_into().expect("sha512 is 64 bytes")
    }

    /// Read the ids currently advertised in one minute's slot.
    ///
    /// Different DHT nodes can hold different (raced) values for the
    /// same slot; all of them are collected and merged — subject to
    /// the sequence window and the [`MAX_COLLECTED_IDS`] cap, so a
    /// far-future-seq poison record or a first-arriving flood cannot
    /// enter (or crowd out of) the returned set.
    async fn read_slot(&self, minute: u64) -> Vec<[u8; 32]> {
        use futures::StreamExt;
        let key = self.slot_signing_key(minute);
        let salt = self.slot_salt(minute);
        let stream = self
            .dht
            .get_mutable(key.verifying_key().as_bytes(), Some(&salt), None);
        let items: Vec<MutableItem> =
            match tokio::time::timeout(DHT_OP_TIMEOUT, stream.collect::<Vec<_>>()).await {
                Ok(items) => items,
                Err(_) => {
                    tracing::debug!(minute, "rendezvous slot read timed out");
                    Vec::new()
                }
            };
        merge_slot_values(
            minute,
            &self.me,
            items.iter().map(|item| (item.seq(), item.value())),
        )
    }

    /// Endpoint ids to bootstrap the gossip swarm with (current and
    /// previous minute, so a peer that just rolled over is still seen).
    /// The combined set is capped to [`MAX_COLLECTED_IDS`].
    pub async fn bootstrap_ids(&self) -> Result<Vec<[u8; 32]>> {
        let minute = Self::unix_minute()?;
        let current = self.read_slot(minute).await;
        let previous = self.read_slot(minute.saturating_sub(1)).await;
        Ok(merge_bootstrap_ids(current, previous))
    }

    /// Publish the local endpoint id into the current minute's slot.
    ///
    /// Read-merge-write: whatever ids are already advertised are kept
    /// (ours first, then a strided sample up to [`MAX_RECORD_IDS`]),
    /// so concurrent announcers converge instead of overwriting each
    /// other.  Publishing with a wall-clock seq makes the latest
    /// merged view win on each storing node.
    pub async fn announce(&self) -> Result<()> {
        let minute = Self::unix_minute()?;
        let ids = record_ids(self.me, self.read_slot(minute).await);
        let value: Vec<u8> = ids.iter().flatten().copied().collect();

        let seq = i64::try_from(Self::unix_seconds()?)
            .context("Unix timestamp exceeds the BEP-44 sequence range")?;
        let key = self.slot_signing_key(minute);
        let salt = self.slot_salt(minute);
        let item = MutableItem::new(key, &value, seq, Some(&salt));
        tokio::time::timeout(DHT_OP_TIMEOUT, self.dht.put_mutable(item, None))
            .await
            .context("rendezvous announce timed out")?
            .context("rendezvous announce failed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_derivation_is_shared_and_rotates() {
        let a = TopicRendezvous::new("topic", [1; 32]).expect("dht client");
        let b = TopicRendezvous::new("topic", [2; 32]).expect("dht client");
        // Same topic + minute → same slot, regardless of who asks.
        assert_eq!(
            a.slot_signing_key(7).verifying_key(),
            b.slot_signing_key(7).verifying_key()
        );
        assert_eq!(a.slot_salt(7), b.slot_salt(7));
        // Different minute or topic → different slot.
        assert_ne!(
            a.slot_signing_key(7).verifying_key(),
            a.slot_signing_key(8).verifying_key()
        );
        let c = TopicRendezvous::new("other-topic", [1; 32]).expect("dht client");
        assert_ne!(
            a.slot_signing_key(7).verifying_key(),
            c.slot_signing_key(7).verifying_key()
        );
    }

    fn id_from(n: u64) -> [u8; 32] {
        let mut id = [0u8; 32];
        id[24..].copy_from_slice(&n.to_be_bytes());
        id
    }

    fn value_of(ids: &[[u8; 32]]) -> Vec<u8> {
        ids.iter().flatten().copied().collect()
    }

    #[test]
    fn read_slot_filters_far_future_and_stale_sequences() {
        let minute = 1_000_000u64;
        let slot_start = (minute * 60) as i64;
        let me = id_from(1);
        let honest_at_start = id_from(10);
        let honest_at_minute_end = id_from(11);
        let honest_at_window_edges = [id_from(12), id_from(13)];
        let poison_far_future = id_from(20);
        let poison_just_past_window = id_from(21);
        let poison_far_past = id_from(22);
        let poison_just_before_window = id_from(23);

        let items: Vec<(i64, Vec<u8>)> = vec![
            // Honest shape: seq is publish unix seconds, inside the slot minute.
            (slot_start, value_of(&[honest_at_start, me])),
            (slot_start + 59, value_of(&[honest_at_minute_end])),
            // Inclusive ±SEQ_WINDOW_SECS edges of the slot minute start.
            (
                slot_start - SEQ_WINDOW_SECS,
                value_of(&[honest_at_window_edges[0]]),
            ),
            (
                slot_start + SEQ_WINDOW_SECS,
                value_of(&[honest_at_window_edges[1]]),
            ),
            (i64::MAX, value_of(&[poison_far_future])),
            (
                slot_start + SEQ_WINDOW_SECS + 1,
                value_of(&[poison_just_past_window]),
            ),
            (i64::MIN, value_of(&[poison_far_past])),
            (
                slot_start - SEQ_WINDOW_SECS - 1,
                value_of(&[poison_just_before_window]),
            ),
        ];

        let ids = merge_slot_values(
            minute,
            &me,
            items.iter().map(|(seq, value)| (*seq, value.as_slice())),
        );

        assert!(
            ids.contains(&honest_at_start),
            "in-minute seq kept: {ids:?}"
        );
        assert!(ids.contains(&honest_at_minute_end), "{ids:?}");
        assert!(ids.contains(&honest_at_window_edges[0]), "{ids:?}");
        assert!(ids.contains(&honest_at_window_edges[1]), "{ids:?}");
        assert!(
            !ids.contains(&poison_far_future),
            "far-future poison kept: {ids:?}"
        );
        assert!(!ids.contains(&poison_just_past_window), "{ids:?}");
        assert!(
            !ids.contains(&poison_far_past),
            "far-past poison kept: {ids:?}"
        );
        assert!(!ids.contains(&poison_just_before_window), "{ids:?}");
        assert!(
            !ids.contains(&me),
            "local id must never be read back: {ids:?}"
        );
    }

    #[test]
    fn merge_cap_bounds_flood() {
        let minute = 1_000_000u64;
        let slot_start = (minute * 60) as i64;
        let me = id_from(1);
        // Attacker ids 100..10100 lexicographically/numerically ordered;
        // honest ids are the sorted-range extremes (rank 0 and rank last,
        // both picked by the strided sample) but arrive LAST.
        let honest_low = id_from(2);
        let honest_high = id_from(999_999);
        let mut values: Vec<Vec<u8>> = (100..10_100).map(|n| value_of(&[id_from(n)])).collect();
        values.push(value_of(&[honest_low, honest_high]));

        let forward = merge_slot_values(
            minute,
            &me,
            values.iter().map(|value| (slot_start, value.as_slice())),
        );
        assert!(
            forward.len() <= MAX_COLLECTED_IDS,
            "cap exceeded: {}",
            forward.len()
        );
        assert!(
            forward.contains(&honest_low),
            "honest low crowded out: {forward:?}"
        );
        assert!(
            forward.contains(&honest_high),
            "honest high crowded out: {forward:?}"
        );

        // Arrival/DHT-return order must not matter: reversed input yields
        // the identical sampled set (first-N truncation would differ).
        let reversed = merge_slot_values(
            minute,
            &me,
            values
                .iter()
                .rev()
                .map(|value| (slot_start, value.as_slice())),
        );
        assert_eq!(forward, reversed);
    }

    #[test]
    fn bootstrap_ids_capped() {
        let current: Vec<[u8; 32]> = (0..500).map(id_from).collect();
        let previous: Vec<[u8; 32]> = (500..1_000).map(id_from).collect();

        let ids = merge_bootstrap_ids(current, previous);

        assert!(
            ids.len() <= MAX_COLLECTED_IDS,
            "cap exceeded: {}",
            ids.len()
        );
        assert_eq!(ids.len(), MAX_COLLECTED_IDS);
        // Strided over the combined sorted set: extremes survive.
        assert!(ids.contains(&id_from(0)), "{ids:?}");
        assert!(ids.contains(&id_from(999)), "{ids:?}");
        // Sorted, hence deterministic regardless of per-slot arrival order.
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn announce_record_ids_keep_self_first_and_cap_at_record_max() {
        let me = id_from(7);
        let advertised: Vec<[u8; 32]> = (0..500).map(id_from).collect();

        let ids = record_ids(me, advertised);

        assert_eq!(ids.first(), Some(&me));
        assert_eq!(ids.len(), MAX_RECORD_IDS);
        assert!(ids.contains(&id_from(0)), "strided extremes kept: {ids:?}");
        assert!(
            ids.contains(&id_from(499)),
            "strided extremes kept: {ids:?}"
        );
    }

    #[test]
    fn pre_epoch_clock_is_an_error_instead_of_slot_zero() {
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let error = TopicRendezvous::unix_seconds_at(before_epoch).unwrap_err();

        assert!(error.to_string().contains("precedes the Unix epoch"));
    }
}
