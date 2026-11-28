//! A small ring of GPU vertex buffers that are never rewritten while the GPU
//! may still read them.
//!
//! Each pane owns one (item 6 of `notes/render-perf-review-2026-11-28.md`), and
//! so do the window's bars and overlays. A pane's ring is written only when the
//! pane was rebuilt; a clean pane is drawn from the slot it already holds, so a
//! frame drawn because a status counter moved copies no pane vertex at all.
//!
//! The guard: every frame has a serial, and the command buffer's completion
//! handler publishes the last serial the GPU finished. A slot records the
//! serial of the last frame that read it, and is written again only once that
//! frame completed. When every other slot is still in flight a new one is
//! allocated: with at most three drawables in flight, a ring stays at two or
//! three slots.

/// What the ring needs from a buffer: its capacity, and a way to write
/// vertices into it. Metal buffers in the app, plain vectors in tests.
pub(super) trait VertexStore {
    fn capacity_bytes(&self) -> usize;
    /// Copy `bytes` to the start of the buffer. The caller made sure it fits.
    fn write(&mut self, bytes: &[u8]);
}

struct Slot<B> {
    buf: B,
    /// Bytes of valid data written at the start of `buf`.
    len: usize,
    /// Serial of the last frame that read this slot (0: never read).
    used_by: u64,
}

pub(super) struct GpuRing<B> {
    slots: Vec<Slot<B>>,
    /// The slot holding the latest data, `None` before the first write.
    current: Option<usize>,
}

impl<B> Default for GpuRing<B> {
    fn default() -> Self {
        GpuRing { slots: Vec::new(), current: None }
    }
}

impl<B: VertexStore> GpuRing<B> {
    /// Write `bytes` into a slot no frame in flight reads: not the current
    /// one (the last frame drew from it), and one whose last reader completed
    /// (`used_by <= completed`). Reuses such a slot when it is large enough,
    /// allocates otherwise (`alloc` gets the byte size wanted).
    pub(super) fn write(&mut self, bytes: &[u8], completed: u64, alloc: impl FnOnce(usize) -> B) {
        let free = (0..self.slots.len()).find(|&i| {
            Some(i) != self.current
                && self.slots[i].used_by <= completed
                && self.slots[i].buf.capacity_bytes() >= bytes.len()
        });
        let idx = match free {
            Some(i) => i,
            None => {
                // A free slot that is too small is replaced, not kept beside
                // the new one, so the ring does not grow by resizes.
                let size = bytes.len().max(4096).next_power_of_two();
                let small = (0..self.slots.len())
                    .find(|&i| Some(i) != self.current && self.slots[i].used_by <= completed);
                let slot = Slot { buf: alloc(size), len: 0, used_by: 0 };
                match small {
                    Some(i) => {
                        self.slots[i] = slot;
                        i
                    }
                    None => {
                        self.slots.push(slot);
                        self.slots.len() - 1
                    }
                }
            }
        };
        let slot = &mut self.slots[idx];
        slot.buf.write(bytes);
        slot.len = bytes.len();
        self.current = Some(idx);
    }

    /// The buffer and byte length of the latest data, marked as read by the
    /// frame `serial`.
    pub(super) fn use_current(&mut self, serial: u64) -> Option<(&B, usize)> {
        let slot = &mut self.slots[self.current?];
        slot.used_by = serial;
        Some((&slot.buf, slot.len))
    }

    /// Number of slots allocated.
    #[cfg(test)]
    pub(super) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Total bytes of GPU memory the ring holds.
    pub(super) fn capacity_bytes(&self) -> usize {
        self.slots.iter().map(|s| s.buf.capacity_bytes()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl VertexStore for Vec<u8> {
        fn capacity_bytes(&self) -> usize {
            self.len()
        }
        fn write(&mut self, bytes: &[u8]) {
            self[..bytes.len()].copy_from_slice(bytes);
        }
    }

    fn alloc(n: usize) -> Vec<u8> {
        vec![0; n]
    }

    #[test]
    fn the_first_write_allocates_one_slot() {
        let mut r: GpuRing<Vec<u8>> = GpuRing::default();
        r.write(&[1, 2, 3], 0, alloc);
        assert_eq!(r.slot_count(), 1);
        let (buf, len) = r.use_current(1).unwrap();
        assert_eq!(&buf[..len], &[1, 2, 3]);
    }

    #[test]
    fn the_slot_the_last_frame_read_is_never_rewritten() {
        let mut r: GpuRing<Vec<u8>> = GpuRing::default();
        r.write(&[1], 0, alloc);
        r.use_current(1);
        // The GPU finished frame 1, but the current slot stays untouched: a
        // rewrite goes to another slot.
        r.write(&[2], 1, alloc);
        assert_eq!(r.slot_count(), 2);
        let (buf, _) = r.use_current(2).unwrap();
        assert_eq!(buf[0], 2);
    }

    #[test]
    fn a_slot_still_read_by_a_frame_in_flight_is_not_reused() {
        let mut r: GpuRing<Vec<u8>> = GpuRing::default();
        r.write(&[1], 0, alloc);
        r.use_current(1);
        r.write(&[2], 0, alloc);
        r.use_current(2);
        // Frames 1 and 2 both in flight (completed = 0): a third slot.
        r.write(&[3], 0, alloc);
        assert_eq!(r.slot_count(), 3);
    }

    #[test]
    fn once_the_gpu_caught_up_the_ring_stops_growing() {
        let mut r: GpuRing<Vec<u8>> = GpuRing::default();
        for serial in 1..100u64 {
            r.write(&[serial as u8], serial - 1, alloc);
            let (buf, _) = r.use_current(serial).unwrap();
            assert_eq!(buf[0], serial as u8);
        }
        assert_eq!(r.slot_count(), 2);
    }

    #[test]
    fn data_that_outgrows_a_free_slot_replaces_it() {
        let mut r: GpuRing<Vec<u8>> = GpuRing::default();
        r.write(&[0; 10], 0, alloc);
        r.use_current(1);
        r.write(&[0; 10], 1, alloc);
        r.use_current(2);
        r.write(&vec![7; 10_000], 2, alloc);
        assert_eq!(r.slot_count(), 2, "the free, too small slot was replaced");
        let (buf, len) = r.use_current(3).unwrap();
        assert_eq!(len, 10_000);
        assert!(buf.capacity_bytes() >= 10_000);
    }
}
