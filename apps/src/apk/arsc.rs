//! resources.arsc reader with lazy entry decoding (large apps have 100k+ entries; we only
//! ever need a handful: the app label and the launcher icon chain).

use std::collections::HashMap;
use std::ops::Range;

use super::axml::{StringPool, Value, decode_value, u16_at, u32_at};

const RES_TABLE_TYPE: u16 = 0x0002;
const RES_TABLE_PACKAGE_TYPE: u16 = 0x0200;
const RES_TABLE_TYPE_TYPE: u16 = 0x0201;
const FLAG_SPARSE: u8 = 0x01;
const FLAG_OFFSET16: u8 = 0x02;
const ENTRY_FLAG_COMPLEX: u16 = 0x0001;
const ENTRY_FLAG_COMPACT: u16 = 0x0008;

pub const DENSITY_ANY: u16 = 0xfffe;
pub const DENSITY_NONE: u16 = 0xffff;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub language: [u8; 2],
    pub country: [u8; 2],
    pub density: u16,
    pub sdk: u16,
    pub ui_mode: u8,
}

impl Config {
    fn parse(b: &[u8]) -> Self {
        let size = u32_at(b, 0).unwrap_or(0) as usize;
        let get8 = |o: usize| if o < size { b.get(o).copied().unwrap_or(0) } else { 0 };
        let get16 = |o: usize| if o + 1 < size { u16_at(b, o).unwrap_or(0) } else { 0 };
        Config {
            language: [get8(8), get8(9)],
            country: [get8(10), get8(11)],
            density: get16(14),
            sdk: get16(24),
            ui_mode: get8(29),
        }
    }

    pub fn is_night(&self) -> bool {
        self.ui_mode & 0x30 == 0x20
    }

    /// Pseudo-locales (en-XA accented, ar-XB bidi) exist only for testing.
    pub fn is_pseudo(&self) -> bool {
        &self.country == b"XA" || &self.country == b"XB"
    }

    pub fn lang(&self) -> String {
        if self.language[0] == 0 {
            String::new()
        } else {
            String::from_utf8_lossy(&self.language).to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub enum Entry {
    Value(Value),
    Bag { parent: u32, items: Vec<(u32, Value)> },
}

struct TypeChunk {
    range: Range<usize>,
    flags: u8,
    entry_count: u32,
    entries_start: u32,
    header_size: u16,
    config: Config,
}

struct Package {
    id: u8,
    type_names: StringPool,
    keys: StringPool,
    types: HashMap<u8, Vec<TypeChunk>>,
}

pub struct ResTable {
    data: Vec<u8>,
    strings: StringPool,
    packages: Vec<Package>,
}

impl ResTable {
    pub fn parse(data: Vec<u8>) -> Option<Self> {
        if u16_at(&data, 0)? != RES_TABLE_TYPE {
            return None;
        }
        let mut t = ResTable { strings: StringPool::default(), packages: Vec::new(), data: Vec::new() };
        let mut pos = u16_at(&data, 2)? as usize;
        while pos + 8 <= data.len() {
            let ty = u16_at(&data, pos)?;
            let size = u32_at(&data, pos + 4)? as usize;
            if size < 8 || pos + size > data.len() {
                break;
            }
            match ty {
                super::axml::RES_STRING_POOL_TYPE => t.strings = StringPool::parse(&data[pos..pos + size]),
                RES_TABLE_PACKAGE_TYPE => {
                    if let Some(p) = parse_package(&data, pos, size) {
                        t.packages.push(p);
                    }
                }
                _ => {}
            }
            pos += size;
        }
        t.data = data;
        Some(t)
    }

    pub fn type_name(&self, id: u32) -> Option<&str> {
        let pkg = self.packages.iter().find(|p| p.id as u32 == id >> 24)?;
        pkg.type_names.get(((id >> 16) & 0xff).checked_sub(1)?)
    }

    pub fn entry_name(&self, id: u32) -> Option<String> {
        let (pkg, chunks) = self.chunks(id)?;
        let e = (id & 0xffff) as u32;
        for c in chunks {
            if let Some(off) = self.entry_offset(c, e) {
                let key = u32_at(&self.data, off + 4)?;
                return pkg.keys.get(key).map(str::to_string);
            }
        }
        None
    }

    fn chunks(&self, id: u32) -> Option<(&Package, &Vec<TypeChunk>)> {
        let pkg = self.packages.iter().find(|p| p.id as u32 == id >> 24)?;
        Some((pkg, pkg.types.get(&(((id >> 16) & 0xff) as u8))?))
    }

    fn entry_offset(&self, c: &TypeChunk, e: u32) -> Option<usize> {
        let d = &self.data[c.range.clone()];
        let idx_base = c.header_size as usize;
        let rel = if c.flags & FLAG_SPARSE != 0 {
            // (u16 entry index, u16 offset/4) pairs sorted by index.
            let (mut lo, mut hi) = (0usize, c.entry_count as usize);
            let mut found = None;
            while lo < hi {
                let mid = (lo + hi) / 2;
                let idx = u16_at(d, idx_base + mid * 4)? as u32;
                match idx.cmp(&e) {
                    std::cmp::Ordering::Equal => {
                        found = Some(u16_at(d, idx_base + mid * 4 + 2)? as usize * 4);
                        break;
                    }
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            found?
        } else if e >= c.entry_count {
            return None;
        } else if c.flags & FLAG_OFFSET16 != 0 {
            let v = u16_at(d, idx_base + e as usize * 2)?;
            if v == 0xffff {
                return None;
            }
            v as usize * 4
        } else {
            let v = u32_at(d, idx_base + e as usize * 4)?;
            if v == u32::MAX {
                return None;
            }
            v as usize
        };
        let off = c.range.start + c.entries_start as usize + rel;
        (off + 8 <= c.range.end).then_some(off)
    }

    fn decode_entry(&self, off: usize) -> Option<Entry> {
        let d = &self.data;
        let size = u16_at(d, off)? as usize;
        let flags = u16_at(d, off + 2)?;
        if flags & ENTRY_FLAG_COMPACT != 0 {
            let dtype = (flags >> 8) as u8;
            return Some(Entry::Value(decode_value(dtype, u32_at(d, off + 4)?, &self.strings)));
        }
        if flags & ENTRY_FLAG_COMPLEX != 0 {
            let parent = u32_at(d, off + 8)?;
            let count = u32_at(d, off + 12)? as usize;
            let mut items = Vec::with_capacity(count.min(256));
            let mut p = off + size;
            for _ in 0..count.min(4096) {
                let name = u32_at(d, p)?;
                let dtype = *d.get(p + 7)?;
                let data = u32_at(d, p + 8)?;
                items.push((name, decode_value(dtype, data, &self.strings)));
                p += 12;
            }
            return Some(Entry::Bag { parent, items });
        }
        let v = off + size;
        Some(Entry::Value(decode_value(*d.get(v + 3)?, u32_at(d, v + 4)?, &self.strings)))
    }

    /// All configurations of resource `id`.
    pub fn resolve(&self, id: u32) -> Vec<(Config, Entry)> {
        let Some((_, chunks)) = self.chunks(id) else { return Vec::new() };
        let e = id & 0xffff;
        chunks
            .iter()
            .filter_map(|c| {
                let off = self.entry_offset(c, e)?;
                Some((c.config.clone(), self.decode_entry(off)?))
            })
            .collect()
    }

    /// Best value for UI text: user's language, then default, then English, then anything;
    /// follows reference chains.
    pub fn resolve_string(&self, id: u32, lang: &str) -> Option<String> {
        let mut id = id;
        for _ in 0..8 {
            let all: Vec<(Config, Entry)> = self.resolve(id).into_iter().filter(|(c, _)| !c.is_pseudo()).collect();
            let pick = all
                .iter()
                .find(|(c, _)| !lang.is_empty() && c.lang() == lang && c.country[0] == 0)
                .or_else(|| all.iter().find(|(c, _)| !lang.is_empty() && c.lang() == lang))
                .or_else(|| all.iter().find(|(c, _)| c.language[0] == 0))
                .or_else(|| all.iter().find(|(c, _)| c.lang() == "en"))
                .or_else(|| all.first())?;
            match &pick.1 {
                Entry::Value(Value::Str(s)) => return Some(s.clone()),
                Entry::Value(Value::Ref(r)) => id = *r,
                _ => return None,
            }
        }
        None
    }

    /// Color resource (follows references; prefers non-night default config).
    pub fn resolve_color(&self, id: u32) -> Option<u32> {
        if let Some(c) = framework_color(id) {
            return Some(c);
        }
        let mut id = id;
        for _ in 0..8 {
            let all = self.resolve(id);
            let pick = all.iter().find(|(c, _)| !c.is_night()).or_else(|| all.first())?;
            match &pick.1 {
                Entry::Value(Value::Color(c)) => return Some(*c),
                Entry::Value(Value::Ref(r)) => id = *r,
                _ => return None,
            }
        }
        None
    }
}

fn framework_color(id: u32) -> Option<u32> {
    Some(match id {
        0x0106_0000 => 0x0000_0000, // transparent
        0x0106_000b => 0xffff_ffff, // white
        0x0106_000c => 0xff00_0000, // black
        _ => return None,
    })
}

fn parse_package(data: &[u8], pos: usize, size: usize) -> Option<Package> {
    let chunk = &data[pos..pos + size];
    let hsize = u16_at(chunk, 2)? as usize;
    let id = u32_at(chunk, 8)? as u8;
    let type_strings = u32_at(chunk, 268)? as usize;
    let key_strings = u32_at(chunk, 276)? as usize;
    let pool_at = |o: usize| -> StringPool {
        let size = u32_at(chunk, o + 4).unwrap_or(0) as usize;
        chunk.get(o..o + size).map(StringPool::parse).unwrap_or_default()
    };
    let mut pkg = Package {
        id,
        type_names: pool_at(type_strings),
        keys: pool_at(key_strings),
        types: HashMap::new(),
    };
    let mut p = hsize;
    while p + 8 <= chunk.len() {
        let ty = u16_at(chunk, p)?;
        let csize = u32_at(chunk, p + 4)? as usize;
        if csize < 8 || p + csize > chunk.len() {
            break;
        }
        if ty == RES_TABLE_TYPE_TYPE {
            let c = &chunk[p..p + csize];
            let tid = *c.get(8)?;
            let tc = TypeChunk {
                range: pos + p..pos + p + csize,
                flags: *c.get(9)?,
                entry_count: u32_at(c, 12)?,
                entries_start: u32_at(c, 16)?,
                header_size: u16_at(c, 2)?,
                config: Config::parse(c.get(20..)?),
            };
            pkg.types.entry(tid).or_default().push(tc);
        }
        p += csize;
    }
    Some(pkg)
}
