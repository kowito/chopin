//! Hashed timer wheel for connection deadlines.
//!
//! Time is measured in *ticks* of [`TICK_MS`] milliseconds on the worker's
//! monotonic clock.  Every live connection has a deadline tick
//! ([`Conn::deadline`](crate::conn::Conn::deadline)) and exactly one live
//! entry in the wheel, at [`Conn::timer_tick`](crate::conn::Conn::timer_tick).
//! Deadlines are updated lazily:
//!
//! * moving a deadline *later* (activity on an idle connection) only stores
//!   the new tick — when the old entry comes due the connection is found to
//!   be still alive and is re-scheduled;
//! * moving it *earlier* (the request-head timeout starting) adds an entry
//!   at the earlier tick and makes it the live one; the old entry is then
//!   recognised as stale (its tick differs from `timer_tick`) and dropped.
//!
//! Entries further away than the wheel's horizon are parked at the last slot
//! of the horizon and re-scheduled from there, so any timeout length works.
//!
//! Entries are generation-tagged connection tokens (see
//! [`ConnectionSlab::token`](crate::slab::ConnectionSlab::token)), so an entry
//! left behind by a closed connection is recognised as stale and dropped
//! instead of being applied to whichever connection reuses the slot.
//!
//! This is an internal module.
// src/timer.rs

/// Length of one tick in milliseconds: the resolution of every connection
/// timeout.
pub const TICK_MS: u64 = 100;

/// Number of slots; the horizon is `SLOTS * TICK_MS` (51.2 s).  A power of
/// two, so `tick % SLOTS` is continuous across the `u32` wrap of ticks.
const SLOTS: usize = 512;

/// `true` when tick `a` is before tick `b` (wrapping `u32` ticks; valid for
/// ticks less than ~6.8 years apart at 100 ms per tick).
#[inline(always)]
pub fn tick_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

pub struct TimerWheel {
    slots: Box<[Vec<u64>]>,
    /// The first tick not processed yet.  Every entry is at a tick in
    /// `cur..cur + SLOTS`, so a slot only ever holds entries of one tick.
    cur: u32,
    /// Entries currently stored (live and stale).
    len: usize,
}

impl TimerWheel {
    /// A wheel whose first unprocessed tick is `now_tick`.
    pub fn new(now_tick: u32) -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Vec::new()).collect(),
            cur: now_tick,
            len: 0,
        }
    }

    /// The first tick not processed yet (entries before it are gone).
    #[inline(always)]
    pub fn current(&self) -> u32 {
        self.cur
    }

    /// `true` when no entries (live or stale) are stored.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The tick an entry for `deadline` is stored at: the deadline itself,
    /// clamped into the wheel's window (an overdue deadline fires at the
    /// next tick processed, a distant one is parked at the horizon).
    #[inline(always)]
    pub fn slot_tick(&self, deadline: u32) -> u32 {
        if tick_before(deadline, self.cur) {
            self.cur
        } else if deadline.wrapping_sub(self.cur) as usize >= SLOTS {
            self.cur.wrapping_add(SLOTS as u32 - 1)
        } else {
            deadline
        }
    }

    /// Add an entry for `token` that comes due once `deadline` has passed
    /// (or, for a deadline beyond the horizon, at the horizon).  Returns the
    /// tick it was stored at — the connection's new `timer_tick`.
    #[inline]
    pub fn schedule(&mut self, token: u64, deadline: u32) -> u32 {
        let tick = self.slot_tick(deadline);
        self.slots[tick as usize % SLOTS].push(token);
        self.len += 1;
        tick
    }

    /// Remove every entry whose tick is before `now_tick` (i.e. whose tick
    /// has fully elapsed) and append it to `due` as `(token, tick)`.  The
    /// caller checks each against its connection: a stale entry is dropped,
    /// an expired connection is timed out, any other is re-scheduled.
    pub fn expire(&mut self, now_tick: u32, due: &mut Vec<(u64, u32)>) {
        if !tick_before(self.cur, now_tick) {
            return;
        }
        // After a long stall every slot is due once; entries never sit more
        // than one lap ahead of `cur`.
        let steps = (now_tick.wrapping_sub(self.cur) as usize).min(SLOTS);
        for i in 0..steps {
            let tick = self.cur.wrapping_add(i as u32);
            let slot = &mut self.slots[tick as usize % SLOTS];
            if slot.is_empty() {
                continue;
            }
            self.len -= slot.len();
            due.extend(slot.drain(..).map(|token| (token, tick)));
        }
        self.cur = now_tick;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn due(w: &mut TimerWheel, now: u32) -> Vec<(u64, u32)> {
        let mut v = Vec::new();
        w.expire(now, &mut v);
        v
    }

    #[test]
    fn test_entries_come_due_after_their_tick() {
        let mut w = TimerWheel::new(100);
        assert_eq!(w.schedule(1, 105), 105);
        assert_eq!(w.schedule(2, 110), 110);
        assert!(due(&mut w, 105).is_empty(), "tick 105 has not elapsed yet");
        assert_eq!(due(&mut w, 106), vec![(1, 105)]);
        assert!(!w.is_empty());
        assert_eq!(due(&mut w, 200), vec![(2, 110)]);
        assert!(w.is_empty());
    }

    #[test]
    fn test_overdue_and_distant_deadlines_are_clamped() {
        let mut w = TimerWheel::new(1000);
        assert_eq!(w.schedule(1, 990), 1000, "overdue: next tick processed");
        let far = w.schedule(2, 1000 + 10 * SLOTS as u32);
        assert_eq!(far, 1000 + SLOTS as u32 - 1, "parked at the horizon");
        assert_eq!(due(&mut w, 1001), vec![(1, 1000)]);
        assert_eq!(due(&mut w, far + 1), vec![(2, far)]);
    }

    #[test]
    fn test_long_stall_drains_everything_once() {
        let mut w = TimerWheel::new(0);
        for t in 0..SLOTS as u32 {
            w.schedule(u64::from(t), t);
        }
        let mut got = due(&mut w, 10 * SLOTS as u32);
        got.sort();
        assert_eq!(got.len(), SLOTS);
        assert!(got.iter().all(|&(tok, tick)| tok == u64::from(tick)));
        assert!(w.is_empty());
        assert_eq!(w.current(), 10 * SLOTS as u32);
    }

    #[test]
    fn test_ticks_wrap() {
        let start = u32::MAX - 3;
        let mut w = TimerWheel::new(start);
        let t = w.schedule(7, start.wrapping_add(10));
        assert_eq!(t, 6);
        assert!(tick_before(start, t));
        assert!(due(&mut w, 6).is_empty());
        assert_eq!(due(&mut w, 7), vec![(7, 6)]);
    }
}
