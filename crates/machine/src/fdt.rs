//! Minimal flattened-device-tree writer.

use std::collections::HashMap;

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const END: u32 = 9;

#[derive(Default)]
pub struct Fdt {
    structure: Vec<u8>,
    strings: Vec<u8>,
    str_off: HashMap<String, u32>,
}

impl Fdt {
    fn word(&mut self, w: u32) {
        self.structure.extend(w.to_be_bytes());
    }
    fn pad(&mut self) {
        while self.structure.len() % 4 != 0 {
            self.structure.push(0);
        }
    }
    pub fn begin(&mut self, name: &str) {
        self.word(BEGIN_NODE);
        self.structure.extend(name.as_bytes());
        self.structure.push(0);
        self.pad();
    }
    pub fn end(&mut self) {
        self.word(END_NODE);
    }
    pub fn prop(&mut self, name: &str, data: &[u8]) {
        let off = *self.str_off.entry(name.to_string()).or_insert_with(|| {
            let o = self.strings.len() as u32;
            self.strings.extend(name.as_bytes());
            self.strings.push(0);
            o
        });
        self.word(PROP);
        self.word(data.len() as u32);
        self.word(off);
        self.structure.extend(data);
        self.pad();
    }
    pub fn empty(&mut self, name: &str) {
        self.prop(name, &[]);
    }
    pub fn cells(&mut self, name: &str, cells: &[u32]) {
        let d: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.prop(name, &d);
    }
    pub fn str(&mut self, name: &str, s: &str) {
        self.strs(name, &[s]);
    }
    pub fn strs(&mut self, name: &str, ss: &[&str]) {
        let mut d = Vec::new();
        for s in ss {
            d.extend(s.as_bytes());
            d.push(0);
        }
        self.prop(name, &d);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.word(END);
        let (off_rsv, off_struct) = (40u32, 56u32); // header, then one empty reserve entry
        let off_strings = off_struct + self.structure.len() as u32;
        let total = off_strings + self.strings.len() as u32;
        let mut out = Vec::new();
        for w in [0xd00d_feed, total, off_struct, off_strings, off_rsv, 17, 16, 0, self.strings.len() as u32, self.structure.len() as u32] {
            out.extend(w.to_be_bytes());
        }
        out.extend([0u8; 16]);
        out.extend(&self.structure);
        out.extend(&self.strings);
        out
    }
}
