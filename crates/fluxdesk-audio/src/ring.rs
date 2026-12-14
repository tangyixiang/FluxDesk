use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Pre-allocated, page-touched, power-of-two lock-free SPSC ring buffer for real-time audio.
/// Strictly zero heap allocations, zero locks, and zero system calls on `push`/`pop` hot paths
/// so Core Audio IOProc and WASAPI real-time callbacks never glitch or priority-invert.
pub struct SpscRingBuffer {
    mask: usize,
    buf: Box<[UnsafeCell<f32>]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: Single-producer (`tail` writer) and single-consumer (`head` writer) are enforced by
// the split `SpscProducer` / `SpscConsumer` handles using Acquire/Release ordering.
unsafe impl Sync for SpscRingBuffer {}
unsafe impl Send for SpscRingBuffer {}

pub struct SpscProducer {
    inner: Arc<SpscRingBuffer>,
}

pub struct SpscConsumer {
    inner: Arc<SpscRingBuffer>,
}

/// Create a paired lock-free SPSC ring buffer with capacity rounded up to a power of two.
/// Immediately touches every memory page so the real-time audio thread never incurs page faults.
pub fn create_spsc_ring(min_samples: usize) -> (SpscProducer, SpscConsumer) {
    let cap = min_samples.max(256).next_power_of_two();
    let mut backing = Vec::with_capacity(cap);
    // Page-touch every slot upfront on the setup thread.
    for _ in 0..cap {
        backing.push(UnsafeCell::new(0.0f32));
    }
    let inner = Arc::new(SpscRingBuffer {
        mask: cap - 1,
        buf: backing.into_boxed_slice(),
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (
        SpscProducer {
            inner: Arc::clone(&inner),
        },
        SpscConsumer { inner },
    )
}

impl SpscProducer {
    pub fn capacity(&self) -> usize {
        self.inner.mask + 1
    }

    pub fn free_len(&self) -> usize {
        let head = self.inner.head.load(Ordering::Acquire);
        let tail = self.inner.tail.load(Ordering::Relaxed);
        self.capacity().saturating_sub(tail.wrapping_sub(head))
    }

    /// Push as many samples as fit without blocking. Returns the count written.
    pub fn push_slice(&mut self, samples: &[f32]) -> usize {
        let head = self.inner.head.load(Ordering::Acquire);
        let tail = self.inner.tail.load(Ordering::Relaxed);
        let free = self.capacity().saturating_sub(tail.wrapping_sub(head));
        let count = samples.len().min(free);
        let mask = self.inner.mask;
        for (i, &s) in samples[..count].iter().enumerate() {
            let idx = (tail.wrapping_add(i)) & mask;
            unsafe {
                *self.inner.buf[idx].get() = s;
            }
        }
        self.inner
            .tail
            .store(tail.wrapping_add(count), Ordering::Release);
        count
    }
}

impl SpscConsumer {
    pub fn available_len(&self) -> usize {
        let tail = self.inner.tail.load(Ordering::Acquire);
        let head = self.inner.head.load(Ordering::Relaxed);
        tail.wrapping_sub(head)
    }

    /// Pop up to `out.len()` samples without blocking. Returns the count read.
    pub fn pop_slice(&mut self, out: &mut [f32]) -> usize {
        let tail = self.inner.tail.load(Ordering::Acquire);
        let head = self.inner.head.load(Ordering::Relaxed);
        let avail = tail.wrapping_sub(head);
        let count = out.len().min(avail);
        let mask = self.inner.mask;
        for (i, slot) in out[..count].iter_mut().enumerate() {
            let idx = (head.wrapping_add(i)) & mask;
            unsafe {
                *slot = *self.inner.buf[idx].get();
            }
        }
        self.inner
            .head
            .store(head.wrapping_add(count), Ordering::Release);
        count
    }

    /// Discard `count` oldest samples (bounded by available).
    pub fn skip(&mut self, count: usize) -> usize {
        let tail = self.inner.tail.load(Ordering::Acquire);
        let head = self.inner.head.load(Ordering::Relaxed);
        let avail = tail.wrapping_sub(head);
        let drop_n = count.min(avail);
        self.inner
            .head
            .store(head.wrapping_add(drop_n), Ordering::Release);
        drop_n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_ring_handles_wraparound_and_backpressure() {
        let (mut tx, mut rx) = create_spsc_ring(256);
        assert_eq!(tx.capacity(), 256);

        let input: Vec<f32> = (0..200).map(|i| i as f32 * 0.25).collect();
        assert_eq!(tx.push_slice(&input), 200);
        assert_eq!(rx.available_len(), 200);

        let mut out = vec![0.0f32; 120];
        assert_eq!(rx.pop_slice(&mut out), 120);
        assert_eq!(&out[..], &input[..120]);

        // Push across wraparound boundary
        let input2: Vec<f32> = (0..176).map(|i| -(i as f32)).collect();
        assert_eq!(tx.push_slice(&input2), 176);
        assert_eq!(rx.available_len(), 256);
        // Full ring drops overflow cleanly without blocking
        assert_eq!(tx.push_slice(&[1.0, 2.0]), 0);

        let mut rest = vec![0.0f32; 256];
        assert_eq!(rx.pop_slice(&mut rest), 256);
        assert_eq!(&rest[..80], &input[120..200]);
        assert_eq!(&rest[80..], &input2[..]);
    }
}
