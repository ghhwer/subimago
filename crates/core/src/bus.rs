/// The physical address was not backed by anything (or the device refused the
/// access). The CPU turns this into the right access-fault exception.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusError;

/// The physical address space seen by the CPU. `size` is 1, 2, 4 or 8 bytes;
/// values are little-endian and zero-extended.
pub trait Bus {
    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError>;
    fn store(&mut self, addr: u64, size: u8, value: u64) -> Result<(), BusError>;

    /// Other harts access this bus at the same time (on other threads), so a read-modify-write
    /// must go through [`Bus::cas`] to be atomic.
    #[inline(always)]
    fn shared(&self) -> bool {
        false
    }

    /// Store `new` at `addr` if it still holds `old` (both zero-extended, `size` bytes), as one
    /// atomic step. `Ok(Ok(()))`: swapped; `Ok(Err(current))`: it held something else. The default
    /// is for a bus nobody else touches.
    fn cas(&mut self, addr: u64, size: u8, old: u64, new: u64) -> Result<Result<(), u64>, BusError> {
        let cur = self.load(addr, size)?;
        if cur == old {
            self.store(addr, size, new)?;
            Ok(Ok(()))
        } else {
            Ok(Err(cur))
        }
    }

    /// The main RAM as `(bytes, base address)`, if it is one flat region.
    /// Lets the CPU skip the generic `load`/`store` for ordinary memory.
    #[inline(always)]
    fn ram(&mut self) -> Option<(&mut [u8], u64)> {
        None
    }
}

/// Flat RAM mapped at `base`.
pub struct Ram {
    pub base: u64,
    pub data: Vec<u8>,
}

impl Ram {
    pub fn new(base: u64, len: usize) -> Self {
        Self { base, data: vec![0; len] }
    }

    fn range(&self, addr: u64, size: u8) -> Option<std::ops::Range<usize>> {
        let off = addr.checked_sub(self.base)? as usize;
        let end = off.checked_add(size as usize)?;
        (end <= self.data.len()).then_some(off..end)
    }

    /// Copy `bytes` into RAM at physical address `addr`.
    pub fn write_bytes(&mut self, addr: u64, bytes: &[u8]) {
        let off = (addr - self.base) as usize;
        self.data[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

impl Bus for Ram {
    #[inline(always)]
    fn ram(&mut self) -> Option<(&mut [u8], u64)> {
        Some((&mut self.data, self.base))
    }

    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError> {
        let r = self.range(addr, size).ok_or(BusError)?;
        let mut buf = [0u8; 8];
        buf[..size as usize].copy_from_slice(&self.data[r]);
        Ok(u64::from_le_bytes(buf))
    }

    fn store(&mut self, addr: u64, size: u8, value: u64) -> Result<(), BusError> {
        let r = self.range(addr, size).ok_or(BusError)?;
        self.data[r].copy_from_slice(&value.to_le_bytes()[..size as usize]);
        Ok(())
    }
}
