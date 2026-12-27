//! Reusable application PCM storage.
//! PcmPool allocates a fixed number of sample vectors before capture begins. Each vector has room for one complete native input block. Taking a block transfers exclusive ownership to its consumer without copying the samples.
//! PcmBlock is read-only outside this module. Its destructor returns storage through a bounded channel without waiting. Channel disconnection releases the allocation normally, so queued blocks can outlive the audio owner.
//! Pool exhaustion returns None. The capture owner counts a discontinuity and requeues its native buffer. The pool therefore bounds PCM memory independently of decoder throughput.
//! Driver-facing buffers are separate allocations. Pool storage is filled on the owner thread after a native input buffer has been returned to it.

use std::ops::Deref;
use std::sync::mpsc;

/// Exclusive PCM storage carried through application and decoder queues.
/// Deref exposes a read-only sample slice. Dropping the block attempts one nonblocking storage return. That return touches the channel only.
pub struct PcmBlock {
    samples: Vec<i16>,
    limit: usize,
    returned: mpsc::SyncSender<Vec<i16>>,
}

impl PcmBlock {
    /// Replaces the visible samples using the existing digital scaling rule.
    /// The caller supplies a finite gain validated by stream construction. Rounding and signed PCM rail clamping match the output scaling path. The length bound keeps each allocation at its constructed capacity.
    pub(super) fn fill_scaled(&mut self, samples: &[i16], gain: f64) {
        assert!(
            samples.len() <= self.limit,
            "captured PCM exceeds reusable block capacity"
        );
        self.samples.clear();
        self.samples.extend(samples.iter().map(|sample| {
            (*sample as f64 * gain).round().clamp(-32768.0, 32767.0) as i16
        }));
    }
}

impl Deref for PcmBlock {
    type Target = [i16];

    fn deref(&self) -> &[i16] {
        &self.samples
    }
}

impl Drop for PcmBlock {
    fn drop(&mut self) {
        let samples = std::mem::take(&mut self.samples);
        // Full and disconnected channels both release the returned vector. Waiting here would couple decoder destruction to capture progress.
        let _ = self.returned.try_send(samples);
    }
}

/// Audio-thread owner of the available storage queue.
/// The sender is retained here as well as in checked-out blocks, so an empty queue remains connected while the pool exists. The total number of vectors is fixed; returning a vector keeps that count.
pub(super) struct PcmPool {
    available: mpsc::Receiver<Vec<i16>>,
    returned: mpsc::SyncSender<Vec<i16>>,
    block_samples: usize,
}

impl PcmPool {
    pub(super) fn new(block_samples: usize, count: usize) -> Self {
        assert!(block_samples > 0 && count > 0);
        let (returned, available) = mpsc::sync_channel::<Vec<i16>>(count);
        for _ in 0..count {
            returned.send(Vec::with_capacity(block_samples))
                .expect("new PCM pool receiver is connected");
        }
        Self { available, returned, block_samples }
    }

    /// Takes available storage or returns None immediately.
    pub(super) fn take(&self) -> Option<PcmBlock> {
        self.available.try_recv().ok().map(|samples| PcmBlock {
            samples,
            limit: self.block_samples,
            returned: self.returned.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_out_storage_bounds_the_pool() {
        let pool = PcmPool::new(8, 2);
        let first = pool.take().unwrap();
        let second = pool.take().unwrap();
        assert!(pool.take().is_none());

        drop(first);
        assert!(pool.take().is_some());
        drop(second);
    }

    #[test]
    fn returned_storage_keeps_its_allocation() {
        let pool = PcmPool::new(8, 1);
        let mut first = pool.take().unwrap();
        first.fill_scaled(&[100, -100], 1.0);
        let address = first.as_ptr();
        drop(first);

        let mut second = pool.take().unwrap();
        second.fill_scaled(&[200, -200, 0], 1.0);
        assert_eq!(second.as_ptr(), address);
        assert_eq!(&*second, &[200, -200, 0]);
    }

    #[test]
    fn scaling_preserves_signed_pcm_rules() {
        let pool = PcmPool::new(8, 1);
        let mut block = pool.take().unwrap();
        block.fill_scaled(&[-20000, 0, 20000], 2.0);
        assert_eq!(&*block, &[i16::MIN, 0, i16::MAX]);
        block.fill_scaled(&[1001, -1001], 0.5);
        assert_eq!(&*block, &[501, -501]);
    }

    #[test]
    fn a_block_can_be_released_after_its_pool() {
        let pool = PcmPool::new(8, 1);
        let block = pool.take().unwrap();
        drop(pool);
        drop(block);
    }
}