use super::*;
use crate::bus::Ram;
use crate::csr::*;

const BASE: u64 = 0x8000_0000;
const EBREAK: u32 = 0x0010_0073;
const C_EBREAK: u16 = 0x9002;

fn r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    f7 << 25 | rs2 << 20 | rs1 << 15 | f3 << 12 | rd << 7 | op
}
fn i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    ((imm as u32) & 0xfff) << 20 | rs1 << 15 | f3 << 12 | rd << 7 | op
}
fn s(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let v = imm as u32;
    ((v >> 5) & 0x7f) << 25 | rs2 << 20 | rs1 << 15 | f3 << 12 | (v & 0x1f) << 7 | 0x23
}
fn b(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let v = imm as u32;
    ((v >> 12) & 1) << 31 | ((v >> 5) & 0x3f) << 25 | rs2 << 20 | rs1 << 15 | f3 << 12 | ((v >> 1) & 0xf) << 8 | ((v >> 11) & 1) << 7 | 0x63
}
fn csrop(csr: u16, rs1: u32, f3: u32, rd: u32) -> u32 {
    (csr as u32) << 20 | rs1 << 15 | f3 << 12 | rd << 7 | 0x73
}
fn csrr(rd: u32, csr: u16) -> u32 {
    csrop(csr, 0, 2, rd)
}
fn amo(f5: u32, rs2: u32, rs1: u32, f3: u32, rd: u32) -> u32 {
    f5 << 27 | rs2 << 20 | rs1 << 15 | f3 << 12 | rd << 7 | 0x2f
}

fn words(ws: &[u32]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A machine with `main` at BASE and `handler` at BASE+0x100 (mtvec preset).
fn machine(main: &[u8], handler: &[u32]) -> Cpu<Ram> {
    let mut ram = Ram::new(BASE, 0x10000);
    ram.write_bytes(BASE, main);
    ram.write_bytes(BASE + 0x100, &words(handler));
    let mut cpu = Cpu::new(ram, BASE);
    cpu.csr.mtvec = BASE + 0x100;
    cpu
}

/// Run until the next instruction is an ebreak (never executed).
fn run(cpu: &mut Cpu<Ram>) {
    for _ in 0..100_000 {
        let w = cpu.bus.load(cpu.pc, 4).unwrap_or(0) as u32;
        if w == EBREAK || w & 0xffff == C_EBREAK as u32 {
            return;
        }
        cpu.step();
    }
    panic!("did not halt (pc={:#x}, mcause={:#x})", cpu.pc, cpu.csr.mcause);
}

fn run_prog(prog: &[u32], setup: impl FnOnce(&mut Cpu<Ram>)) -> Cpu<Ram> {
    let mut cpu = machine(&words(prog), &[EBREAK]);
    setup(&mut cpu);
    run(&mut cpu);
    assert_eq!(cpu.csr.mcause, 0, "unexpected trap at mepc={:#x}", cpu.csr.mepc);
    cpu
}

// ---------- integer base (carried over from phase 0) ----------

#[test]
fn sums_one_to_ten() {
    let cpu = run_prog(
        &[
            i(10, 0, 0, 1, 0x13),   // addi x1, x0, 10
            i(0, 0, 0, 2, 0x13),    // addi x2, x0, 0
            r(0, 1, 2, 0, 2, 0x33), // loop: add x2, x2, x1
            i(-1, 1, 0, 1, 0x13),   // addi x1, x1, -1
            b(-8, 0, 1, 1),         // bne x1, x0, loop
            EBREAK,
        ],
        |_| {},
    );
    assert_eq!(cpu.regs[2], 55);
}

#[test]
fn division_edge_cases() {
    let cpu = run_prog(
        &[r(1, 2, 1, 4, 3, 0x33), r(1, 2, 1, 6, 4, 0x33), r(1, 0, 1, 5, 5, 0x33), r(1, 0, 1, 4, 6, 0x33), EBREAK],
        |c| {
            c.regs[1] = i64::MIN as u64;
            c.regs[2] = -1i64 as u64;
        },
    );
    assert_eq!(cpu.regs[3], i64::MIN as u64);
    assert_eq!(cpu.regs[4], 0);
    assert_eq!(cpu.regs[5], u64::MAX);
    assert_eq!(cpu.regs[6], u64::MAX);
}

#[test]
fn mulh_variants() {
    let cpu = run_prog(&[r(1, 2, 1, 1, 3, 0x33), r(1, 2, 1, 2, 4, 0x33), r(1, 2, 1, 3, 5, 0x33), EBREAK], |c| {
        c.regs[1] = -2i64 as u64;
        c.regs[2] = 3;
    });
    assert_eq!((cpu.regs[3], cpu.regs[4], cpu.regs[5]), (u64::MAX, u64::MAX, 2));
}

#[test]
fn word_ops_sign_extend() {
    let cpu = run_prog(&[i(1, 1, 0, 2, 0x1b), r(0, 3, 1, 0, 4, 0x3b), EBREAK], |c| {
        c.regs[1] = 0x7fff_ffff;
        c.regs[3] = 0x7fff_ffff;
    });
    assert_eq!(cpu.regs[2], 0xffff_ffff_8000_0000);
    assert_eq!(cpu.regs[4], 0xffff_ffff_ffff_fffe);
}

#[test]
fn loads_sign_and_zero_extend() {
    let cpu = run_prog(
        &[i(0x1f0, 0, 0, 1, 0x13), s(0, 1, 2, 0), i(0, 2, 0, 3, 0x03), i(0, 2, 4, 4, 0x03), EBREAK],
        |c| c.regs[2] = BASE + 0x800,
    );
    assert_eq!(cpu.regs[3], -16i64 as u64);
    assert_eq!(cpu.regs[4], 0xf0);
}

#[test]
fn misaligned_access_works() {
    let mut cpu = run_prog(&[i(1, 1, 2, 3, 0x03), s(9, 4, 1, 2), EBREAK], |c| {
        c.regs[1] = BASE + 0x800;
        c.regs[4] = 0xaabb_ccdd;
        c.bus.write_bytes(BASE + 0x800, &[1, 2, 3, 4, 5, 6, 7, 8]);
    });
    assert_eq!(cpu.regs[3], 0x0504_0302); // lw at odd address
    assert_eq!(cpu.bus.load(BASE + 0x809, 4).unwrap(), 0xaabb_ccdd);
}

// ---------- CSRs, traps, privilege ----------

#[test]
fn csr_read_write() {
    let cpu = run_prog(
        &[
            csrop(0x340, 2, 1, 1), // csrrw x1, mscratch, x2
            csrr(3, 0x340),        // csrrs x3, mscratch, x0
            csrop(0x340, 0x1f, 6, 4), // csrrsi x4, mscratch, 31
            csrr(5, 0x340),
            EBREAK,
        ],
        |c| {
            c.csr.mscratch = 7;
            c.regs[2] = 0x1234;
        },
    );
    assert_eq!((cpu.regs[1], cpu.regs[3], cpu.regs[4], cpu.regs[5]), (7, 0x1234, 0x1234, 0x1234 | 0x1f));
}

#[test]
fn ecall_traps_to_mtvec() {
    let mut cpu = machine(&words(&[0x0000_0073]), &[csrr(5, 0x342), csrr(6, 0x341), EBREAK]);
    run(&mut cpu);
    assert_eq!(cpu.regs[5], 11); // ecall from M
    assert_eq!(cpu.regs[6], BASE);
    assert_eq!(cpu.prv, Prv::M);
    assert_eq!(cpu.csr.mstatus & MPP, MPP, "MPP records previous privilege (M)");
}

#[test]
fn mret_to_user_then_ecall() {
    let mut main = words(&[0x3020_0073]); // mret
    main.resize(0x200, 0);
    main.extend(words(&[0x0000_0073])); // user: ecall
    let mut cpu = machine(&main, &[csrr(5, 0x342), EBREAK]);
    cpu.csr.mepc = BASE + 0x200;
    run(&mut cpu);
    assert_eq!(cpu.regs[5], 8); // ecall from U
    assert_eq!(cpu.prv, Prv::M);
    assert_eq!((cpu.csr.mstatus & MPP) >> MPP_SHIFT, 0, "came from U");
    assert_eq!(cpu.csr.mepc, BASE + 0x200);
}

#[test]
fn delegated_exception_goes_to_s_mode() {
    let mut cpu = machine(&words(&[0x0000_0073]), &[EBREAK]);
    cpu.ram_write(BASE + 0x300, &words(&[csrr(5, 0x142), csrr(6, 0x141), EBREAK]));
    cpu.prv = Prv::U;
    cpu.csr.medeleg = 1 << 8;
    cpu.csr.stvec = BASE + 0x300;
    run(&mut cpu);
    assert_eq!((cpu.prv, cpu.regs[5], cpu.regs[6]), (Prv::S, 8, BASE));
    assert_eq!(cpu.csr.mepc, 0, "M-mode untouched");
    assert_eq!(cpu.csr.mstatus & SPP, 0, "SPP = U");
}

#[test]
fn user_cannot_touch_machine_csrs() {
    let mut cpu = machine(&words(&[csrr(1, 0x300)]), &[csrr(5, 0x342), csrr(6, 0x343), EBREAK]);
    cpu.prv = Prv::U;
    run(&mut cpu);
    assert_eq!(cpu.regs[5], CAUSE_ILLEGAL);
    assert_eq!(cpu.regs[6], csrr(1, 0x300) as u64);
}

#[test]
fn read_only_csr_write_is_illegal() {
    // csrrw x0, mhartid, x1 must trap; csrrs x2, mhartid, x0 (no write) must not.
    let mut cpu = machine(&words(&[csrr(2, 0xf14), csrop(0xf14, 1, 1, 0)]), &[csrr(5, 0x342), EBREAK]);
    run(&mut cpu);
    assert_eq!(cpu.regs[5], CAUSE_ILLEGAL);
}

#[test]
fn timer_interrupt_taken_when_enabled() {
    let mut cpu = machine(&words(&[i(1, 0, 0, 1, 0x13)]), &[EBREAK]);
    cpu.csr.mie = MTIP;
    cpu.csr.mip = MTIP;
    cpu.step(); // MIE clear in M-mode: not taken, addi executes
    assert_eq!((cpu.pc, cpu.regs[1]), (BASE + 4, 1));
    cpu.csr.mstatus |= MIE;
    cpu.step();
    assert_eq!(cpu.pc, BASE + 0x100);
    assert_eq!(cpu.csr.mcause, 1 << 63 | 7);
    assert_eq!(cpu.csr.mepc, BASE + 4);
    assert_eq!(cpu.csr.mstatus & MIE, 0);
    assert_ne!(cpu.csr.mstatus & MPIE, 0);
}

#[test]
fn interrupt_in_user_mode_ignores_mie() {
    let mut cpu = machine(&words(&[i(1, 0, 0, 1, 0x13)]), &[EBREAK]);
    cpu.prv = Prv::U;
    cpu.csr.mie = MSIP;
    cpu.csr.mip = MSIP;
    cpu.step();
    assert_eq!((cpu.pc, cpu.csr.mcause), (BASE + 0x100, 1 << 63 | 3));
}

// ---------- compressed ----------

fn halfwords(hs: &[u16]) -> Vec<u8> {
    hs.iter().flat_map(|h| h.to_le_bytes()).collect()
}

#[test]
fn compressed_arith_and_mixed_widths() {
    let mut main = halfwords(&[0x4515, 0x050d, 0x459d, 0x952e]); // li a0,5; addi a0,3; li a1,7; add a0,a1
    main.extend(i(1, 10, 0, 12, 0x13).to_le_bytes()); // 32-bit addi a2,a0,1 at 2-byte alignment
    main.extend(halfwords(&[0x0020, C_EBREAK])); // c.addi4spn s0, sp, 8
    let mut cpu = machine(&main, &[EBREAK]);
    cpu.regs[2] = 0x100;
    run(&mut cpu);
    assert_eq!((cpu.regs[10], cpu.regs[12], cpu.regs[8]), (15, 16, 0x108));
    assert_eq!(cpu.csr.mcause, 0);
}

#[test]
fn compressed_jump() {
    let mut cpu = machine(&halfwords(&[0xa011, 0x4505, 0x4589, C_EBREAK]), &[EBREAK]); // c.j +4 skips li a0,1
    run(&mut cpu);
    assert_eq!((cpu.regs[10], cpu.regs[11]), (0, 2));
}

#[test]
fn all_zero_halfword_is_illegal() {
    let mut cpu = machine(&[0, 0, 0, 0], &[csrr(5, 0x342), EBREAK]);
    run(&mut cpu);
    assert_eq!(cpu.regs[5], CAUSE_ILLEGAL);
}

#[test]
fn rvc_expansion_matches_32bit_forms() {
    use crate::rvc::expand;
    assert_eq!(expand(0x4515), Some(i(5, 0, 0, 10, 0x13))); // c.li a0,5 -> addi a0,x0,5
    assert_eq!(expand(0x952e), Some(r(0, 11, 10, 0, 10, 0x33))); // c.add a0,a1
    assert_eq!(expand(C_EBREAK), Some(EBREAK));
    assert_eq!(expand(0x0000), None);
    assert_eq!(expand(0x8082), Some(i(0, 1, 0, 0, 0x67))); // c.ret -> jalr x0,0(ra)
    assert_eq!(expand(0x6105), Some(i(32, 2, 0, 2, 0x13))); // c.addi16sp 32
    assert_eq!(expand(0x1141), Some(i(-16, 2, 0, 2, 0x13))); // c.addi sp,-16
    assert_eq!(expand(0xe022), Some(s(0, 8, 2, 3))); // c.sdsp s0,0(sp)
    assert_eq!(expand(0x6402), Some(i(0, 2, 3, 8, 0x03))); // c.ldsp s0,0(sp)
}

// ---------- atomics ----------

#[test]
fn amo_lr_sc() {
    let mut cpu = run_prog(
        &[
            amo(0x00, 2, 1, 2, 3), // amoadd.w x3, x2, (x1)
            amo(0x02, 0, 1, 2, 4), // lr.w x4, (x1)
            amo(0x03, 2, 1, 2, 5), // sc.w x5, x2, (x1)   succeeds
            amo(0x03, 2, 1, 2, 6), // sc.w x6, x2, (x1)   fails: reservation gone
            amo(0x10, 7, 8, 2, 9), // amomin.w x9, x7, (x8)
            EBREAK,
        ],
        |c| {
            c.regs[1] = BASE + 0x800;
            c.regs[2] = 5;
            c.regs[7] = 1;
            c.regs[8] = BASE + 0x900;
            c.bus.write_bytes(BASE + 0x800, &10u32.to_le_bytes());
            c.bus.write_bytes(BASE + 0x900, &(-1i32).to_le_bytes());
        },
    );
    assert_eq!((cpu.regs[3], cpu.regs[4], cpu.regs[5], cpu.regs[6]), (10, 15, 0, 1));
    assert_eq!(cpu.bus.load(BASE + 0x800, 4).unwrap(), 5);
    assert_eq!(cpu.regs[9], -1i64 as u64, "old value is sign-extended");
    assert_eq!(cpu.bus.load(BASE + 0x900, 4).unwrap() as u32, -1i32 as u32, "min(-1, 1) = -1");
}

#[test]
fn misaligned_amo_traps() {
    let mut cpu = machine(&words(&[amo(0x00, 2, 1, 2, 3)]), &[csrr(5, 0x342), csrr(6, 0x343), EBREAK]);
    cpu.regs[1] = BASE + 0x802;
    run(&mut cpu);
    assert_eq!((cpu.regs[5], cpu.regs[6]), (CAUSE_STORE_MISALIGNED, BASE + 0x802));
}

// ---------- Sv39 ----------

const ROOT: u64 = BASE + 0x1000;
const L1: u64 = BASE + 0x2000;
const L0: u64 = BASE + 0x3000;
const PA_A: u64 = BASE + 0x5000;
const PA_B: u64 = BASE + 0x6000;
const V: u64 = 1;
const RW: u64 = 6;
const AD: u64 = 0xc0;

fn pte(pa: u64, flags: u64) -> [u8; 8] {
    (((pa >> 12) << 10) | flags).to_le_bytes()
}

fn paged(prog: &[u32], handler: &[u32]) -> Cpu<Ram> {
    let mut cpu = machine(&words(prog), handler);
    // Identity-map the 1 GiB containing BASE with a superpage so code keeps running.
    cpu.bus.write_bytes(ROOT + 2 * 8, &pte(BASE, V | 0xe | AD)); // V|R|W|X|A|D
    // 0x4000_2000 -> PA_A (A/D preset), 0x4000_4000 -> PA_B (no A/D), 0x4000_3000 unmapped.
    cpu.bus.write_bytes(ROOT + 8, &pte(L1, V));
    cpu.bus.write_bytes(L1, &pte(L0, V));
    cpu.bus.write_bytes(L0 + 2 * 8, &pte(PA_A, V | RW | AD));
    cpu.bus.write_bytes(L0 + 4 * 8, &pte(PA_B, V | RW));
    cpu.csr.satp = 8 << 60 | ROOT >> 12;
    cpu.prv = Prv::S;
    cpu
}

#[test]
fn sv39_three_level_walk_and_access_bits() {
    let mut cpu = paged(&[i(0, 2, 2, 3, 0x03), s(4, 4, 2, 2), s(0, 4, 5, 2), EBREAK], &[EBREAK]);
    cpu.bus.write_bytes(PA_A, &0xdead_beefu32.to_le_bytes());
    cpu.regs[2] = 0x4000_2000;
    cpu.regs[4] = 0x1234;
    cpu.regs[5] = 0x4000_4000;
    run(&mut cpu);
    assert_eq!(cpu.csr.mcause, 0);
    assert_eq!(cpu.regs[3], 0xffff_ffff_dead_beef);
    assert_eq!(cpu.bus.load(PA_A + 4, 4).unwrap(), 0x1234);
    assert_eq!(cpu.bus.load(PA_B, 4).unwrap(), 0x1234);
    let leaf = cpu.bus.load(L0 + 4 * 8, 8).unwrap();
    assert_eq!(leaf & AD, AD, "hardware set A and D on first store");
}

#[test]
fn sv39_page_fault_reports_cause_and_address() {
    let mut cpu = paged(&[i(0, 5, 2, 3, 0x03)], &[csrr(6, 0x342), csrr(7, 0x343), EBREAK]);
    cpu.regs[5] = 0x4000_3000;
    run(&mut cpu);
    assert_eq!((cpu.regs[6], cpu.regs[7]), (CAUSE_LOAD_PAGE, 0x4000_3000));
    assert_eq!(cpu.prv, Prv::M);
}

#[test]
fn sv39_rejects_non_canonical_and_user_page_from_s_mode() {
    // Non-canonical VA
    let mut cpu = paged(&[i(0, 5, 2, 3, 0x03)], &[csrr(6, 0x342), EBREAK]);
    cpu.regs[5] = 0x0000_0080_0000_0000;
    run(&mut cpu);
    assert_eq!(cpu.regs[6], CAUSE_LOAD_PAGE);
    // U-page from S without SUM
    let mut cpu = paged(&[i(0, 2, 2, 3, 0x03), i(0, 2, 2, 3, 0x03)], &[csrr(6, 0x342), EBREAK]);
    cpu.bus.write_bytes(L0 + 2 * 8, &pte(PA_A, V | RW | AD | 0x10));
    cpu.regs[2] = 0x4000_2000;
    run(&mut cpu);
    assert_eq!(cpu.regs[6], CAUSE_LOAD_PAGE);
    // ...but with SUM it works
    let mut cpu = paged(&[i(0, 2, 2, 3, 0x03), EBREAK], &[EBREAK]);
    cpu.bus.write_bytes(L0 + 2 * 8, &pte(PA_A, V | RW | AD | 0x10));
    cpu.csr.mstatus |= SUM;
    cpu.regs[2] = 0x4000_2000;
    run(&mut cpu);
    assert_eq!(cpu.csr.mcause, 0);
}

#[test]
fn satp_rejects_unsupported_modes() {
    let mut cpu = machine(&[], &[]);
    cpu.csr_write(0x180, 9 << 60 | 1); // Sv48 not supported: ignored
    assert_eq!(cpu.csr.satp, 0);
    cpu.csr_write(0x180, 8 << 60 | 1);
    assert_eq!(cpu.csr.satp, 8 << 60 | 1);
}

#[test]
fn writing_minstret_suppresses_its_own_increment() {
    let cpu = run_prog(
        &[
            csrop(0xb02, 0, 5, 0), // csrwi minstret, 0
            csrr(10, 0xb02),       // reads 0, not 1
            csrr(11, 0xb02),       // now counting again: 1
            EBREAK,
        ],
        |c| c.csr.instret = 100,
    );
    assert_eq!((cpu.regs[10], cpu.regs[11]), (0, 1));
}

#[test]
fn tlb_is_stale_until_sfence_vma() {
    let mut cpu = paged(&[i(0, 2, 2, 3, 0x03), i(0, 2, 2, 4, 0x03), 0x1200_0073, i(0, 2, 2, 5, 0x03), EBREAK], &[EBREAK]);
    cpu.bus.write_bytes(PA_A, &1u32.to_le_bytes());
    cpu.bus.write_bytes(PA_B, &2u32.to_le_bytes());
    cpu.regs[2] = 0x4000_2000;
    cpu.step(); // first load caches the translation
    cpu.bus.write_bytes(L0 + 2 * 8, &pte(PA_B, V | RW | AD)); // remap behind the TLB's back
    cpu.step();
    assert_eq!(cpu.regs[4], 1, "stale TLB entry still points at the old page");
    cpu.step(); // sfence.vma
    cpu.step();
    assert_eq!(cpu.regs[5], 2, "after sfence.vma the new mapping is used");
}

#[test]
fn user_rdtime_needs_both_counter_enables() {
    // rdtime a1 in U-mode: allowed only if mcounteren.TM and scounteren.TM are both set.
    let probe = |m: u64, sc: u64| {
        let mut cpu = machine(&words(&[csrr(11, 0xc01)]), &[csrr(5, 0x342), EBREAK]);
        cpu.prv = Prv::U;
        cpu.csr.time = 1234;
        cpu.csr.mcounteren = m;
        cpu.csr.scounteren = sc;
        run(&mut cpu);
        cpu.regs[11]
    };
    assert_eq!(probe(2, 2), 1234, "both set: reads the time");
    assert_eq!(probe(2, 0), 0, "scounteren clear: traps, no value");
    assert_eq!(probe(0, 2), 0, "mcounteren clear: traps, no value");
}
