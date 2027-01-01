/// The physical address was not backed by anything: becomes an external abort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusError;

/// The interrupt controller's system-register interface, as seen by one core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gic {
    /// ICC_IAR1_EL1: acknowledge the highest pending interrupt.
    Iar,
    /// ICC_HPPIR1_EL1
    Hppir,
    /// ICC_EOIR1_EL1
    Eoir,
    /// ICC_DIR_EL1
    Dir,
    /// ICC_PMR_EL1
    Pmr,
    /// ICC_BPR1_EL1
    Bpr,
    /// ICC_CTLR_EL1
    Ctlr,
    /// ICC_IGRPEN1_EL1
    Igrpen,
    /// ICC_RPR_EL1
    Rpr,
    /// ICC_SGI1R_EL1
    Sgi,
}

/// The physical address space and the interrupt controller. `size` is 1, 2, 4 or 8 bytes; values
/// are little-endian and zero-extended.
pub trait Bus {
    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError>;
    fn store(&mut self, addr: u64, size: u8, value: u64) -> Result<(), BusError>;
    /// Main RAM: host pointer, length, physical base. It must not move while the CPU exists.
    fn ram(&mut self) -> (*mut u8, usize, u64);
    /// Other cores run at the same time, in other processes or Workers.
    #[inline(always)]
    fn shared(&self) -> bool {
        false
    }
    fn gic_read(&mut self, core: usize, reg: Gic) -> u64;
    fn gic_write(&mut self, core: usize, reg: Gic, v: u64);
    /// The level of a core's private interrupt (the timer).
    fn set_ppi(&mut self, core: usize, irq: u32, level: bool);
    /// Whether an interrupt is signalled to this core.
    fn irq_line(&mut self, core: usize) -> bool;
    /// A broadcast TLB or instruction-cache invalidation: tell the other cores. `op` is opaque to
    /// the bus and goes to [`crate::Cpu::remote`] there. `asid`: only that address space is concerned,
    /// so a core running another one may do it later, before it enters this one (see `enter`).
    fn broadcast(&mut self, _core: usize, _op: [u64; 2], _asid: Option<u16>) {}
    /// The core is about to use this address space: returns what others want done before.
    fn enter(&mut self, _core: usize, _asid: u16) -> Vec<[u64; 2]> {
        Vec::new()
    }
    /// Wait until the other cores have done what this one broadcast: `None` once they have, else
    /// what they want from this core meanwhile (call again after doing it).
    fn sync(&mut self, _core: usize) -> Option<Vec<[u64; 2]>> {
        None
    }
}
