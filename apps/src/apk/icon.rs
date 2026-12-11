//! Launcher icon renderer: resolves the manifest icon through resources.arsc and renders
//! bitmaps, adaptive icons and VectorDrawables (with gradients) to a Windows .ico.

use std::io::{Read, Seek};

use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint, PathBuilder, Pixmap,
    PixmapPaint, Point, RadialGradient, Shader, SpreadMode, Stroke, SweepGradient, Transform,
};

use super::arsc::{DENSITY_ANY, DENSITY_NONE, Entry, ResTable};
use super::axml::{self, Element, Value};

pub trait Files {
    fn read(&mut self, name: &str) -> Option<Vec<u8>>;
}

impl<R: Read + Seek> Files for zip::ZipArchive<R> {
    fn read(&mut self, name: &str) -> Option<Vec<u8>> {
        let mut f = self.by_name(name).ok()?;
        let mut v = Vec::with_capacity(f.size() as usize);
        f.read_to_end(&mut v).ok()?;
        Some(v)
    }
}

pub struct Renderer<'a, F: Files> {
    pub files: &'a mut F,
    pub res: &'a ResTable,
    depth: u32,
}

enum Fill {
    Solid(u32),
    Gradient(Element),
}

fn color(argb: u32, alpha_mul: f32) -> Color {
    let a = ((argb >> 24) as f32 * alpha_mul.clamp(0.0, 1.0)).round() as u8;
    Color::from_rgba8((argb >> 16) as u8, (argb >> 8) as u8, argb as u8, a)
}

fn is_bitmap(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.ends_with(".png") || p.ends_with(".webp") || p.ends_with(".jpg") || p.ends_with(".jpeg")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bitmap,
    Xml,
}

/// File kind by magic bytes: shrunk APKs (aapt2 --shorten-resource-paths) drop extensions.
fn sniff(b: &[u8]) -> Option<Kind> {
    if b.starts_with(&[0x03, 0x00, 0x08, 0x00]) {
        Some(Kind::Xml)
    } else if b.starts_with(b"\x89PNG") || b.starts_with(&[0xff, 0xd8]) || (b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP") {
        Some(Kind::Bitmap)
    } else {
        None
    }
}

fn eff_density(d: u16) -> u32 {
    match d {
        0 => 160,
        DENSITY_NONE => 160,
        DENSITY_ANY => 0,
        d => d as u32,
    }
}

impl<'a, F: Files> Renderer<'a, F> {
    pub fn new(files: &'a mut F, res: &'a ResTable) -> Self {
        Self { files, res, depth: 0 }
    }

    /// Candidate file paths for a drawable/mipmap resource (path, density, v26+), best first.
    fn candidates(&self, id: u32) -> Vec<(String, u32, bool)> {
        let mut id = id;
        for _ in 0..6 {
            let all = self.res.resolve(id);
            let mut v: Vec<(String, u32, bool)> = all
                .iter()
                .filter(|(c, _)| !c.is_night())
                .filter_map(|(c, e)| match e {
                    Entry::Value(Value::Str(s)) => Some((s.clone(), eff_density(c.density), c.sdk as u32 >= 26)),
                    _ => None,
                })
                .collect();
            if !v.is_empty() {
                v.sort_by(|a, b| b.1.cmp(&a.1));
                return v;
            }
            // Pure alias: follow the first non-null reference (`@null` is Ref(0)).
            match all.iter().find_map(|(_, e)| match e {
                Entry::Value(Value::Ref(r)) if *r != 0 => Some(*r),
                _ => None,
            }) {
                Some(r) => id = r,
                None => return Vec::new(),
            }
        }
        Vec::new()
    }

    fn kind(&mut self, path: &str) -> Option<Kind> {
        if is_bitmap(path) {
            return Some(Kind::Bitmap);
        }
        if path.ends_with(".xml") {
            return Some(Kind::Xml);
        }
        sniff(&self.files.read(path)?)
    }

    /// Splits candidates into (bitmaps by density desc, xml files with v26+ first).
    fn classify(&mut self, cands: Vec<(String, u32, bool)>) -> (Vec<(String, u32)>, Vec<String>) {
        let (mut bitmaps, mut xmls) = (Vec::new(), Vec::new());
        for (p, d, v26) in cands {
            match self.kind(&p) {
                Some(Kind::Bitmap) => bitmaps.push((p, d)),
                Some(Kind::Xml) => xmls.push((p, v26, d == 0)),
                None => {}
            }
        }
        xmls.sort_by_key(|x| std::cmp::Reverse((x.1, x.2)));
        (bitmaps, xmls.into_iter().map(|x| x.0).collect())
    }

    /// The app icon at `size` px. Prefers a high-density pre-composed bitmap, then a rendered
    /// adaptive/vector icon, then any bitmap.
    pub fn app_icon(&mut self, icon_id: u32, size: u32) -> Option<Pixmap> {
        let cands = self.candidates(icon_id);
        let (bitmaps, xmls) = self.classify(cands);
        if let Some((p, d)) = bitmaps.first() {
            if *d >= 480 {
                if let Some(pm) = self.bitmap_file(p, size, size) {
                    return Some(pm);
                }
            }
        }
        for p in &xmls {
            if let Some(pm) = self.drawable_path(p, size, size, true) {
                return Some(pm);
            }
        }
        bitmaps.first().and_then(|(p, _)| self.bitmap_file(p, size, size))
    }

    fn drawable_ref(&mut self, id: u32, w: u32, h: u32) -> Option<Pixmap> {
        if let Some(c) = self.res.resolve_color(id) {
            return solid(c, w, h);
        }
        let cands = self.candidates(id);
        let (bitmaps, xmls) = self.classify(cands);
        if let Some(p) = xmls.first() {
            if let Some(pm) = self.drawable_path(p, w, h, false) {
                return Some(pm);
            }
        }
        let (p, _) = bitmaps.first()?;
        self.bitmap_file(p, w, h)
    }

    fn drawable_value(&mut self, v: &Value, w: u32, h: u32) -> Option<Pixmap> {
        match v {
            Value::Ref(id) => self.drawable_ref(*id, w, h),
            Value::Color(c) => solid(*c, w, h),
            Value::Str(p) => self.drawable_path(p, w, h, false),
            _ => None,
        }
    }

    fn drawable_path(&mut self, path: &str, w: u32, h: u32, top: bool) -> Option<Pixmap> {
        if self.depth > 12 {
            return None;
        }
        let data = self.files.read(path)?;
        if sniff(&data) != Some(Kind::Xml) {
            return bitmap(&data, w, h);
        }
        let el = axml::parse(&data).ok()?;
        self.depth += 1;
        let r = self.drawable_xml(&el, w, h, top);
        self.depth -= 1;
        r
    }

    /// Drawable defined by an `android:drawable` attribute or an inline child element.
    fn layer(&mut self, el: &Element, w: u32, h: u32) -> Option<Pixmap> {
        if let Some(v) = el.attr("drawable").cloned() {
            return self.drawable_value(&v, w, h);
        }
        let child = el.children.first()?.clone();
        self.drawable_xml(&child, w, h, false)
    }

    fn drawable_xml(&mut self, el: &Element, w: u32, h: u32, top: bool) -> Option<Pixmap> {
        match el.name.as_str() {
            "adaptive-icon" => self.adaptive(el, w.min(h), top),
            "vector" => self.vector(el, w, h),
            "bitmap" | "nine-patch" => {
                let v = el.attr("src")?.clone();
                self.drawable_value(&v, w, h)
            }
            "color" => solid(self.color_value(el.attr("color")?)?, w, h),
            "inset" => {
                let mut out = Pixmap::new(w, h)?;
                let frac = |name: &str, total: u32| -> f32 {
                    match el.attr(name).or_else(|| el.attr("inset")) {
                        Some(Value::Fraction(f)) => f * total as f32,
                        Some(Value::Dimension(d, _)) => d * total as f32 / 108.0,
                        _ => 0.0,
                    }
                };
                let (l, t, r, b) = (frac("insetLeft", w), frac("insetTop", h), frac("insetRight", w), frac("insetBottom", h));
                let iw = (w as f32 - l - r).max(1.0) as u32;
                let ih = (h as f32 - t - b).max(1.0) as u32;
                let inner = self.layer(el, iw, ih)?;
                out.draw_pixmap(l as i32, t as i32, inner.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                Some(out)
            }
            "layer-list" => {
                let mut out = Pixmap::new(w, h)?;
                for item in el.children_named("item") {
                    let px = |name: &str, total: u32| match item.attr(name) {
                        Some(Value::Dimension(d, _)) => d * total as f32 / 108.0,
                        _ => 0.0,
                    };
                    let (l, t, r, b) = (px("left", w), px("top", h), px("right", w), px("bottom", h));
                    let iw = (w as f32 - l - r).max(1.0) as u32;
                    let ih = (h as f32 - t - b).max(1.0) as u32;
                    if let Some(p) = self.layer(item, iw, ih) {
                        out.draw_pixmap(l as i32, t as i32, p.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                    }
                }
                Some(out)
            }
            "shape" => self.shape(el, w, h),
            "selector" | "level-list" | "ripple" => {
                let item = el.children_named("item").last().or_else(|| el.children.first())?.clone();
                self.layer(&item, w, h)
            }
            "animated-vector" | "animated-selector" | "transition" => {
                if let Some(v) = el.attr("drawable").cloned() {
                    return self.drawable_value(&v, w, h);
                }
                let item = el.children.first()?.clone();
                self.layer(&item, w, h)
            }
            _ => None,
        }
    }

    fn adaptive(&mut self, el: &Element, size: u32, mask: bool) -> Option<Pixmap> {
        // Layers are 108dp; launchers show the inner 72dp.
        let full = (size as f32 * 108.0 / 72.0).round() as u32;
        let mut canvas = Pixmap::new(full, full)?;
        let mut drew = false;
        for name in ["background", "foreground"] {
            if let Some(layer) = el.first(name).cloned() {
                if let Some(p) = self.layer(&layer, full, full) {
                    canvas.draw_pixmap(0, 0, p.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                    drew = true;
                }
            }
        }
        if !drew {
            return None;
        }
        let off = ((full - size) / 2) as i32;
        let mut out = Pixmap::new(size, size)?;
        let m = if mask { rounded_mask(size) } else { None };
        out.draw_pixmap(-off, -off, canvas.as_ref(), &PixmapPaint::default(), Transform::identity(), m.as_ref());
        Some(out)
    }

    fn shape(&mut self, el: &Element, w: u32, h: u32) -> Option<Pixmap> {
        let mut out = Pixmap::new(w, h)?;
        let oval = matches!(el.attr("shape"), Some(Value::Int(1)));
        let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, w as f32, h as f32)?;
        let path = if oval {
            let mut pb = PathBuilder::new();
            pb.push_oval(rect);
            pb.finish()?
        } else {
            PathBuilder::from_rect(rect)
        };
        let mut paint = Paint { anti_alias: true, ..Default::default() };
        if let Some(solid_el) = el.first("solid") {
            paint.set_color(color(self.color_value(solid_el.attr("color")?)?, 1.0));
        } else if let Some(g) = el.first("gradient") {
            let vt = Transform::from_scale(w as f32, h as f32);
            let mut shader = self.gradient(g, true)?;
            shader.transform(vt);
            paint.shader = shader;
        } else {
            return Some(out);
        }
        out.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        Some(out)
    }

    fn color_value(&mut self, v: &Value) -> Option<u32> {
        match self.fill_of(v)? {
            Fill::Solid(c) => Some(c),
            Fill::Gradient(g) => self.color_value(g.attr("startColor")?),
        }
    }

    fn fill_of(&mut self, v: &Value) -> Option<Fill> {
        match v {
            Value::Color(c) => Some(Fill::Solid(*c)),
            Value::Ref(id) => {
                if let Some(c) = self.res.resolve_color(*id) {
                    return Some(Fill::Solid(c));
                }
                let path = self.candidates(*id).into_iter().find(|c| self.kind(&c.0) == Some(Kind::Xml))?.0;
                let el = axml::parse(&self.files.read(&path)?).ok()?;
                match el.name.as_str() {
                    "gradient" => Some(Fill::Gradient(el)),
                    "selector" => {
                        let item = el.children_named("item").last()?.clone();
                        let base = self.color_value(item.attr("color")?)?;
                        let a = item.attr("alpha").and_then(Value::as_f32).unwrap_or(1.0);
                        let alpha = (((base >> 24) as f32) * a).round() as u32;
                        Some(Fill::Solid((alpha << 24) | (base & 0x00ff_ffff)))
                    }
                    _ => None,
                }
            }
            Value::Str(s) => parse_hex_color(s).map(Fill::Solid),
            _ => None,
        }
    }

    fn gradient(&mut self, g: &Element, unit: bool) -> Option<Shader<'static>> {
        let f = |n: &str, d: f32| g.attr(n).and_then(Value::as_f32).unwrap_or(d);
        let mut stops: Vec<GradientStop> = Vec::new();
        for item in g.children_named("item") {
            let c = self.color_value(item.attr("color")?)?;
            stops.push(GradientStop::new(item.attr("offset").and_then(Value::as_f32).unwrap_or(0.0), color(c, 1.0)));
        }
        if stops.is_empty() {
            let sc = g.attr("startColor").cloned().and_then(|v| self.color_value(&v));
            let cc = g.attr("centerColor").cloned().and_then(|v| self.color_value(&v));
            let ec = g.attr("endColor").cloned().and_then(|v| self.color_value(&v));
            if let Some(s) = sc {
                stops.push(GradientStop::new(0.0, color(s, 1.0)));
            }
            if let Some(c) = cc {
                stops.push(GradientStop::new(0.5, color(c, 1.0)));
            }
            if let Some(e) = ec {
                stops.push(GradientStop::new(1.0, color(e, 1.0)));
            }
        }
        if stops.len() == 1 {
            stops.push(stops[0]);
        }
        let mode = match g.attr("tileMode") {
            Some(Value::Int(1)) => SpreadMode::Repeat,
            Some(Value::Int(2)) => SpreadMode::Reflect,
            _ => SpreadMode::Pad,
        };
        let ty = g.attr("type").and_then(Value::as_i64).unwrap_or(0);
        // Shape gradients use 0..1 fractions; vector gradients use viewport coordinates.
        let (cx, cy) = if unit { (f("centerX", 0.5), f("centerY", 0.5)) } else { (f("centerX", 0.0), f("centerY", 0.0)) };
        match ty {
            1 => {
                let r = f("gradientRadius", if unit { 0.5 } else { 1.0 }).max(0.001);
                RadialGradient::new(Point::from_xy(cx, cy), 0.0, Point::from_xy(cx, cy), r, stops, mode, Transform::identity())
            }
            2 => SweepGradient::new(Point::from_xy(cx, cy), 0.0, 360.0, stops, mode, Transform::identity()),
            _ => {
                let (sx, sy, ex, ey) = if unit {
                    (f("startX", 0.0), f("startY", 0.5), f("endX", 1.0), f("endY", 0.5))
                } else {
                    (f("startX", 0.0), f("startY", 0.0), f("endX", 0.0), f("endY", 0.0))
                };
                LinearGradient::new(Point::from_xy(sx, sy), Point::from_xy(ex, ey), stops, mode, Transform::identity())
            }
        }
    }

    fn vector(&mut self, el: &Element, w: u32, h: u32) -> Option<Pixmap> {
        let vw = el.attr("viewportWidth").and_then(Value::as_f32).filter(|v| *v > 0.0)?;
        let vh = el.attr("viewportHeight").and_then(Value::as_f32).filter(|v| *v > 0.0)?;
        let mut out = Pixmap::new(w, h)?;
        let alpha = el.attr("alpha").and_then(Value::as_f32).unwrap_or(1.0);
        let base = Transform::from_scale(w as f32 / vw, h as f32 / vh);
        self.vector_children(el, &mut out, base, alpha, None);
        // android:tint (SRC_IN) is common on monochrome glyph vectors.
        if let Some(tint) = el.attr("tint").cloned().and_then(|v| self.color_value(&v)) {
            let m = Mask::from_pixmap(out.as_ref(), tiny_skia::MaskType::Alpha);
            let mut tinted = Pixmap::new(w, h)?;
            tinted.fill(color(tint, 1.0));
            tinted.apply_mask(&m);
            return Some(tinted);
        }
        Some(out)
    }

    fn vector_children(&mut self, el: &Element, out: &mut Pixmap, ts: Transform, alpha: f32, clip: Option<&Mask>) {
        let mut local_clip: Option<Mask> = None;
        for child in &el.children {
            let clip_ref = local_clip.as_ref().or(clip);
            match child.name.as_str() {
                "group" => {
                    let f = |n: &str, d: f32| child.attr(n).and_then(Value::as_f32).unwrap_or(d);
                    let (px, py) = (f("pivotX", 0.0), f("pivotY", 0.0));
                    let local = Transform::from_translate(-px, -py)
                        .post_scale(f("scaleX", 1.0), f("scaleY", 1.0))
                        .post_concat(Transform::from_rotate(f("rotation", 0.0)))
                        .post_translate(f("translateX", 0.0) + px, f("translateY", 0.0) + py);
                    self.vector_children(child, out, ts.pre_concat(local), alpha, clip_ref);
                }
                "clip-path" => {
                    if let Some(path) = child.str_attr("pathData").and_then(build_path) {
                        if let Some(mut m) = Mask::new(out.width(), out.height()) {
                            m.fill_path(&path, FillRule::Winding, true, ts);
                            if let Some(parent) = clip {
                                for (a, b) in m.data_mut().iter_mut().zip(parent.data()) {
                                    *a = ((*a as u16 * *b as u16) / 255) as u8;
                                }
                            }
                            local_clip = Some(m);
                        }
                    }
                }
                "path" => self.vector_path(child, out, ts, alpha, clip_ref),
                _ => {}
            }
        }
    }

    fn vector_path(&mut self, p: &Element, out: &mut Pixmap, ts: Transform, alpha: f32, clip: Option<&Mask>) {
        let Some(path) = p.str_attr("pathData").and_then(build_path) else { return };
        let fa = p.attr("fillAlpha").and_then(Value::as_f32).unwrap_or(1.0) * alpha;
        if let Some(fill) = p.attr("fillColor").cloned().and_then(|v| self.fill_of(&v)) {
            let mut paint = Paint { anti_alias: true, ..Default::default() };
            match fill {
                Fill::Solid(c) => paint.set_color(color(c, fa)),
                Fill::Gradient(g) => match self.gradient(&g, false) {
                    Some(s) => paint.shader = s,
                    None => return,
                },
            }
            let rule = match p.attr("fillType") {
                Some(Value::Int(1)) => FillRule::EvenOdd,
                Some(Value::Str(s)) if s == "evenOdd" => FillRule::EvenOdd,
                _ => FillRule::Winding,
            };
            out.fill_path(&path, &paint, rule, ts, clip);
        }
        let sw = p.attr("strokeWidth").and_then(Value::as_f32).unwrap_or(0.0);
        if sw > 0.0 {
            if let Some(Fill::Solid(c)) = p.attr("strokeColor").cloned().and_then(|v| self.fill_of(&v)) {
                let sa = p.attr("strokeAlpha").and_then(Value::as_f32).unwrap_or(1.0) * alpha;
                let mut paint = Paint { anti_alias: true, ..Default::default() };
                paint.set_color(color(c, sa));
                let stroke = Stroke {
                    width: sw,
                    line_cap: match p.attr("strokeLineCap") {
                        Some(Value::Int(1)) => LineCap::Round,
                        Some(Value::Int(2)) => LineCap::Square,
                        _ => LineCap::Butt,
                    },
                    line_join: match p.attr("strokeLineJoin") {
                        Some(Value::Int(1)) => LineJoin::Round,
                        Some(Value::Int(2)) => LineJoin::Bevel,
                        _ => LineJoin::Miter,
                    },
                    ..Default::default()
                };
                out.stroke_path(&path, &paint, &stroke, ts, clip);
            }
        }
    }

    fn bitmap_file(&mut self, path: &str, w: u32, h: u32) -> Option<Pixmap> {
        let bytes = self.files.read(path)?;
        bitmap(&bytes, w, h)
    }
}

pub fn bitmap(bytes: &[u8], w: u32, h: u32) -> Option<Pixmap> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let img = image::imageops::resize(&img, w, h, image::imageops::FilterType::Lanczos3);
    let mut data = img.into_raw();
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u16;
        for c in &mut px[..3] {
            *c = ((*c as u16 * a + 127) / 255) as u8;
        }
    }
    Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(w, h)?)
}

fn solid(argb: u32, w: u32, h: u32) -> Option<Pixmap> {
    let mut p = Pixmap::new(w, h)?;
    p.fill(color(argb, 1.0));
    Some(p)
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let h = s.strip_prefix('#')?;
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(match h.len() {
        8 => v,
        6 => 0xff00_0000 | v,
        4 => {
            let e = |n: u32| (n & 0xf) * 0x11;
            (e(v >> 12) << 24) | (e(v >> 8) << 16) | (e(v >> 4) << 8) | e(v)
        }
        3 => {
            let e = |n: u32| (n & 0xf) * 0x11;
            0xff00_0000 | (e(v >> 8) << 16) | (e(v >> 4) << 8) | e(v)
        }
        _ => return None,
    })
}

pub fn build_path(data: &str) -> Option<tiny_skia::Path> {
    use svgtypes::SimplePathSegment as S;
    let mut pb = PathBuilder::new();
    for seg in svgtypes::SimplifyingPathParser::from(data) {
        match seg.ok()? {
            S::MoveTo { x, y } => pb.move_to(x as f32, y as f32),
            S::LineTo { x, y } => pb.line_to(x as f32, y as f32),
            S::CurveTo { x1, y1, x2, y2, x, y } => {
                pb.cubic_to(x1 as f32, y1 as f32, x2 as f32, y2 as f32, x as f32, y as f32)
            }
            S::Quadratic { x1, y1, x, y } => pb.quad_to(x1 as f32, y1 as f32, x as f32, y as f32),
            S::ClosePath => pb.close(),
        }
    }
    pb.finish()
}

fn rounded_mask(size: u32) -> Option<Mask> {
    let s = size as f32;
    let r = s * 0.22;
    let mut pb = PathBuilder::new();
    pb.move_to(r, 0.0);
    pb.line_to(s - r, 0.0);
    pb.quad_to(s, 0.0, s, r);
    pb.line_to(s, s - r);
    pb.quad_to(s, s, s - r, s);
    pb.line_to(r, s);
    pb.quad_to(0.0, s, 0.0, s - r);
    pb.line_to(0.0, r);
    pb.quad_to(0.0, 0.0, r, 0.0);
    pb.close();
    let mut m = Mask::new(size, size)?;
    m.fill_path(&pb.finish()?, FillRule::Winding, true, Transform::identity());
    Some(m)
}

/// Straight (non-premultiplied) RGBA from a tiny-skia pixmap.
pub fn to_rgba(p: &Pixmap) -> image::RgbaImage {
    let mut data = p.data().to_vec();
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    image::RgbaImage::from_raw(p.width(), p.height(), data).expect("pixmap size")
}

/// Multi-resolution .ico (PNG-compressed entries, supported since Windows Vista).
pub fn to_ico(img: &image::RgbaImage) -> Vec<u8> {
    let sizes = [256u32, 64, 48, 32, 24, 16];
    let pngs: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let scaled = if img.width() == s {
                img.clone()
            } else {
                image::imageops::resize(img, s, s, image::imageops::FilterType::Lanczos3)
            };
            let mut buf = Vec::new();
            let _ = scaled.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png);
            buf
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, png) in sizes.iter().zip(&pngs) {
        let d = if *s >= 256 { 0 } else { *s as u8 };
        out.extend_from_slice(&[d, d, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in pngs {
        out.extend_from_slice(&png);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex_color("#FF3DDC84"), Some(0xff3ddc84));
        assert_eq!(parse_hex_color("#3DDC84"), Some(0xff3ddc84));
        assert_eq!(parse_hex_color("#f00"), Some(0xffff0000));
    }

    #[test]
    fn android_path_syntax() {
        // Android allows "1.5.5" (two numbers) and implicit commands.
        assert!(build_path("M12,2C6.48,2 2,6.48 2,12s4.48,10 10,10 10,-4.48 10,-10S17.52,2 12,2z").is_some());
        assert!(build_path("M0 0l1.5.5h2v2z").is_some());
    }

    #[test]
    fn ico_layout() {
        let img = image::RgbaImage::from_pixel(256, 256, image::Rgba([10, 20, 30, 255]));
        let ico = to_ico(&img);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 6, 0]);
        assert_eq!(ico[6], 0); // 256 encoded as 0
        let first_off = u32::from_le_bytes(ico[18..22].try_into().unwrap()) as usize;
        assert_eq!(&ico[first_off..first_off + 4], b"\x89PNG");
    }
}
