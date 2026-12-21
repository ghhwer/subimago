//! Runs the official riscv-tests ISA binaries (rv64ui/um/ua/uc/mi/si, `-p-` and
//! `-v-` variants) on the core. Binaries come from `scripts/fetch-riscv-tests.sh`
//! into image/cache/isa; with none present this test reports and passes.
//!
//! Convention: the test writes `tohost`; value 1 = pass, `(n << 1) | 1` = test n failed.

use std::{fs, path::PathBuf};
use subimago_core::{Bus, Cpu, Ram};

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 64 << 20;
const MAX_STEPS: u64 = 20_000_000;

fn u16le(b: &[u8], o: usize) -> usize { u16::from_le_bytes(b[o..o + 2].try_into().unwrap()) as usize }
fn u32le(b: &[u8], o: usize) -> usize { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize }
fn u64le(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// Minimal ELF64-LE loader: PT_LOAD segments into RAM, plus the `tohost` symbol.
fn load(elf: &[u8], ram: &mut Ram) -> (u64, u64) {
    assert_eq!(&elf[..4], b"\x7fELF");
    let entry = u64le(elf, 24);
    let (phoff, shoff) = (u64le(elf, 32) as usize, u64le(elf, 40) as usize);
    let (phentsize, phnum) = (u16le(elf, 54), u16le(elf, 56));
    let (shentsize, shnum) = (u16le(elf, 58), u16le(elf, 60));
    for i in 0..phnum {
        let p = phoff + i * phentsize;
        if u32le(elf, p) != 1 { continue; } // PT_LOAD
        let (off, paddr, filesz) = (u64le(elf, p + 8) as usize, u64le(elf, p + 24), u64le(elf, p + 32) as usize);
        if filesz > 0 { ram.write_bytes(paddr, &elf[off..off + filesz]); }
    }
    let mut tohost = None;
    for i in 0..shnum {
        let sh = shoff + i * shentsize;
        if u32le(elf, sh + 4) != 2 { continue; } // SHT_SYMTAB
        let (off, size, link) = (u64le(elf, sh + 24) as usize, u64le(elf, sh + 32) as usize, u32le(elf, sh + 40));
        let strtab = shoff + link * shentsize;
        let str_off = u64le(elf, strtab + 24) as usize;
        for s in (off..off + size).step_by(24) {
            let name_at = str_off + u32le(elf, s);
            let end = elf[name_at..].iter().position(|&c| c == 0).unwrap();
            if &elf[name_at..name_at + end] == b"tohost" { tohost = Some(u64le(elf, s + 8)); }
        }
    }
    (entry, tohost.expect("no tohost symbol"))
}

/// mode 0: `step`, 1: `step_block`, 2: `step_block` with the native JIT compiling every block it can.
fn run_one(path: &PathBuf, mode: u8) -> Result<(), String> {
    let elf = fs::read(path).unwrap();
    let mut ram = Ram::new(BASE, RAM_SIZE);
    let (entry, tohost) = load(&elf, &mut ram);
    let mut cpu = Cpu::new(ram, entry);
    if mode == 2 {
        cpu.jit_enable(0);
        cpu.jit_set_threshold(1);
    }
    for step in 0..MAX_STEPS {
        if mode > 0 { cpu.step_block(64); } else { cpu.step(); }
        // Cheap enough: one aligned RAM read per instruction.
        let v = cpu.bus.load(tohost, 8).unwrap();
        if v != 0 {
            return if v == 1 { Ok(()) } else { Err(format!("tohost={v:#x} (test #{}) after {step} steps, pc={:#x}", v >> 1, cpu.pc)) };
        }
    }
    Err(format!("timeout, pc={:#x} mcause={:#x}", cpu.pc, cpu.csr.mcause))
}

#[test]
fn official_isa_tests() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../image/cache/isa");
    let Ok(rd) = fs::read_dir(&dir) else {
        eprintln!("riscv-tests: {} not found; run scripts/fetch-riscv-tests.sh (skipping)", dir.display());
        return;
    };
    // Not implemented: debug triggers (tselect/tdata).
    let skip = |n: &str| n.contains("breakpoint");
    let mut files: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    files.sort();
    let (mut pass, mut failures) = (0, Vec::new());
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("rv64") || name.contains('.') || skip(&name) { continue; }
        // Mode 2 only does something where the native JIT exists (elsewhere it is mode 1 again).
        for mode in [0, 1, 2] {
            match run_one(&f, mode) {
                Ok(()) => pass += 1,
                Err(e) => failures.push(format!("{name} (mode {mode}): {e}")),
            }
        }
    }
    eprintln!("riscv-tests: {pass} passed, {} failed", failures.len());
    assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));
}
