//! Bit-level reading and writing in Deflate's order (least significant bit first).

/// Writes bits least-significant-first, as Deflate stores them.
pub struct BitWriter {
    /// The bits written, but for the last 0 to 31, which `acc` holds.
    pub out: Vec<u8>,
    acc: u64,
    n: u32,
    /// The furthest bit a reader may have fetched that loads a Huffman table's longest code length before each
    /// code (Poppler's FlateStream does): the largest start of a Huffman code plus that length. `write_stored`
    /// keeps a stored block's length out of those bits.
    pub(crate) reach: u64,
}

impl BitWriter {
    pub fn new() -> Self {
        BitWriter { out: Vec::new(), acc: 0, n: 0, reach: 0 }
    }

    /// Room for `cap` bytes taken at the start, where memory has it: a hint, so no room is no abort here (the
    /// output then grows as it is written).
    pub fn with_capacity(cap: usize) -> Self {
        let mut out = Vec::new();
        let _ = out.try_reserve_exact(cap);
        BitWriter { out, acc: 0, n: 0, reach: 0 }
    }

    /// Room for `bits` more bits written with `put`, asked for without an abort before them: the capacity their
    /// words would grow the output to one by one (each asks for 4 bytes, which doubles a full output, to 8 bytes
    /// at least), so no `put` among them grows it and the capacity after them is the one it always was.
    pub fn room(&mut self, bits: u64) -> Result<(), std::collections::TryReserveError> {
        let words = (self.n as u64 + bits) / 32;
        let Some(need) = usize::try_from(words * 4).ok().and_then(|b| b.checked_add(self.out.len())) else {
            return super::room(&mut self.out, usize::MAX, true);
        };
        let mut cap = self.out.capacity();
        if need <= cap {
            return Ok(());
        }
        while cap < need {
            cap = cap.saturating_mul(2).max(8);
        }
        let more = cap - self.out.len();
        super::room(&mut self.out, more, true)
    }

    /// Room for the bytes `align` adds, asked for as `align` asks for them.
    pub fn align_room(&mut self) -> Result<(), std::collections::TryReserveError> {
        super::room(&mut self.out, self.n.div_ceil(8) as usize, false)
    }

    /// Writes the low `count` bits of `value` (count <= 32).
    #[inline]
    pub fn put(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32);
        debug_assert!(count == 32 || value >> count == 0);
        self.acc |= (value as u64) << self.n;
        self.n += count;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    /// Appends whole bytes (after `align`).
    pub fn put_bytes(&mut self, bytes: &[u8]) {
        debug_assert!(self.n == 0);
        self.out.extend_from_slice(bytes);
    }

    /// Pads with zero bits to the next byte boundary.
    pub fn align(&mut self) {
        self.out.extend_from_slice(&self.acc.to_le_bytes()[..self.n.div_ceil(8) as usize]);
        self.acc = 0;
        self.n = 0;
    }

    /// Number of bits written so far.
    pub fn bit_len(&self) -> u64 {
        self.out.len() as u64 * 8 + self.n as u64
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.align();
        self.out
    }
}

#[cfg(test)]
mod room_tests {
    use super::BitWriter;

    #[test]
    fn room_takes_the_capacities_the_writes_take_and_no_write_grows_the_output() {
        let mut s = 7u64;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for hint in [0usize, 1, 3, 5, 64, 1000, 4097] {
            // `a` only writes; `b` takes its room before each run of writes, then aligns and adds bytes as a
            // stored block does.
            let (mut a, mut b) = (BitWriter::with_capacity(hint), BitWriter::with_capacity(hint));
            for _ in 0..400 {
                let counts: Vec<u32> = (0..rnd() % 3000).map(|_| (rnd() % 33) as u32).collect();
                b.room(counts.iter().map(|&c| c as u64).sum()).unwrap();
                let cap = b.out.capacity();
                for &c in &counts {
                    let v = if c == 32 { rnd() as u32 } else { rnd() as u32 & ((1u32 << c) - 1) };
                    a.put(v, c);
                    b.put(v, c);
                }
                assert_eq!(b.out.capacity(), cap, "a write grew the output");
                assert_eq!(a.out.capacity(), b.out.capacity(), "another capacity than the writes take");
                if rnd() % 4 == 0 {
                    let bytes: Vec<u8> = (0..rnd() % 70_000).map(|_| rnd() as u8).collect();
                    a.align();
                    a.put_bytes(&bytes);
                    b.align_room().unwrap();
                    b.align();
                    super::super::room(&mut b.out, bytes.len(), false).unwrap();
                    b.put_bytes(&bytes);
                    assert_eq!(a.out.capacity(), b.out.capacity());
                }
            }
            assert_eq!(a.out, b.out);
        }
    }
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads bits least-significant-first. Reading past the end is an error (no silent zero padding),
/// so a truncated stream is always noticed.
#[derive(Clone, Copy)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // next byte to load into acc
    acc: u64,
    n: u32, // valid bits in acc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndOfInput;

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, acc: 0, n: 0 }
    }

    #[inline]
    fn refill(&mut self) {
        while self.n <= 56 && self.pos < self.data.len() {
            self.acc |= (self.data[self.pos] as u64) << self.n;
            self.pos += 1;
            self.n += 8;
        }
    }

    /// Makes at least 56 bits available at once, if the input has 8 bytes more (true). (The bits above `n` that
    /// this leaves in `acc` are the input's next ones, which the next refill puts there again.) Never with all 64
    /// bits full: `consume` one first.
    #[inline(always)]
    pub fn refill_word(&mut self) -> bool {
        debug_assert!(self.n < 64);
        let Some(w) = self.data.get(self.pos..).and_then(|d| d.first_chunk()) else { return false };
        self.acc |= u64::from_le_bytes(*w) << self.n;
        self.pos += (63 - self.n) as usize / 8;
        self.n |= 56;
        true
    }

    /// Makes at least `count` bits available if the input has them.
    #[inline]
    pub fn need(&mut self, count: u32) -> Result<(), EndOfInput> {
        if self.n < count {
            self.refill();
            if self.n < count {
                return Err(EndOfInput);
            }
        }
        Ok(())
    }

    /// Bits available without reading past the end (up to 57).
    #[inline]
    pub fn available(&mut self) -> u32 {
        if self.n <= 56 {
            self.refill();
        }
        self.n
    }

    #[inline]
    pub fn peek(&self, count: u32) -> u32 {
        (self.acc & ((1u64 << count) - 1)) as u32
    }

    #[inline]
    pub fn consume(&mut self, count: u32) {
        debug_assert!(count <= self.n);
        self.acc >>= count;
        self.n -= count;
    }

    /// `count` bits that are known to be available.
    #[inline(always)]
    pub fn take(&mut self, count: u32) -> u32 {
        let v = self.peek(count);
        self.consume(count);
        v
    }

    #[inline]
    pub fn get(&mut self, count: u32) -> Result<u32, EndOfInput> {
        if count == 0 {
            return Ok(0);
        }
        self.need(count)?;
        let v = self.peek(count);
        self.consume(count);
        Ok(v)
    }

    /// Drops the bits up to the next byte boundary.
    pub fn align(&mut self) {
        let drop = self.n % 8;
        self.consume(drop);
    }

    /// Byte offset just after the last bit consumed (after `align`, exact).
    pub fn byte_pos(&self) -> usize {
        self.pos - (self.n as usize / 8)
    }

    /// For stored blocks: after `align`, reads raw bytes.
    pub fn take_bytes(&mut self, len: usize) -> Result<&'a [u8], EndOfInput> {
        debug_assert!(self.n.is_multiple_of(8));
        let start = self.byte_pos();
        let end = start.checked_add(len).ok_or(EndOfInput)?;
        if end > self.data.len() {
            return Err(EndOfInput);
        }
        self.acc = 0;
        self.n = 0;
        self.pos = end;
        Ok(&self.data[start..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_memory_has_none_for_is_no_error() {
        // A capacity no memory holds is only a hint: the writer starts empty and writes the same bytes.
        let write = |mut w: BitWriter| {
            for i in 0..5000u32 {
                w.put(i & 0x1ff, 9);
            }
            w.align();
            w.put_bytes(b"end");
            w.finish()
        };
        assert_eq!(write(BitWriter::with_capacity(usize::MAX)), write(BitWriter::new()));
    }
}
