//! What relations need to know about their member ways, kept from the pass over the ways until the pass over the
//! relations: the point of each way (for `osmm:loc` of the relation) and the IDs of its nodes (for its geometry).
//!
//! Only the ways that relations use are kept, which for the planet is about 100 million. They are kept compactly: a
//! sorted array of the wanted IDs, 8 bytes for each point coordinate, and the node lists delta and varint coded in a few
//! big buffers, with one 8 byte offset per way. A way costs about 32 bytes, plus 2 to 4 bytes for each node.
//!
//! Many threads fill it at once without locks, except to append a block's node lists to a buffer, which happens once
//! per block. Then [`WayData::freeze`] makes it read-only, with no locking at all.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::rdf::LatLon;

/// The size at which a buffer of node lists is closed and another one started.
const CHUNK_SIZE: usize = if cfg!(test) { 4096 } else { 16 << 20 };

/// The bits of a NaN, which no point has.
const UNSET: u64 = f64::NAN.to_bits();

/// Writes `value` in 7-bit groups, least significant first, each but the last with the high bit set.
fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads a varint, returning it and the rest of the bytes.
fn get_varint(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0_u64;
    for (i, &b) in bytes.iter().enumerate().take(10) {
        value |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((value, &bytes[i + 1..]));
        }
    }
    None
}

/// Small differences, of either sign, become small numbers: 0, -1, 1, -2, 2 ... as 0, 1, 2, 3, 4 ...
fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// Appends a list of node IDs: their number, then the first ID and each difference to the one before.
fn encode_nodes(out: &mut Vec<u8>, nodes: &[i64]) {
    put_varint(out, nodes.len() as u64);
    let mut prev = 0_i64;
    for &id in nodes {
        put_varint(out, zigzag(id.wrapping_sub(prev)));
        prev = id;
    }
}

fn decode_nodes(bytes: &[u8]) -> Option<Vec<i64>> {
    let (count, mut rest) = get_varint(bytes)?;
    // Every node takes a byte at least
    let mut nodes = Vec::with_capacity(usize::try_from(count).ok()?.min(rest.len()));
    let mut prev = 0_i64;
    for _ in 0..count {
        let (delta, tail) = get_varint(rest)?;
        rest = tail;
        prev = prev.wrapping_add(unzigzag(delta));
        nodes.push(prev);
    }
    Some(nodes)
}

/// The node lists of the ways a thread has read, waiting to be added to the buffers with [`WayData::commit`].
#[derive(Debug, Default)]
pub struct NodeBatch {
    /// For each way, its index in the wanted list, and where its node list starts in `bytes`.
    slots: Vec<(usize, usize)>,
    bytes: Vec<u8>,
}

/// Where the data of a wanted way is, from [`WayData::slot`].
#[derive(Debug, Clone, Copy)]
pub struct Slot(usize);

/// The points and node lists of the ways that relations use. See the [module](self) docs.
pub struct WayData {
    ids: Vec<i64>,
    /// The longitudes and latitudes of the points, as bits; empty if points are not kept.
    lon: Vec<AtomicU64>,
    lat: Vec<AtomicU64>,
    /// For each way, where its node list is, as `(buffer << 32 | offset) + 1`, or 0; empty if node lists are not kept.
    index: Vec<AtomicU64>,
    /// The buffers while they are filled.
    filling: Mutex<Vec<Vec<u8>>>,
    /// The buffers once they are done.
    frozen: Vec<Vec<u8>>,
}

impl WayData {
    /// Keeps data of the ways with these IDs, in any order. `points` and `nodes` tell what to keep.
    pub fn new(mut ids: Vec<i64>, points: bool, nodes: bool) -> Self {
        ids.sort_unstable();
        ids.dedup();
        let atomics = |keep: bool| -> Vec<AtomicU64> {
            if keep {
                (0..ids.len()).map(|_| AtomicU64::new(UNSET)).collect()
            } else {
                Vec::new()
            }
        };
        let (lon, lat) = (atomics(points), atomics(points));
        let index = if nodes {
            (0..ids.len()).map(|_| AtomicU64::new(0)).collect()
        } else {
            Vec::new()
        };
        Self {
            ids,
            lon,
            lat,
            index,
            filling: Mutex::default(),
            frozen: Vec::new(),
        }
    }

    /// The number of ways that data is wanted for.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn position(&self, id: i64) -> Option<usize> {
        match (self.ids.first(), self.ids.last()) {
            (Some(&first), Some(&last)) if (first..=last).contains(&id) => {
                self.ids.binary_search(&id).ok()
            }
            _ => None,
        }
    }

    /// Whether data of way `id` is wanted.
    pub fn wants(&self, id: i64) -> bool {
        self.position(id).is_some()
    }

    /// The place of way `id`'s data, if it is wanted: one search for the ways that need several calls.
    pub fn slot(&self, id: i64) -> Option<Slot> {
        self.position(id).map(Slot)
    }

    /// Keeps the point of a wanted way, if points are kept.
    pub fn set_point(&self, slot: Slot, point: LatLon) {
        if !self.lon.is_empty() {
            self.lon[slot.0].store(point.lon.to_bits(), Ordering::Relaxed);
            self.lat[slot.0].store(point.lat.to_bits(), Ordering::Relaxed);
        }
    }

    /// The point of way `id`, or `None` if it has none, or is not wanted, or has not been read.
    pub fn point(&self, id: i64) -> Option<LatLon> {
        let i = self.position(id)?;
        let lon = f64::from_bits(self.lon.get(i)?.load(Ordering::Relaxed));
        let lat = f64::from_bits(self.lat.get(i)?.load(Ordering::Relaxed));
        (!lon.is_nan() && !lat.is_nan()).then_some(LatLon { lat, lon })
    }

    /// Queues the node list of a wanted way in `batch`, if node lists are kept.
    pub fn add_nodes(&self, batch: &mut NodeBatch, slot: Slot, nodes: &[i64]) {
        if !self.index.is_empty() {
            batch.slots.push((slot.0, batch.bytes.len()));
            encode_nodes(&mut batch.bytes, nodes);
        }
    }

    /// Adds the queued node lists, and empties the batch. Takes a lock, so it is better done once for many ways.
    pub fn commit(&self, batch: &mut NodeBatch) {
        if batch.slots.is_empty() {
            return;
        }
        let mut buffers = self.filling.lock().unwrap();
        if buffers
            .last()
            .is_none_or(|b| !b.is_empty() && b.len() + batch.bytes.len() > CHUNK_SIZE)
        {
            buffers.push(Vec::new());
        }
        let number = buffers.len() - 1;
        let buffer = buffers.last_mut().unwrap();
        let base = buffer.len();
        buffer.extend_from_slice(&batch.bytes);
        for &(i, start) in &batch.slots {
            let offset = u32::try_from(base + start).expect("a buffer of node lists is under 4 GB");
            let at = ((number as u64) << 32 | u64::from(offset)) + 1;
            self.index[i].store(at, Ordering::Relaxed);
        }
        drop(buffers);
        batch.slots.clear();
        batch.bytes.clear();
    }

    /// Ends the filling of node lists, which makes them readable. Nothing must be committed after it.
    pub fn freeze(&mut self) {
        let mut buffers = std::mem::take(self.filling.get_mut().unwrap());
        for b in &mut buffers {
            b.shrink_to_fit();
        }
        self.frozen = buffers;
    }

    /// The IDs of the nodes of way `id`, if it is wanted and has been read. Only after [`WayData::freeze`].
    pub fn nodes(&self, id: i64) -> Option<Vec<i64>> {
        let at = self.index.get(self.position(id)?)?.load(Ordering::Relaxed);
        let at = at.checked_sub(1)?;
        let buffer = self.frozen.get(usize::try_from(at >> 32).ok()?)?;
        decode_nodes(buffer.get(usize::try_from(at & 0xffff_ffff).ok()?..)?)
    }

    /// The memory the data takes, in bytes, for the report of a run.
    pub fn memory_bytes(&self) -> usize {
        let atomics = (self.lon.len() + self.lat.len() + self.index.len()) * size_of::<AtomicU64>();
        let buffers: usize = self
            .frozen
            .iter()
            .chain(self.filling.lock().unwrap().iter())
            .map(Vec::capacity)
            .sum();
        self.ids.len() * size_of::<i64>() + atomics + buffers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ll(lon: f64, lat: f64) -> LatLon {
        LatLon { lat, lon }
    }

    #[test]
    fn node_lists_round_trip() {
        for nodes in [
            vec![],
            vec![1],
            vec![10, 11, 12, 11, 10],
            vec![i64::MAX, i64::MIN, 0, -5, 1 << 40, 3],
            (1..2000).map(|i| i * 7).collect(),
        ] {
            let mut bytes = Vec::new();
            encode_nodes(&mut bytes, &nodes);
            assert_eq!(decode_nodes(&bytes), Some(nodes));
        }
        // Ascending IDs close together take about a byte each
        let mut bytes = Vec::new();
        encode_nodes(
            &mut bytes,
            &[1_000_000_000, 1_000_000_001, 1_000_000_003, 1_000_000_002],
        );
        assert_eq!(bytes.len(), 1 + 5 + 3);
        assert_eq!(decode_nodes(&[5, 2]), None, "a truncated list");
    }

    #[test]
    fn points_are_kept_only_for_wanted_ways() {
        let data = WayData::new(vec![30, 10, 20, 10], true, false);
        assert_eq!(data.len(), 3);
        assert!(data.wants(10) && data.wants(20) && data.wants(30));
        assert!(!data.wants(5) && !data.wants(15) && !data.wants(31));
        assert_eq!(data.point(20), None);
        data.set_point(data.slot(20).unwrap(), ll(1.5, -2.5));
        assert!(data.slot(99).is_none());
        assert_eq!(data.point(20), Some(ll(1.5, -2.5)));
        assert_eq!(data.point(10), None);
        assert_eq!(data.point(99), None);
        assert!(!WayData::new(Vec::new(), true, true).wants(0));
        // not kept
        let data = WayData::new(vec![1], false, false);
        data.set_point(data.slot(1).unwrap(), ll(1., 1.));
        assert_eq!(data.point(1), None);
    }

    #[test]
    fn node_lists_are_kept_across_batches_and_buffers() {
        let ids: Vec<i64> = (0..100).collect();
        let mut data = WayData::new(ids, false, true);
        let nodes = |id: i64| -> Vec<i64> { (0..=id).map(|n| id * 1000 + n * 3).collect() };
        // Several batches, in no order, one way not wanted, one wanted but never read
        let mut batch = NodeBatch::default();
        for id in (0..50).rev().chain(60..99) {
            data.add_nodes(&mut batch, data.slot(id).unwrap(), &nodes(id));
            if id % 10 == 0 {
                data.commit(&mut batch);
            }
        }
        data.commit(&mut batch);
        data.freeze();
        for id in (0..50).chain(60..99) {
            assert_eq!(data.nodes(id), Some(nodes(id)), "way {id}");
        }
        assert_eq!(data.nodes(55), None);
        assert_eq!(data.nodes(99), None);
        assert_eq!(data.nodes(500), None);
        assert!(data.frozen.len() > 1);
        assert!(data.memory_bytes() > 100 * 8);
    }

    #[test]
    fn many_threads_fill_it_at_once() {
        use osmflow::rayon::prelude::*;

        // Every third way is wanted; blocks of 100 ways are committed from the pool's threads
        let wanted: Vec<i64> = (0..30_000).filter(|id| id % 3 == 0).collect();
        let mut data = WayData::new(wanted, true, true);
        let nodes = |id: i64| -> Vec<i64> { (0..(id % 17 + 2)).map(|n| id * 7 + n * n).collect() };
        (0..300_i64).into_par_iter().for_each(|block| {
            let mut batch = NodeBatch::default();
            for id in block * 100..(block + 1) * 100 {
                if let Some(slot) = data.slot(id) {
                    data.set_point(slot, ll(id as f64, -(id as f64)));
                    data.add_nodes(&mut batch, slot, &nodes(id));
                }
            }
            data.commit(&mut batch);
        });
        data.freeze();
        assert!(data.frozen.len() > 1, "several buffers were filled");
        for id in 0..30_000_i64 {
            if id % 3 == 0 {
                assert_eq!(data.nodes(id), Some(nodes(id)), "way {id}");
                assert_eq!(data.point(id), Some(ll(id as f64, -(id as f64))));
            } else {
                assert_eq!(data.nodes(id), None);
                assert_eq!(data.point(id), None);
            }
        }
    }

    #[test]
    fn a_full_buffer_starts_another() {
        let mut data = WayData::new(vec![1, 2], false, true);
        let big: Vec<i64> = (0..(CHUNK_SIZE * 3 / 4) as i64).collect();
        let mut batch = NodeBatch::default();
        data.add_nodes(&mut batch, data.slot(1).unwrap(), &big);
        data.commit(&mut batch);
        data.add_nodes(&mut batch, data.slot(2).unwrap(), &big);
        data.commit(&mut batch);
        data.freeze();
        assert_eq!(data.frozen.len(), 2);
        assert_eq!(data.nodes(1).as_deref(), Some(&big[..]));
        assert_eq!(data.nodes(2).as_deref(), Some(&big[..]));
    }
}
