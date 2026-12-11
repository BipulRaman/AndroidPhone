//! Android binary XML (AXML) parser: AndroidManifest.xml and compiled XML drawables.

use anyhow::{Result, bail};

pub(crate) fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}
pub(crate) fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub const RES_STRING_POOL_TYPE: u16 = 0x0001;
pub const RES_XML_TYPE: u16 = 0x0003;
const RES_XML_START_ELEMENT: u16 = 0x0102;
const RES_XML_END_ELEMENT: u16 = 0x0103;
const RES_XML_RESOURCE_MAP: u16 = 0x0180;

#[derive(Debug, Default, Clone)]
pub struct StringPool {
    strings: Vec<String>,
}

impl StringPool {
    pub fn parse(chunk: &[u8]) -> Self {
        let mut out = StringPool::default();
        let (Some(header), Some(count), Some(flags), Some(start)) =
            (u16_at(chunk, 2), u32_at(chunk, 8), u32_at(chunk, 16), u32_at(chunk, 20))
        else {
            return out;
        };
        let utf8 = flags & (1 << 8) != 0;
        let count = (count as usize).min(chunk.len() / 4);
        out.strings.reserve(count);
        for i in 0..count {
            let s = u32_at(chunk, header as usize + i * 4)
                .and_then(|off| decode_string(chunk, start as usize + off as usize, utf8))
                .unwrap_or_default();
            out.strings.push(s);
        }
        out
    }

    pub fn get(&self, i: u32) -> Option<&str> {
        self.strings.get(i as usize).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.strings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }
}

fn decode_string(b: &[u8], mut p: usize, utf8: bool) -> Option<String> {
    if utf8 {
        let mut len8 = || -> Option<usize> {
            let x = *b.get(p)? as usize;
            p += 1;
            if x & 0x80 != 0 {
                let y = *b.get(p)? as usize;
                p += 1;
                Some(((x & 0x7f) << 8) | y)
            } else {
                Some(x)
            }
        };
        let _utf16_len = len8()?;
        let n = len8()?;
        Some(String::from_utf8_lossy(b.get(p..p + n)?).into_owned())
    } else {
        let x = u16_at(b, p)? as usize;
        p += 2;
        let n = if x & 0x8000 != 0 {
            let y = u16_at(b, p)? as usize;
            p += 2;
            ((x & 0x7fff) << 16) | y
        } else {
            x
        };
        let raw = b.get(p..p + n * 2)?;
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Ref(u32),
    Attr(u32),
    Str(String),
    Int(i64),
    Bool(bool),
    /// 0xAARRGGBB
    Color(u32),
    Float(f32),
    /// (value, unit) where unit 0=px 1=dp 2=sp 3=pt 4=in 5=mm
    Dimension(f32, u8),
    Fraction(f32),
}

pub fn complex_to_float(data: u32) -> f32 {
    const MULT: [f32; 4] = [1.0 / 256.0, 1.0 / 32768.0, 1.0 / 8_388_608.0, 1.0 / 2_147_483_648.0];
    ((data & 0xffff_ff00) as i32) as f32 * MULT[((data >> 4) & 3) as usize]
}

pub fn decode_value(data_type: u8, data: u32, strings: &StringPool) -> Value {
    match data_type {
        0x00 => Value::Null,
        0x01 | 0x07 => Value::Ref(data),
        0x02 | 0x08 => Value::Attr(data),
        0x03 => Value::Str(strings.get(data).unwrap_or("").to_string()),
        0x04 => Value::Float(f32::from_bits(data)),
        0x05 => Value::Dimension(complex_to_float(data), (data & 0xf) as u8),
        0x06 => Value::Fraction(complex_to_float(data)),
        0x10 | 0x11 => Value::Int(data as i32 as i64),
        0x12 => Value::Bool(data != 0),
        0x1c | 0x1e => Value::Color(data),
        0x1d | 0x1f => Value::Color(data | 0xff00_0000),
        _ => Value::Int(data as i64),
    }
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_f32(&self) -> Option<f32> {
        match *self {
            Value::Float(f) | Value::Dimension(f, _) | Value::Fraction(f) => Some(f),
            Value::Int(i) => Some(i as f32),
            Value::Str(ref s) => s.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse().ok(),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Value::Int(i) => Some(i),
            Value::Bool(b) => Some(b as i64),
            Value::Str(ref s) => s.parse().ok(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Attr {
    pub name: String,
    pub res_id: Option<u32>,
    pub value: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<Attr>,
    pub children: Vec<Element>,
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&Value> {
        self.attrs.iter().find(|a| a.name == name).map(|a| &a.value)
    }
    pub fn str_attr(&self, name: &str) -> Option<&str> {
        self.attr(name).and_then(Value::as_str)
    }
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }
    pub fn first(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name == name)
    }
}

/// Framework attribute ids, used when an obfuscator stripped attribute names.
fn framework_attr_name(id: u32) -> Option<&'static str> {
    Some(match id {
        0x0101_0001 => "label",
        0x0101_0002 => "icon",
        0x0101_0003 => "name",
        0x0101_000e => "enabled",
        0x0101_0010 => "exported",
        0x0101_001e => "screenOrientation",
        0x0101_0024 => "value",
        0x0101_00af => "gravity",
        0x0101_0119 => "src",
        0x0101_0121 => "tint",
        0x0101_0155 => "height",
        0x0101_0159 => "width",
        0x0101_0199 => "drawable",
        0x0101_019a => "shape",
        0x0101_019d => "startColor",
        0x0101_019e => "endColor",
        0x0101_01a1 => "type",
        0x0101_01a2 => "centerX",
        0x0101_01a3 => "centerY",
        0x0101_01a4 => "gradientRadius",
        0x0101_01a5 => "color",
        0x0101_01a8 => "radius",
        0x0101_01ad => "left",
        0x0101_01ae => "top",
        0x0101_01af => "right",
        0x0101_01b0 => "bottom",
        0x0101_01b5 => "pivotX",
        0x0101_01b6 => "pivotY",
        0x0101_01b7 => "insetLeft",
        0x0101_01b8 => "insetRight",
        0x0101_01b9 => "insetTop",
        0x0101_01ba => "insetBottom",
        0x0101_0201 => "tileMode",
        0x0101_0202 => "targetActivity",
        0x0101_020b => "centerColor",
        0x0101_020c => "minSdkVersion",
        0x0101_021b => "versionCode",
        0x0101_021c => "versionName",
        0x0101_0270 => "targetSdkVersion",
        0x0101_031f => "alpha",
        0x0101_0324 => "scaleX",
        0x0101_0325 => "scaleY",
        0x0101_0326 => "rotation",
        0x0101_03ea => "autoMirrored",
        0x0101_0402 => "viewportWidth",
        0x0101_0403 => "viewportHeight",
        0x0101_0404 => "fillColor",
        0x0101_0405 => "pathData",
        0x0101_0406 => "strokeColor",
        0x0101_0407 => "strokeWidth",
        0x0101_040b => "strokeLineCap",
        0x0101_040c => "strokeLineJoin",
        0x0101_045a => "translateX",
        0x0101_045b => "translateY",
        0x0101_04b5 => "inset",
        0x0101_04cb => "strokeAlpha",
        0x0101_04cc => "fillAlpha",
        0x0101_04f6 => "resizeableActivity",
        0x0101_0510 => "startX",
        0x0101_0511 => "startY",
        0x0101_0512 => "endX",
        0x0101_0513 => "endY",
        0x0101_0514 => "offset",
        0x0101_051e => "fillType",
        0x0101_052c => "roundIcon",
        _ => return None,
    })
}

pub fn parse(data: &[u8]) -> Result<Element> {
    if u16_at(data, 0) != Some(RES_XML_TYPE) {
        bail!("not an Android binary XML document");
    }
    let mut pos = u16_at(data, 2).unwrap_or(8) as usize;
    let mut strings = StringPool::default();
    let mut res_map: Vec<u32> = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    while pos + 8 <= data.len() {
        let ty = u16_at(data, pos).unwrap_or(0);
        let hsize = u16_at(data, pos + 2).unwrap_or(0) as usize;
        let size = u32_at(data, pos + 4).unwrap_or(0) as usize;
        if size < 8 || pos + size > data.len() {
            break;
        }
        let chunk = &data[pos..pos + size];
        match ty {
            RES_STRING_POOL_TYPE => strings = StringPool::parse(chunk),
            RES_XML_RESOURCE_MAP => {
                res_map = chunk[hsize.min(chunk.len())..]
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
            }
            RES_XML_START_ELEMENT => {
                let ext = hsize;
                let name = u32_at(chunk, ext + 4).and_then(|i| strings.get(i)).unwrap_or("").to_string();
                let attr_start = u16_at(chunk, ext + 8).unwrap_or(20) as usize;
                let attr_size = u16_at(chunk, ext + 10).unwrap_or(20).max(20) as usize;
                let attr_count = u16_at(chunk, ext + 12).unwrap_or(0) as usize;
                let mut el = Element { name, ..Default::default() };
                for i in 0..attr_count {
                    let a = ext + attr_start + i * attr_size;
                    let Some(name_idx) = u32_at(chunk, a + 4) else { break };
                    let res_id = res_map.get(name_idx as usize).copied();
                    let mut aname = strings.get(name_idx).unwrap_or("").to_string();
                    if let Some(known) = res_id.and_then(framework_attr_name) {
                        aname = known.to_string();
                    }
                    let raw = u32_at(chunk, a + 8).unwrap_or(u32::MAX);
                    let dtype = chunk.get(a + 15).copied().unwrap_or(0);
                    let d = u32_at(chunk, a + 16).unwrap_or(0);
                    let mut value = decode_value(dtype, d, &strings);
                    if matches!(value, Value::Null) && raw != u32::MAX {
                        value = Value::Str(strings.get(raw).unwrap_or("").to_string());
                    }
                    el.attrs.push(Attr { name: aname, res_id, value });
                }
                stack.push(el);
            }
            RES_XML_END_ELEMENT => {
                if let Some(el) = stack.pop() {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(el),
                        None => root = Some(el),
                    }
                }
            }
            _ => {}
        }
        pos += size;
    }
    while let Some(el) = stack.pop() {
        match stack.last_mut() {
            Some(parent) => parent.children.push(el),
            None => root = Some(el),
        }
    }
    root.ok_or_else(|| anyhow::anyhow!("empty binary XML"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a tiny AXML document: <manifest package="com.x" android:versionCode=7>
    /// <application android:label=@0x7f010000/></manifest>
    pub fn sample() -> Vec<u8> {
        fn chunk(ty: u16, hsize: u16, body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(&ty.to_le_bytes());
            v.extend_from_slice(&hsize.to_le_bytes());
            v.extend_from_slice(&((8 + body.len()) as u32).to_le_bytes());
            v.extend_from_slice(body);
            v
        }
        let strs = ["manifest", "package", "com.x", "versionCode", "application", "label"];
        // UTF-16 pool
        let mut offsets = Vec::new();
        let mut data = Vec::new();
        for s in strs {
            offsets.extend_from_slice(&(data.len() as u32).to_le_bytes());
            let u: Vec<u16> = s.encode_utf16().collect();
            data.extend_from_slice(&(u.len() as u16).to_le_bytes());
            for c in u {
                data.extend_from_slice(&c.to_le_bytes());
            }
            data.extend_from_slice(&[0, 0]);
        }
        let mut pool = Vec::new();
        pool.extend_from_slice(&(strs.len() as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes()); // flags: utf16
        pool.extend_from_slice(&((28 + offsets.len()) as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&offsets);
        pool.extend_from_slice(&data);
        let pool = chunk(RES_STRING_POOL_TYPE, 28, &pool);
        // resource map: index 3 (versionCode) -> 0x0101021b, index 5 (label) -> 0x01010001
        let mut rm = Vec::new();
        for id in [0u32, 0, 0, 0x0101_021b, 0, 0x0101_0001] {
            rm.extend_from_slice(&id.to_le_bytes());
        }
        let rm = chunk(RES_XML_RESOURCE_MAP, 8, &rm);
        let start = |name: u32, attrs: &[(u32, u32, u8, u32)]| {
            let mut b = Vec::new();
            b.extend_from_slice(&1u32.to_le_bytes()); // line
            b.extend_from_slice(&u32::MAX.to_le_bytes()); // comment
            b.extend_from_slice(&u32::MAX.to_le_bytes()); // ns
            b.extend_from_slice(&name.to_le_bytes());
            b.extend_from_slice(&20u16.to_le_bytes());
            b.extend_from_slice(&20u16.to_le_bytes());
            b.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
            b.extend_from_slice(&[0; 6]);
            for &(n, raw, ty, d) in attrs {
                b.extend_from_slice(&u32::MAX.to_le_bytes());
                b.extend_from_slice(&n.to_le_bytes());
                b.extend_from_slice(&raw.to_le_bytes());
                b.extend_from_slice(&8u16.to_le_bytes());
                b.push(0);
                b.push(ty);
                b.extend_from_slice(&d.to_le_bytes());
            }
            chunk(RES_XML_START_ELEMENT, 16, &b)
        };
        let end = |name: u32| {
            let mut b = Vec::new();
            b.extend_from_slice(&1u32.to_le_bytes());
            b.extend_from_slice(&u32::MAX.to_le_bytes());
            b.extend_from_slice(&u32::MAX.to_le_bytes());
            b.extend_from_slice(&name.to_le_bytes());
            chunk(RES_XML_END_ELEMENT, 16, &b)
        };
        let mut body = Vec::new();
        body.extend(pool);
        body.extend(rm);
        body.extend(start(0, &[(1, 2, 0x03, 2), (3, u32::MAX, 0x10, 7)]));
        body.extend(start(4, &[(5, u32::MAX, 0x01, 0x7f01_0000)]));
        body.extend(end(4));
        body.extend(end(0));
        chunk(RES_XML_TYPE, 8, &body)
    }

    #[test]
    fn parses_manifest_tree() {
        let root = parse(&sample()).unwrap();
        assert_eq!(root.name, "manifest");
        assert_eq!(root.str_attr("package"), Some("com.x"));
        assert_eq!(root.attr("versionCode"), Some(&Value::Int(7)));
        let app = root.first("application").unwrap();
        assert_eq!(app.attr("label"), Some(&Value::Ref(0x7f01_0000)));
    }

    #[test]
    fn complex_dimension() {
        // 24dp: mantissa 24 << 8, radix 0, unit dip
        assert_eq!(complex_to_float((24 << 8) | 1), 24.0);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"PK\x03\x04garbage").is_err());
    }
}
