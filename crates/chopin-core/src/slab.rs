//! Fixed-capacity connection slab allocator for O(1) slot lookup.
//!
//! The [`ConnectionSlab`] pre-allocates all [`Conn`] structs
//! once at worker startup, eliminating any per-connection heap allocation after
//! startup.
//!
//! Slots are recycled, so a slot index alone cannot identify a connection: an
//! event or timer entry queued for a connection that has since been closed would
//! otherwise be applied to the freed slot (or to the next connection that
//! reuses it).  Every slot therefore carries a *generation* that is bumped each
//! time the slot is freed, and the event-loop token for a connection is
//! `index | generation << 32` (see [`ConnectionSlab::token`]).  Event dispatch
//! must go through [`ConnectionSlab::resolve`], which rejects tokens whose
//! generation is stale or whose slot is free.
//!
//! This is an internal module.
// src/slab.rs
use crate::conn::{Conn, ConnState};

pub struct ConnectionSlab {
    entries: Box<[Conn]>,
    head_free: i32,
    active_count: usize,
    high_water: usize, // Highest index ever allocated (pruning only scans up to here)
}

impl ConnectionSlab {
    /// Allocate the huge array of Conns strictly once upon worker startup.
    pub fn new(capacity: usize) -> Self {
        let read_buf_size = std::env::var("CHOPIN_READ_BUF_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(crate::conn::DEFAULT_READ_BUF_SIZE)
            .clamp(512, u16::MAX as usize); // write_len/read_len are u16

        let write_buf_size = std::env::var("CHOPIN_WRITE_BUF_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(crate::conn::DEFAULT_WRITE_BUF_SIZE)
            .clamp(512, u16::MAX as usize);

        // Initialize connections dynamically but avoid re-allocations
        let mut entries = Vec::with_capacity(capacity);
        for i in 0..capacity {
            let mut conn = Conn::with_buf_sizes(read_buf_size, write_buf_size);
            // The fd field works as the `next` index pointer.
            // The last entry points to -1 (null)
            conn.fd = if i == capacity - 1 {
                -1
            } else {
                (i + 1) as i32
            };
            entries.push(conn);
        }

        Self {
            entries: entries.into_boxed_slice(),
            head_free: 0,
            active_count: 0,
            high_water: 0,
        }
    }

    /// O(1) allocation: returns an index to the free connection.
    /// Returns Err(ChopinError::SlabFull) if out of capacity.
    #[inline(always)]
    pub fn allocate(&mut self, new_fd: i32) -> crate::error::ChopinResult<usize> {
        if self.head_free == -1 {
            return Err(crate::error::ChopinError::SlabFull); // Out of connections
        }

        let idx = self.head_free as usize;
        let conn = &mut self.entries[idx];

        // Grab the next free offset
        self.head_free = conn.fd;

        // Setup connection specifically
        conn.fd = new_fd;
        conn.state = ConnState::Accepted;
        conn.flags = 0;
        conn.read_len = 0;
        conn.write_pos = 0;
        conn.write_len = 0;
        conn.inflight = 0;
        conn.parse.reset();
        // Notice we do NOT clear read_buf/write_buf.
        // We defer to state parsing tracking to never leak state, saving memset cycles.

        self.active_count += 1;
        if idx >= self.high_water {
            self.high_water = idx + 1;
        }
        Ok(idx)
    }

    /// O(1) deallocation: returns connection back to the free list.
    ///
    /// Idempotent: freeing a slot that is already free is a no-op, so the free
    /// list and the active count can never be corrupted by a double free.
    /// Bumps the slot generation so every token issued for the old connection
    /// becomes stale.
    #[inline(always)]
    pub fn free(&mut self, index: usize) {
        if index >= self.entries.len() {
            return;
        }

        let conn = &mut self.entries[index];
        if conn.state == ConnState::Free {
            return; // Double free prevention
        }

        // Invalidate every outstanding token for this connection.
        conn.generation = conn.generation.wrapping_add(1);

        // Point this free entry at the old head
        conn.fd = self.head_free;
        conn.state = ConnState::Free;

        // Make this entry the new head
        self.head_free = index as i32;
        debug_assert!(self.active_count > 0, "slab active_count underflow");
        self.active_count = self.active_count.saturating_sub(1);
    }

    /// Event-loop token for the connection currently occupying `index`:
    /// `index | generation << 32`.  Never equal to `u64::MAX` (the listener
    /// token) because slot indices are far below `u32::MAX`.
    #[inline(always)]
    pub fn token(&self, index: usize) -> u64 {
        let generation = self.entries.get(index).map_or(0, |c| c.generation);
        Self::make_token(index, generation)
    }

    /// Build a token from a slot index and generation.
    #[inline(always)]
    pub fn make_token(index: usize, generation: u32) -> u64 {
        (index as u64 & 0xFFFF_FFFF) | ((generation as u64) << 32)
    }

    /// Map an event-loop token back to a live slot index.
    ///
    /// Returns `None` when the slot is free or has been recycled since the
    /// token was issued (stale event / completion / timer entry).
    #[inline(always)]
    pub fn resolve(&self, token: u64) -> Option<usize> {
        let index = (token & 0xFFFF_FFFF) as usize;
        let generation = (token >> 32) as u32;
        match self.entries.get(index) {
            Some(c) if c.generation == generation && c.state != ConnState::Free => Some(index),
            _ => None,
        }
    }

    /// Access a live (allocated) connection mutably by index.
    /// Returns `None` for free slots: their `fd` field is a free-list link.
    #[inline(always)]
    pub fn get_mut(&mut self, index: usize) -> Option<&mut Conn> {
        self.entries
            .get_mut(index)
            .filter(|c| c.state != ConnState::Free)
    }

    /// Access a live (allocated) connection by index.
    /// Returns `None` for free slots: their `fd` field is a free-list link.
    #[inline(always)]
    pub fn get(&self, index: usize) -> Option<&Conn> {
        self.entries
            .get(index)
            .filter(|c| c.state != ConnState::Free)
    }

    /// Raw access to any slot, free or not (start-up buffer registration only).
    #[inline]
    pub fn slot_mut(&mut self, index: usize) -> Option<&mut Conn> {
        self.entries.get_mut(index)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.active_count
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.active_count == 0
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.entries.len()
    }

    /// Returns the scan limit for pruning (only need to check 0..high_water)
    #[inline(always)]
    pub fn high_water(&self) -> usize {
        self.high_water
    }
}

// Quick benchmarks natively integrated without bench harness overhead
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slab_operations() {
        let mut slab = ConnectionSlab::new(10);

        assert_eq!(slab.active_count, 0);
        assert_eq!(slab.capacity(), 10);

        let idx1 = slab.allocate(100).unwrap();
        assert_eq!(idx1, 0);
        assert_eq!(slab.entries[idx1].fd, 100);
        assert_eq!(slab.entries[idx1].state, ConnState::Accepted);

        let idx2 = slab.allocate(101).unwrap();
        assert_eq!(idx2, 1);

        slab.free(idx1);
        assert_eq!(slab.active_count, 1);

        // Notice we reused index 0 since it was pushed to the head of the free list
        let idx3 = slab.allocate(102).unwrap();
        assert_eq!(idx3, 0);
    }

    #[test]
    fn test_free_is_idempotent() {
        let mut slab = ConnectionSlab::new(4);
        let a = slab.allocate(10).unwrap();
        let b = slab.allocate(11).unwrap();
        slab.free(a);
        slab.free(a);
        assert_eq!(slab.len(), 1);
        slab.free(b);
        slab.free(b);
        assert!(slab.is_empty());
        // Free list intact: two allocations yield two distinct slots.
        let c = slab.allocate(12).unwrap();
        let d = slab.allocate(13).unwrap();
        assert_ne!(c, d);
        assert_eq!(slab.len(), 2);
    }

    #[test]
    fn test_free_slots_are_not_handed_out() {
        let mut slab = ConnectionSlab::new(4);
        let a = slab.allocate(10).unwrap();
        assert!(slab.get(a).is_some());
        slab.free(a);
        assert!(slab.get(a).is_none());
        assert!(slab.get_mut(a).is_none());
        assert!(slab.get(3).is_none(), "never-allocated slot");
    }

    #[test]
    fn test_stale_token_rejected_after_reuse() {
        let mut slab = ConnectionSlab::new(4);
        let a = slab.allocate(10).unwrap();
        let old = slab.token(a);
        assert_eq!(slab.resolve(old), Some(a));
        slab.free(a);
        assert_eq!(slab.resolve(old), None, "freed slot");
        let b = slab.allocate(11).unwrap();
        assert_eq!(b, a, "slot is recycled");
        assert_eq!(slab.resolve(old), None, "recycled slot, old generation");
        assert_eq!(slab.resolve(slab.token(b)), Some(b));
        assert_ne!(slab.token(b), u64::MAX);
        assert_eq!(slab.resolve(ConnectionSlab::make_token(99, 0)), None);
    }
}
