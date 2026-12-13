//! A small MSB-first bit reader for parameter sets (Exp-Golomb included) and the removal of
//! emulation-prevention bytes.

use crate::error::{Result, invalid};

/// Removes the emulation-prevention bytes (`00 00 03` → `00 00`) of a NAL unit, giving its RBSP.
pub fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Reads bits most significant first from a byte slice.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    /// A reader at the first bit of `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bits not read yet.
    pub fn bits_left(&self) -> usize {
        self.data.len() * 8 - self.pos
    }

    /// One bit.
    pub fn read_bit(&mut self) -> Result<bool> {
        if self.pos >= self.data.len() * 8 {
            return invalid("bitstream ends too early");
        }
        let bit = (self.data[self.pos / 8] >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(bit == 1)
    }

    /// `n` bits (at most 64) as an unsigned number.
    pub fn read_bits(&mut self, n: u32) -> Result<u64> {
        if n > 64 {
            return invalid("more than 64 bits asked at once");
        }
        if self.bits_left() < n as usize {
            return invalid("bitstream ends too early");
        }
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.read_bit()?);
        }
        Ok(v)
    }

    /// Skips `n` bits.
    pub fn skip_bits(&mut self, n: usize) -> Result<()> {
        if self.bits_left() < n {
            return invalid("bitstream ends too early");
        }
        self.pos += n;
        Ok(())
    }

    /// An unsigned Exp-Golomb number (`ue(v)`).
    pub fn read_ue(&mut self) -> Result<u32> {
        let mut zeros = 0u32;
        while !self.read_bit()? {
            zeros += 1;
            if zeros > 31 {
                return invalid("Exp-Golomb code too long");
            }
        }
        let rest = self.read_bits(zeros)?;
        let v = (1u64 << zeros) - 1 + rest;
        u32::try_from(v).or_else(|_| invalid("Exp-Golomb value too large"))
    }

    /// A signed Exp-Golomb number (`se(v)`).
    pub fn read_se(&mut self) -> Result<i32> {
        let k = i64::from(self.read_ue()?);
        let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
        Ok(v as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_emulation_prevention() {
        assert_eq!(
            rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 0, 3]),
            vec![0, 0, 1, 0, 0, 0, 0]
        );
        assert_eq!(rbsp(&[1, 0, 3, 0]), vec![1, 0, 3, 0]);
    }

    #[test]
    fn reads_bits_and_exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 → ue 0, 1, 2, 3, 4 ; then bits
        let data = [0b1010_0110, 0b0100_0010, 0b1111_0000];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_ue().unwrap(), 0);
        assert_eq!(r.read_ue().unwrap(), 1);
        assert_eq!(r.read_ue().unwrap(), 2);
        assert_eq!(r.read_ue().unwrap(), 3);
        assert_eq!(r.read_ue().unwrap(), 4);
        assert_eq!(r.read_bits(4).unwrap(), 0b1110);
        assert_eq!(r.bits_left(), 3);
        assert!(r.read_bits(4).is_err());
    }

    #[test]
    fn reads_signed_exp_golomb() {
        // ue 1 → +1, ue 2 → -1, ue 3 → +2
        let data = [0b0100_1100, 0b1000_0000];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_se().unwrap(), 1);
        assert_eq!(r.read_se().unwrap(), -1);
        assert_eq!(r.read_se().unwrap(), 2);
    }

    #[test]
    fn rejects_runaway_codes() {
        let data = [0u8; 8];
        assert!(BitReader::new(&data).read_ue().is_err());
    }
}
