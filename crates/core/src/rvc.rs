//! Expand 16-bit RV64C instructions into their 32-bit equivalents.

fn sext(v: u32, bits: u32) -> i32 {
    ((v << (32 - bits)) as i32) >> (32 - bits)
}
fn r(op: u32, f3: u32, rd: u32, rs1: u32, rs2: u32, f7: u32) -> u32 {
    f7 << 25 | rs2 << 20 | rs1 << 15 | f3 << 12 | rd << 7 | op
}
fn i(op: u32, f3: u32, rd: u32, rs1: u32, imm: i32) -> u32 {
    ((imm as u32) & 0xfff) << 20 | rs1 << 15 | f3 << 12 | rd << 7 | op
}
fn s(op: u32, f3: u32, rs1: u32, rs2: u32, imm: i32) -> u32 {
    let v = imm as u32;
    ((v >> 5) & 0x7f) << 25 | rs2 << 20 | rs1 << 15 | f3 << 12 | (v & 0x1f) << 7 | op
}
fn b(f3: u32, rs1: u32, rs2: u32, imm: i32) -> u32 {
    let v = imm as u32;
    ((v >> 12) & 1) << 31
        | ((v >> 5) & 0x3f) << 25
        | rs2 << 20
        | rs1 << 15
        | f3 << 12
        | ((v >> 1) & 0xf) << 8
        | ((v >> 11) & 1) << 7
        | 0x63
}
fn j(rd: u32, imm: i32) -> u32 {
    let v = imm as u32;
    ((v >> 20) & 1) << 31 | ((v >> 1) & 0x3ff) << 21 | ((v >> 11) & 1) << 20 | ((v >> 12) & 0xff) << 12 | rd << 7 | 0x6f
}
fn u(rd: u32, imm: i32) -> u32 {
    (imm as u32 & 0xffff_f000) | rd << 7 | 0x37
}

/// `None` means illegal / reserved encoding.
pub fn expand(c: u16) -> Option<u32> {
    let c = c as u32;
    let rd = (c >> 7) & 31;
    let rs2 = (c >> 2) & 31;
    let rdp = ((c >> 2) & 7) + 8;
    let rs1p = ((c >> 7) & 7) + 8;
    let imm6 = || sext(((c >> 7) & 0x20) | ((c >> 2) & 0x1f), 6);
    let shamt = ((c >> 7) & 0x20) | ((c >> 2) & 0x1f);
    let off_d = ((c >> 7) & 0x38) | ((c << 1) & 0xc0) ; // ld/sd/fld/fsd (reg-relative)
    let off_w = ((c >> 7) & 0x38) | ((c >> 4) & 0x4) | ((c << 1) & 0x40);
    let sp_d = ((c >> 7) & 0x20) | ((c >> 2) & 0x18) | ((c << 4) & 0x1c0);
    let ssp_d = ((c >> 7) & 0x38) | ((c >> 1) & 0x1c0);

    match (c & 3, c >> 13) {
        (0, 0) => {
            let nz = ((c >> 7) & 0x30) | ((c >> 1) & 0x3c0) | ((c >> 4) & 0x4) | ((c >> 2) & 0x8);
            (nz != 0).then(|| i(0x13, 0, rdp, 2, nz as i32))
        }
        (0, 1) => Some(i(0x07, 3, rdp, rs1p, off_d as i32)),
        (0, 2) => Some(i(0x03, 2, rdp, rs1p, off_w as i32)),
        (0, 3) => Some(i(0x03, 3, rdp, rs1p, off_d as i32)),
        (0, 5) => Some(s(0x27, 3, rs1p, rdp, off_d as i32)),
        (0, 6) => Some(s(0x23, 2, rs1p, rdp, off_w as i32)),
        (0, 7) => Some(s(0x23, 3, rs1p, rdp, off_d as i32)),

        (1, 0) => Some(i(0x13, 0, rd, rd, imm6())),
        (1, 1) => (rd != 0).then(|| i(0x1b, 0, rd, rd, imm6())),
        (1, 2) => Some(i(0x13, 0, rd, 0, imm6())),
        (1, 3) if rd == 2 => {
            let nz = sext(((c >> 3) & 0x200) | ((c >> 2) & 0x10) | ((c << 1) & 0x40) | ((c << 4) & 0x180) | ((c << 3) & 0x20), 10);
            (nz != 0).then(|| i(0x13, 0, 2, 2, nz))
        }
        (1, 3) => {
            let imm = imm6();
            (imm != 0).then(|| u(rd, imm << 12))
        }
        (1, 4) => match (c >> 10) & 3 {
            0 => Some(i(0x13, 5, rs1p, rs1p, shamt as i32)),
            1 => Some(i(0x13, 5, rs1p, rs1p, (shamt | 0x400) as i32)),
            2 => Some(i(0x13, 7, rs1p, rs1p, imm6())),
            _ => match ((c >> 12) & 1, (c >> 5) & 3) {
                (0, 0) => Some(r(0x33, 0, rs1p, rs1p, rdp, 0x20)),
                (0, 1) => Some(r(0x33, 4, rs1p, rs1p, rdp, 0)),
                (0, 2) => Some(r(0x33, 6, rs1p, rs1p, rdp, 0)),
                (0, 3) => Some(r(0x33, 7, rs1p, rs1p, rdp, 0)),
                (1, 0) => Some(r(0x3b, 0, rs1p, rs1p, rdp, 0x20)),
                (1, 1) => Some(r(0x3b, 0, rs1p, rs1p, rdp, 0)),
                _ => None,
            },
        },
        (1, 5) => {
            let imm = sext(
                ((c >> 1) & 0x800) | ((c >> 7) & 0x10) | ((c >> 1) & 0x300) | ((c << 2) & 0x400)
                    | ((c >> 1) & 0x40) | ((c << 1) & 0x80) | ((c >> 2) & 0xe) | ((c << 3) & 0x20),
                12,
            );
            Some(j(0, imm))
        }
        (1, f @ (6 | 7)) => {
            let imm = sext(((c >> 4) & 0x100) | ((c >> 7) & 0x18) | ((c << 1) & 0xc0) | ((c >> 2) & 0x6) | ((c << 3) & 0x20), 9);
            Some(b(f - 6, rs1p, 0, imm))
        }

        (2, 0) => Some(i(0x13, 1, rd, rd, shamt as i32)),
        (2, 1) => Some(i(0x07, 3, rd, 2, sp_d as i32)),
        (2, 2) => {
            let off = ((c >> 7) & 0x20) | ((c >> 2) & 0x1c) | ((c << 4) & 0xc0);
            (rd != 0).then(|| i(0x03, 2, rd, 2, off as i32))
        }
        (2, 3) => (rd != 0).then(|| i(0x03, 3, rd, 2, sp_d as i32)),
        (2, 4) => match ((c >> 12) & 1, rs2) {
            (0, 0) => (rd != 0).then(|| i(0x67, 0, 0, rd, 0)),
            (0, _) => Some(r(0x33, 0, rd, 0, rs2, 0)),
            (_, 0) if rd == 0 => Some(0x0010_0073),
            (_, 0) => Some(i(0x67, 0, 1, rd, 0)),
            (_, _) => Some(r(0x33, 0, rd, rd, rs2, 0)),
        },
        (2, 5) => Some(s(0x27, 3, 2, rs2, ssp_d as i32)),
        (2, 6) => Some(s(0x23, 2, 2, rs2, (((c >> 7) & 0x3c) | ((c >> 1) & 0xc0)) as i32)),
        (2, 7) => Some(s(0x23, 3, 2, rs2, ssp_d as i32)),
        _ => None,
    }
}
