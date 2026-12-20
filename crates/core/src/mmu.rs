//! Sv39 address translation with a small direct-mapped TLB.

use crate::bus::Bus;
use crate::cpu::{Access, Cpu, Exception, Prv, CAUSE_FETCH_ACCESS, CAUSE_FETCH_PAGE, CAUSE_LOAD_ACCESS, CAUSE_LOAD_PAGE, CAUSE_STORE_ACCESS, CAUSE_STORE_PAGE};
use crate::csr::{MPP, MPP_SHIFT, MPRV, MXR, SUM};

const PTE_V: u64 = 1;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;
const PPN_MASK: u64 = (1 << 44) - 1;

pub(crate) const TLB_SIZE: usize = 256;

/// One cached 4 KiB translation. `tag` encodes the virtual page *and* the
/// context it was checked in (effective privilege, SUM, MXR), so changing
/// those never needs a flush; only satp writes and sfence.vma do.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct TlbEntry {
    tag: u64,
    ppn: u64,
}

impl TlbEntry {
    const INVALID: Self = Self { tag: u64::MAX, ppn: 0 };
}

/// Separate direct-mapped arrays for fetch / load / store: a page that is
/// readable but not yet dirty must still take the slow path on its first store.
#[repr(C)] // compiled code (jit.rs) indexes `sets` directly: [kind][vpn & 255] of 16-byte entries
pub(crate) struct Tlb {
    sets: [[TlbEntry; TLB_SIZE]; 3],
    /// Last code page: `vpn << 2 | prv` and its physical page base. Reset with the TLB.
    pub(crate) fetch_tag: u64,
    pub(crate) fetch_page: u64,
}

impl Tlb {
    pub(crate) fn new() -> Box<Self> {
        Box::new(Self { sets: [[TlbEntry::INVALID; TLB_SIZE]; 3], fetch_tag: u64::MAX, fetch_page: 0 })
    }
    pub(crate) fn flush(&mut self) {
        self.sets = [[TlbEntry::INVALID; TLB_SIZE]; 3];
        self.fetch_tag = u64::MAX;
    }
}

fn kind(a: Access) -> usize {
    match a {
        Access::Fetch => 0,
        Access::Load => 1,
        Access::Store => 2,
    }
}

fn page_fault(a: Access) -> u64 {
    match a {
        Access::Fetch => CAUSE_FETCH_PAGE,
        Access::Load => CAUSE_LOAD_PAGE,
        Access::Store => CAUSE_STORE_PAGE,
    }
}
fn access_fault(a: Access) -> u64 {
    match a {
        Access::Fetch => CAUSE_FETCH_ACCESS,
        Access::Load => CAUSE_LOAD_ACCESS,
        Access::Store => CAUSE_STORE_ACCESS,
    }
}

impl<B: Bus> Cpu<B> {
    pub(crate) fn effective_prv(&self, a: Access) -> Prv {
        let st = self.csr.mstatus;
        if a != Access::Fetch && st & MPRV != 0 {
            match (st & MPP) >> MPP_SHIFT {
                3 => Prv::M,
                1 => Prv::S,
                _ => Prv::U,
            }
        } else {
            self.prv
        }
    }

    /// The context bits a TLB tag carries (the low 4 bits): privilege, SUM, MXR.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))] // only the wasm JIT calls this
    pub(crate) fn translation_ctx(&self, prv: Prv) -> u64 {
        let st = self.csr.mstatus;
        prv as u64 | (st & SUM != 0) as u64 * 4 | (st & MXR != 0) as u64 * 8
    }

    /// Address of the TLB arrays, for compiled code.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))] // only the wasm JIT calls this
    pub(crate) fn tlb_addr(&self) -> u64 {
        &*self.tlb as *const Tlb as usize as u64
    }

    #[inline(always)]
    pub(crate) fn translate(&mut self, va: u64, a: Access) -> Result<u64, Exception> {
        let prv = self.effective_prv(a);
        let satp = self.csr.satp;
        if prv == Prv::M || satp >> 60 == 0 {
            return Ok(va);
        }
        let st = self.csr.mstatus;
        let vpn = va >> 12;
        let ctx = prv as u64 | (st & SUM != 0) as u64 * 4 | (st & MXR != 0) as u64 * 8;
        let tag = vpn << 4 | ctx;
        let slot = (vpn as usize) & (TLB_SIZE - 1);
        let e = self.tlb.sets[kind(a)][slot];
        if e.tag == tag {
            return Ok(e.ppn << 12 | (va & 0xfff));
        }
        self.walk(va, a, prv, tag, slot)
    }

    /// The physical address of `va` if it can be had without a page-table walk, for fetching
    /// (no side effects: a miss just says "not now").
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    pub(crate) fn probe_fetch(&self, va: u64) -> Option<u64> {
        let prv = self.prv;
        if prv == Prv::M || self.csr.satp >> 60 == 0 {
            return Some(va);
        }
        let vpn = va >> 12;
        let e = self.tlb.sets[0][(vpn as usize) & (TLB_SIZE - 1)];
        (e.tag == vpn << 4 | self.translation_ctx(prv)).then(|| e.ppn << 12 | (va & 0xfff))
    }

    #[inline(never)]
    fn walk(&mut self, va: u64, a: Access, prv: Prv, tag: u64, slot: usize) -> Result<u64, Exception> {
        self.stats.tlb_misses += 1;
        let satp = self.csr.satp;
        let st = self.csr.mstatus;
        let pf = Exception { cause: page_fault(a), tval: va };
        if (((va as i64) << 25) >> 25) as u64 != va {
            return Err(pf);
        }
        let mut table = satp & PPN_MASK;
        let mut level = 2u32;
        loop {
            let idx = (va >> (12 + 9 * level)) & 0x1ff;
            let pte_addr = (table << 12) + idx * 8;
            let pte = self.bus.load(pte_addr, 8).map_err(|_| Exception { cause: access_fault(a), tval: va })?;
            if pte & PTE_V == 0 || (pte & PTE_R == 0 && pte & PTE_W != 0) || pte >> 54 != 0 {
                return Err(pf);
            }
            let ppn = (pte >> 10) & PPN_MASK;
            if pte & (PTE_R | PTE_X) == 0 {
                if level == 0 {
                    return Err(pf);
                }
                level -= 1;
                table = ppn;
                continue;
            }
            let user_ok = if prv == Prv::U {
                pte & PTE_U != 0
            } else {
                pte & PTE_U == 0 || (st & SUM != 0 && a != Access::Fetch)
            };
            let perm_ok = match a {
                Access::Fetch => pte & PTE_X != 0,
                Access::Load => pte & PTE_R != 0 || (st & MXR != 0 && pte & PTE_X != 0),
                Access::Store => pte & PTE_W != 0,
            };
            let low_mask = (1u64 << (9 * level)) - 1;
            if !user_ok || !perm_ok || ppn & low_mask != 0 {
                return Err(pf);
            }
            // Hardware A/D update, like QEMU: set the bits instead of faulting.
            let want = pte | PTE_A | if a == Access::Store { PTE_D } else { 0 };
            if want != pte {
                self.bus.store(pte_addr, 8, want).map_err(|_| Exception { cause: access_fault(a), tval: va })?;
            }
            let ppn = (ppn & !low_mask) | ((va >> 12) & low_mask);
            self.tlb.sets[kind(a)][slot] = TlbEntry { tag, ppn };
            return Ok((ppn << 12) | (va & 0xfff));
        }
    }
}
