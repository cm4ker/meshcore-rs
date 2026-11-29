//! Priority + schedule queue (`PacketQueue` from `StaticPoolPacketManager`).

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::packet::Packet;

struct Entry {
    packet: Box<Packet>,
    priority: u8,
    scheduled_for: u64,
}

pub struct PacketQueue {
    entries: Vec<Entry>,
    capacity: usize,
}

impl PacketQueue {
    pub fn new(capacity: usize) -> Self {
        Self { entries: Vec::with_capacity(capacity), capacity }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the packet back if the queue is full.
    pub fn add(&mut self, packet: Box<Packet>, priority: u8, scheduled_for: u64) -> Result<(), Box<Packet>> {
        if self.entries.len() >= self.capacity {
            return Err(packet);
        }
        self.entries.push(Entry { packet, priority, scheduled_for });
        Ok(())
    }

    /// Drop relayed flood entries that have been waiting past `ttl_ms` after their scheduled time.
    #[cold]
    #[inline(never)]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    pub fn purge_stale_floods(&mut self, now: u64, ttl_ms: u64) -> u32 {
        let before = self.entries.len();
        self.entries.retain(|e| {
            !(e.packet.is_route_flood()
                && e.packet.path_hash_count() > 0
                && now > e.scheduled_for.saturating_add(ttl_ms))
        });
        (before - self.entries.len()) as u32
    }

    /// Number of entries whose scheduled time has arrived.
    pub fn count_due(&self, now: u64) -> usize {
        self.entries.iter().filter(|e| e.scheduled_for <= now).count()
    }

    /// Earliest scheduled time of any entry.
    pub fn next_due(&self) -> Option<u64> {
        self.entries.iter().map(|e| e.scheduled_for).min()
    }

    /// Take the most important (lowest priority value) due entry; ties keep insertion order.
    pub fn get(&mut self, now: u64) -> Option<Box<Packet>> {
        let mut best: Option<(usize, u8)> = None;
        for (i, e) in self.entries.iter().enumerate() {
            if e.scheduled_for > now {
                continue;
            }
            if best.is_none_or(|(_, p)| e.priority < p) {
                best = Some((i, e.priority));
            }
        }
        best.map(|(i, _)| self.entries.remove(i).packet)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Packet> {
        self.entries.iter().map(|e| &*e.packet)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(tag: u8) -> Box<Packet> {
        let mut p = Box::new(Packet::new());
        p.set_payload(&[tag]);
        p
    }

    #[test]
    fn priority_and_schedule() {
        let mut q = PacketQueue::new(4);
        q.add(pkt(1), 3, 0).unwrap();
        q.add(pkt(2), 1, 100).unwrap();
        q.add(pkt(3), 2, 0).unwrap();
        q.add(pkt(4), 2, 0).unwrap();
        assert!(q.add(pkt(5), 0, 0).is_err());
        assert_eq!(q.count_due(0), 3);
        assert_eq!(q.get(0).unwrap().payload(), &[3]);
        assert_eq!(q.get(0).unwrap().payload(), &[4]);
        assert_eq!(q.get(0).unwrap().payload(), &[1]);
        assert!(q.get(50).is_none());
        assert_eq!(q.next_due(), Some(100));
        assert_eq!(q.get(100).unwrap().payload(), &[2]);
    }

    #[test]
    fn purge_stale_floods_drops_only_old_relayed_floods() {
        let mut q = PacketQueue::new(4);
        let mut relayed = pkt(1);
        relayed.set_route_type(crate::packet::ROUTE_TYPE_FLOOD);
        relayed.set_path_hash_size_and_count(1, 1);
        let mut own_flood = pkt(2);
        own_flood.set_route_type(crate::packet::ROUTE_TYPE_FLOOD);
        own_flood.set_path_hash_size_and_count(1, 0);
        let mut direct = pkt(3);
        direct.set_route_type(crate::packet::ROUTE_TYPE_DIRECT);
        direct.set_path_hash_size_and_count(1, 1);

        q.add(relayed, 1, 1_000).unwrap();
        q.add(own_flood, 1, 1_000).unwrap();
        q.add(direct, 0, 1_000).unwrap();
        assert_eq!(q.purge_stale_floods(6_000, 5_000), 0);
        assert_eq!(q.purge_stale_floods(6_001, 5_000), 1);
        assert_eq!(q.len(), 2);
        assert_eq!(q.get(10_000).unwrap().payload(), &[3]);
        assert_eq!(q.get(10_000).unwrap().payload(), &[2]);
    }
}
