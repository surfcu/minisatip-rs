//! Byte FIFO with one read index per reader (`SFIFO`, `fifo_push`, `fifo_pop_offset`).

/// Ring buffer addressed by monotonic indices, backed lazily on first push.
#[derive(Clone, Debug)]
pub struct Fifo {
    capacity: usize,
    data: Vec<u8>,
    pub write_index: u64,
    /// `SFIFO::file`/`SFIFO::line`, reported by `fifo_pop_offset` (fifo.cpp:93).
    origin_file: &'static str,
    origin_line: u32,
}

impl Fifo {
    /// `#[track_caller]` supplies the nearest Rust equivalent of the
    /// `__FILE__`/`__LINE__` pair `create_fifo` stores in `SFIFO`.
    #[track_caller]
    pub fn new(size: usize) -> Self {
        let origin = std::panic::Location::caller();
        Self {
            capacity: size,
            data: Vec::new(),
            write_index: 0,
            origin_file: origin.file(),
            origin_line: origin.line(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Resets the write cursor (`fifo_reset`), discarding buffered output on tune shed.
    pub fn reset(&mut self) {
        self.write_index = 0;
    }

    /// Resets the write cursor and releases the backing buffer when idle.
    pub fn release(&mut self) {
        self.write_index = 0;
        self.data = Vec::new();
    }

    /// The backing ring buffer (`d->fifo.data`), for the debug packet dumps.
    pub fn raw_data(&self) -> &[u8] {
        &self.data
    }

    /// Appends, overwriting the oldest bytes when full (`fifo_push_force`).
    pub fn push(&mut self, src: &[u8]) -> usize {
        let cap = self.capacity;
        if cap == 0 || src.is_empty() {
            return 0;
        }
        if self.data.is_empty() {
            self.data = vec![0; cap];
        }
        let total = src.len();
        // If src exceeds capacity, only the last `cap` bytes survive in the ring.
        let (tail, start_idx) = if total > cap {
            let skip = total - cap;
            (&src[skip..], self.write_index.wrapping_add(skip as u64))
        } else {
            (src, self.write_index)
        };
        let off = (start_idx % cap as u64) as usize;
        let first = tail.len().min(cap - off);
        self.data[off..off + first].copy_from_slice(&tail[..first]);
        if tail.len() > first {
            self.data[..tail.len() - first].copy_from_slice(&tail[first..]);
        }
        self.write_index = self.write_index.wrapping_add(total as u64);
        total
    }

    /// Copies up to `dst.len()` bytes from `read_index`, advancing it.
    pub fn pop_offset(&self, dst: &mut [u8], read_index: &mut u64, adapter: i64) -> usize {
        let cap = self.capacity;
        if cap == 0 || self.data.is_empty() {
            return 0;
        }
        let cap_u64 = cap as u64;
        if *read_index + cap_u64 < self.write_index {
            // fifo.cpp:91-97
            if *read_index > 0 {
                let lost = self.write_index - cap_u64 - *read_index;
                ms_log::log!(
                    "Lost {} bytes in fifo created at {}:{}",
                    lost,
                    self.origin_file,
                    self.origin_line
                );
                ms_log::diag::count_fifo_overflow(adapter, lost);
            }
            *read_index = self.write_index - cap_u64;
        }
        let avail = self.write_index.saturating_sub(*read_index) as usize;
        let n = avail.min(dst.len());
        if n == 0 {
            return 0;
        }
        let off = (*read_index % cap_u64) as usize;
        let first = n.min(cap - off);
        dst[..first].copy_from_slice(&self.data[off..off + first]);
        if n > first {
            dst[first..n].copy_from_slice(&self.data[..n - first]);
        }
        *read_index += n as u64;
        n
    }
}

#[cfg(test)]
mod tests {
    use super::Fifo;

    // Ported from tests/test_utils.cpp:76 (test_fifo, f3); the push cases test
    // the output FIFO in ms-net (tests/ported_test_utils.rs).
    #[test]
    fn test_fifo_pop_offset() {
        let mut f3 = Fifo::new(100);
        f3.push(&[0u8; 50]);
        let mut offset = 30;
        let mut out = [0u8; 50];
        assert_eq!(
            f3.pop_offset(&mut out, &mut offset, 0),
            20,
            "Expected fifo_pop_offset to cap to write_index - offset (20 bytes)"
        );
        assert_eq!(offset, 50, "Expected offset to advance to write_index (50)");
    }

    #[test]
    fn fifo_wraparound_and_overwrite_match_byte_ring() {
        let mut fifo = Fifo::new(16);
        let first: Vec<u8> = (0u8..12).collect();
        assert_eq!(fifo.push(&first), 12);
        let mut ri = 8;
        let wrap: Vec<u8> = (12u8..22).collect();
        assert_eq!(fifo.push(&wrap), 10);
        let mut out = [0u8; 16];
        assert_eq!(fifo.pop_offset(&mut out, &mut ri, 0), 14);
        assert_eq!(&out[..14], &(8u8..22).collect::<Vec<_>>()[..]);
        assert_eq!(ri, 22);

        // Push larger than capacity keeps the final `cap` bytes aligned to write_index.
        let big: Vec<u8> = (0u8..40).collect();
        assert_eq!(fifo.push(&big), 40);
        let mut out2 = [0u8; 16];
        assert_eq!(fifo.pop_offset(&mut out2, &mut ri, 0), 16);
        assert_eq!(&out2[..], &(24u8..40).collect::<Vec<_>>()[..]);
        assert_eq!(ri, 62);
    }

    #[test]
    fn fifo_allocates_lazily_and_releases_on_idle() {
        let mut fifo = Fifo::new(1024);
        assert_eq!(fifo.capacity(), 1024);
        assert!(fifo.raw_data().is_empty());
        let mut ri = 0;
        let mut out = [0u8; 16];
        assert_eq!(fifo.pop_offset(&mut out, &mut ri, 0), 0);
        assert!(fifo.raw_data().is_empty());

        assert_eq!(fifo.push(b"abcd"), 4);
        assert_eq!(fifo.raw_data().len(), 1024);
        assert_eq!(fifo.pop_offset(&mut out, &mut ri, 0), 4);
        assert_eq!(&out[..4], b"abcd");

        fifo.release();
        assert_eq!(fifo.write_index, 0);
        assert!(fifo.raw_data().is_empty());
        assert_eq!(fifo.capacity(), 1024);
    }
}
