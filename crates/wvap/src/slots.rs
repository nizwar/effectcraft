//! Slots: layers the app fills with its own picture or text.
//!
//! A layer named `{{key}}` is a slot (`{{avatar}}`, `{{name}}`): a text layer is a text slot,
//! any other layer with pixels an image slot. It is not rendered into the video. Per frame, its
//! transform and opacity become the slot track, and its masks and track matte (its own alpha
//! over the slot box) become the slot's mask region, or `null` when the box is always fully
//! visible. The box is the layer's source (a solid, footage or precomp), a text layer's
//! paragraph box or the bounds of its placeholder text, or a shape layer's bounds.
//!
//! A slot is drawn below the video when no rendered layer is below it in the comp, else above.

use effectcraft_effects::Buf;
use effectcraft_geom::{Mat3, vec2};
use effectcraft_keyframe::Justify;
use effectcraft_project::{GroupKind, Layer, LayerId, LayerSource, MatteKind};
use effectcraft_raster::Image;
use effectcraft_render::EvalCtx;
use serde_json::json;

use crate::manifest::valid_key;
use crate::{Error, Result};

/// The text slot's smallest scale before the text is cut with an ellipsis.
pub const MIN_TEXT_SCALE: f64 = 0.6;
/// The Drop Shadow effect a text slot takes its shadow from (besides the Drop Shadow style).
const DROP_SHADOW_EFFECT: &str = "ec.perspective.dropshadow";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Text,
}

/// A slot layer of the comp.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotLayer {
    pub layer: LayerId,
    pub key: String,
    pub kind: Kind,
    /// Drawn below the video.
    pub below: bool,
    /// The box's top-left corner in layer pixels, and its size.
    pub origin: [f64; 2],
    pub size: (u32, u32),
}

impl SlotLayer {
    /// Slot pixels → comp pixels: the layer's transform with the box's corner.
    pub fn matrix(&self, ctx: &EvalCtx, layer: &Layer) -> Mat3 {
        ctx.layer_to_comp(layer).0 * Mat3::translate(vec2(self.origin[0], self.origin[1]))
    }
}

/// `avatar` for a layer named `{{avatar}}` (spaces inside the braces are ignored).
pub fn slot_key(name: &str) -> Option<&str> {
    name.trim().strip_prefix("{{")?.strip_suffix("}}").map(str::trim)
}

fn bad(msg: String) -> Error {
    Error::Format(msg)
}

/// The box of a slot layer at the context time: its corner in layer pixels and its size.
fn slot_box(ctx: &EvalCtx, l: &Layer) -> Option<([f64; 2], (u32, u32))> {
    let size = |w: f64, h: f64| -> Option<(u32, u32)> { (w >= 1.0 && h >= 1.0 && w.is_finite() && h.is_finite()).then(|| (w.ceil() as u32, h.ceil() as u32)) };
    match &l.source {
        LayerSource::Text => {
            let doc = effectcraft_render::text::source_text(ctx, l)?;
            if let Some([w, h]) = doc.box_size {
                return Some((doc.box_pos, size(w, h)?));
            }
            let paths: Vec<_> = effectcraft_render::text::glyph_paths(ctx, l).into_iter().map(|(p, _)| p).collect();
            let b = effectcraft_path::bounds(&paths)?;
            Some(([b.x0.floor(), b.y0.floor()], size(b.x1.ceil() - b.x0.floor(), b.y1.ceil() - b.y0.floor())?))
        }
        LayerSource::Shape => {
            let buf = effectcraft_render::shapes::render(ctx, l, l.props.sub("contents")?, 1.0);
            (buf.img.width > 4).then_some(())?;
            Some(([2.0 - buf.offset[0], 2.0 - buf.offset[1]], size(buf.img.width as f64 - 4.0, buf.img.height as f64 - 4.0)?))
        }
        LayerSource::Footage { .. } | LayerSource::Comp { .. } | LayerSource::Solid { .. } => {
            let (w, h) = ctx.source_size(l);
            Some(([0.0, 0.0], size(w as f64, h as f64)?))
        }
        _ => None,
    }
}

/// The slot layers of the comp at `ctx`, top to bottom. A slot layer that is 3D, an adjustment
/// layer or has no box, and a key that is not valid or is used twice, are errors.
pub fn find(ctx: &EvalCtx) -> Result<Vec<SlotLayer>> {
    let layers = &ctx.comp.layers;
    let mut out: Vec<SlotLayer> = vec![];
    for (i, l) in layers.iter().enumerate() {
        let Some(key) = slot_key(&l.name) else { continue };
        if !valid_key(key) || out.iter().any(|s| s.key == key) {
            return Err(bad(format!("the slot layer `{}` needs a key of 1 to 64 letters, digits, `_`, `.` or `-` that no other slot uses", l.name)));
        }
        if l.is_3d() || l.switches.adjustment {
            return Err(bad(format!("the slot layer `{}` is 3D or an adjustment layer: a slot is a 2D layer", l.name)));
        }
        // Sized where the layer starts, so that a text placeholder that types on still counts.
        let at = ctx.at(l.in_point.max(effectcraft_time::Tick::ZERO));
        let (origin, size) = slot_box(&at, l).ok_or_else(|| {
            bad(format!(
                "the slot layer `{}` has no box: use a solid, footage, a precomp, a shape, or a text layer with placeholder text or a paragraph box",
                l.name
            ))
        })?;
        let kind = if matches!(l.source, LayerSource::Text) { Kind::Text } else { Kind::Image };
        let below = layers.iter().skip(i + 1).all(|o| slot_key(&o.name).is_some() || !o.has_video() || o.is_camera() || matches!(o.source, LayerSource::Null));
        out.push(SlotLayer { layer: l.id, key: key.to_string(), kind, below, origin, size });
    }
    Ok(out)
}

/// The slot's track entry at the context time, `[a, b, c, d, tx, ty, opacity]`, or `None` when
/// the layer is not shown then.
pub fn track(ctx: &EvalCtx, l: &Layer, s: &SlotLayer) -> Option<[f64; 7]> {
    if !l.is_active_at(ctx.time) {
        return None;
    }
    let opacity = ctx.opacity(l).clamp(0.0, 1.0);
    let m = s.matrix(ctx, l).0;
    let e = [m[0][0], m[1][0], m[0][1], m[1][1], m[0][2], m[1][2], opacity];
    let det = (e[0] * e[3] - e[1] * e[2]).abs();
    (opacity >= 0.5 / 255.0 && det > 1e-9 && e.iter().all(|v| v.is_finite())).then_some(e)
}

/// A matte's value from a premultiplied pixel.
pub fn matte_value(p: [f32; 4], kind: MatteKind) -> f32 {
    let luma = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
    match kind {
        MatteKind::Alpha => p[3],
        MatteKind::AlphaInverted => 1.0 - p[3],
        MatteKind::Luma => luma,
        MatteKind::LumaInverted => 1.0 - luma,
    }
    .clamp(0.0, 1.0)
}

/// Bilinear sample of a premultiplied image at a point in pixel units (outside: transparent).
fn sample(img: &Image, x: f64, y: f64) -> [f32; 4] {
    let (fx, fy) = (x - 0.5, y - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = ((fx - x0) as f32, (fy - y0) as f32);
    let px = |xx: f64, yy: f64| -> [f32; 4] {
        if xx < 0.0 || yy < 0.0 || xx >= img.width as f64 || yy >= img.height as f64 {
            return [0.0; 4];
        }
        img.data.get(yy as usize * img.width as usize + xx as usize).copied().unwrap_or([0.0; 4])
    };
    let (a, b, c, d) = (px(x0, y0), px(x0 + 1.0, y0), px(x0, y0 + 1.0), px(x0 + 1.0, y0 + 1.0));
    std::array::from_fn(|i| (a[i] * (1.0 - tx) + b[i] * tx) * (1.0 - ty) + (c[i] * (1.0 - tx) + d[i] * tx) * ty)
}

/// The slot's mask at the context time, `size` pixels over the slot box: its masks, times its
/// track matte (`matte`: the matte layer rendered alone in comp pixels, and how it is read).
pub fn mask(ctx: &EvalCtx, l: &Layer, s: &SlotLayer, size: (u32, u32), matte: Option<(&Image, MatteKind)>) -> Vec<f32> {
    let (mw, mh) = (size.0.max(1), size.1.max(1));
    let (sx, sy) = (mw as f64 / s.size.0 as f64, mh as f64 / s.size.1 as f64);
    let mut buf = Buf { img: Image::filled(mw, mh, [1.0; 4]), offset: [-s.origin[0] * sx, -s.origin[1] * sx], scale: sx };
    let blur = effectcraft_render::masks::MaskBlur { allowed: false, layer: false, samples: 1 };
    effectcraft_render::masks::apply(ctx, l, &mut buf, blur);
    let mut out: Vec<f32> = buf.img.data.iter().map(|p| p[3].clamp(0.0, 1.0)).collect();
    if let Some((img, kind)) = matte {
        let m = s.matrix(ctx, l);
        for (i, o) in out.iter_mut().enumerate() {
            let (x, y) = ((i % mw as usize) as f64 + 0.5, (i / mw as usize) as f64 + 0.5);
            let p = m.apply(vec2(x / sx, y / sy));
            *o *= matte_value(sample(img, p.x, p.y), kind);
        }
    }
    out
}

fn hex(c: [f32; 4]) -> String {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    format!("#{:02X}{:02X}{:02X}{:02X}", b(c[3]), b(c[0]), b(c[1]), b(c[2]))
}

/// 100 … 900 from a font style name (`Bold`, `SemiBold Italic`, …).
pub fn weight(style: &str, faux_bold: bool) -> u32 {
    let s = style.to_ascii_lowercase().replace([' ', '-', '_'], "");
    let table: [(&str, u32); 14] = [
        ("extralight", 200),
        ("ultralight", 200),
        ("semibold", 600),
        ("demibold", 600),
        ("extrabold", 800),
        ("ultrabold", 800),
        ("thin", 100),
        ("hairline", 100),
        ("light", 300),
        ("medium", 500),
        ("bold", 700),
        ("heavy", 800),
        ("black", 900),
        ("regular", 400),
    ];
    let w = table.iter().find(|(k, _)| s.contains(k)).map_or(400, |(_, w)| *w);
    if faux_bold { w.max(700) } else { w }
}

fn effect_shadow(ctx: &EvalCtx, l: &Layer) -> Option<serde_json::Value> {
    let g = l
        .effects()
        .filter(|_| l.switches.effects)?
        .groups()
        .find(|g| g.enabled && matches!(&g.kind, GroupKind::Effect { effect } if effect == DROP_SHADOW_EFFECT))?;
    let mut c = ctx.color(l, g, "color");
    c[3] *= (ctx.f(l, g, "opacity", 50.0) / 100.0) as f32;
    let (dir, dist) = (ctx.f(l, g, "direction", 135.0).to_radians(), ctx.f(l, g, "distance", 5.0));
    Some(json!({"color": hex(c), "radius": ctx.f(l, g, "softness", 0.0), "dx": dir.sin() * dist, "dy": -dir.cos() * dist}))
}

fn style_shadow(ctx: &EvalCtx, l: &Layer) -> Option<serde_json::Value> {
    let styles = l.props.sub(effectcraft_project::styles::GROUP).filter(|g| g.enabled)?;
    let g = styles.sub("dropShadow").filter(|g| g.enabled)?;
    let mut c = ctx.color(l, g, "color");
    c[3] *= (ctx.f(l, g, "opacity", 75.0) / 100.0) as f32;
    let global = ctx.b(l, g, "useGlobalLight");
    let angle = if global { ctx.value(l, &ctx.comp.global_light.angle).as_f64() } else { ctx.f(l, g, "angle", 120.0) };
    // The angle is where the light comes from; the shadow falls the other way (y down).
    let (a, d) = (angle.to_radians(), ctx.f(l, g, "distance", 5.0));
    Some(json!({"color": hex(c), "radius": ctx.f(l, g, "size", 5.0), "dx": -a.cos() * d, "dy": a.sin() * d}))
}

/// A text slot's `text` style from its text layer at the context time.
pub fn text_style(ctx: &EvalCtx, l: &Layer, s: &SlotLayer) -> serde_json::Value {
    let doc = effectcraft_render::text::source_text(ctx, l).unwrap_or_default();
    let align = match doc.justify {
        Justify::Left | Justify::JustifyLastLeft => "start",
        Justify::Right | Justify::JustifyLastRight => "end",
        Justify::Center | Justify::JustifyLastCenter | Justify::JustifyAll => "center",
    };
    let fill = if doc.apply_fill { doc.fill } else { [0.0; 4] };
    let leading = doc.leading.unwrap_or(doc.size * 1.2).max(1.0);
    let lines = if doc.box_size.is_some() { ((s.size.1 as f64 / leading).floor() as u32).max(1) } else { doc.text.lines().count().max(1) as u32 };
    let mut t = json!({
        "size": doc.size.max(1.0),
        "weight": weight(&doc.style, doc.faux_bold),
        "color": hex(fill),
        "align": align,
        "maxLines": lines,
        "minScale": MIN_TEXT_SCALE,
    });
    if let Some(o) = t.as_object_mut() {
        if let Some(sh) = effect_shadow(ctx, l).or_else(|| style_shadow(ctx, l)) {
            o.insert("shadow".into(), sh);
        }
        if doc.apply_stroke && doc.stroke_width > 0.0 {
            o.insert("stroke".into(), json!({"color": hex(doc.stroke), "width": doc.stroke_width}));
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_names_and_weights() {
        assert_eq!(slot_key("{{avatar}}"), Some("avatar"));
        assert_eq!(slot_key(" {{ name }} "), Some("name"));
        assert_eq!(slot_key("avatar"), None);
        assert_eq!(slot_key("{{avatar"), None);
        assert_eq!((weight("Bold", false), weight("SemiBold Italic", false), weight("Regular", true), weight("Black", false)), (700, 600, 700, 900));
        assert_eq!(weight("Extra Light", false), 200);
        assert_eq!(hex([1.0, 0.0, 0.5, 0.5]), "#80FF0080");
        assert_eq!(matte_value([0.5, 0.5, 0.5, 0.5], MatteKind::AlphaInverted), 0.5);
    }
}
