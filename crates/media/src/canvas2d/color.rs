//! Straight (non-premultiplied) 8-bit RGBA + a small CSS color parser
//! (KYVELIX-W96A).
//!
//! The canvas backing store is premultiplied (tiny-skia's native layout);
//! [`Rgba`] is the straight form the JS surface and `getImageData` speak.
//! The parser covers the forms real pages set on `fillStyle`/`strokeStyle`:
//! `#rgb` / `#rgba` / `#rrggbb` / `#rrggbbaa`, `rgb()` / `rgba()`,
//! `hsl()` / `hsla()`, `transparent`, and the 148 CSS named colors. It
//! intentionally does NOT depend on the `fp` crate — colors are
//! self-contained here (seam law: media owns its own raster types).

/// Straight (non-premultiplied) 8-bit RGBA color.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    pub const BLACK: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    pub const WHITE: Rgba = Rgba {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Opaque color from RGB.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Replace the alpha channel.
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Straight RGBA -> tiny-skia non-premultiplied [`tiny_skia::Color`].
    pub fn to_color(self) -> tiny_skia::Color {
        tiny_skia::Color::from_rgba8(self.r, self.g, self.b, self.a)
    }

    /// Apply a 0..1 alpha multiplier (Canvas `globalAlpha`) to the straight
    /// color, returning straight RGBA.
    pub fn scale_alpha(self, alpha: f64) -> Self {
        let a = (self.a as f64 * alpha.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8;
        Self { a, ..self }
    }
}

/// CSS named colors (name -> 0xRRGGBB). Lowercase ASCII names, sorted for
/// binary search.
pub const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xF0F8FF),
    ("antiquewhite", 0xFAEBD7),
    ("aqua", 0x00FFFF),
    ("aquamarine", 0x7FFFD4),
    ("azure", 0xF0FFFF),
    ("beige", 0xF5F5DC),
    ("bisque", 0xFFE4C4),
    ("black", 0x000000),
    ("blanchedalmond", 0xFFEBCD),
    ("blue", 0x0000FF),
    ("blueviolet", 0x8A2BE2),
    ("brown", 0xA52A2A),
    ("burlywood", 0xDEB887),
    ("cadetblue", 0x5F9EA0),
    ("chartreuse", 0x7FFF00),
    ("chocolate", 0xD2691E),
    ("coral", 0xFF7F50),
    ("cornflowerblue", 0x6495ED),
    ("cornsilk", 0xFFF8DC),
    ("crimson", 0xDC143C),
    ("cyan", 0x00FFFF),
    ("darkblue", 0x00008B),
    ("darkcyan", 0x008B8B),
    ("darkgoldenrod", 0xB8860B),
    ("darkgray", 0xA9A9A9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xA9A9A9),
    ("darkkhaki", 0xBDB76B),
    ("darkmagenta", 0x8B008B),
    ("darkolivegreen", 0x556B2F),
    ("darkorange", 0xFF8C00),
    ("darkorchid", 0x9932CC),
    ("darkred", 0x8B0000),
    ("darksalmon", 0xE9967A),
    ("darkseagreen", 0x8FBC8F),
    ("darkslateblue", 0x483D8B),
    ("darkslategray", 0x2F4F4F),
    ("darkslategrey", 0x2F4F4F),
    ("darkturquoise", 0x00CED1),
    ("darkviolet", 0x9400D3),
    ("deeppink", 0xFF1493),
    ("deepskyblue", 0x00BFFF),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1E90FF),
    ("firebrick", 0xB22222),
    ("floralwhite", 0xFFFAF0),
    ("forestgreen", 0x228B22),
    ("fuchsia", 0xFF00FF),
    ("gainsboro", 0xDCDCDC),
    ("ghostwhite", 0xF8F8FF),
    ("gold", 0xFFD700),
    ("goldenrod", 0xDAA520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xADFF2F),
    ("grey", 0x808080),
    ("honeydew", 0xF0FFF0),
    ("hotpink", 0xFF69B4),
    ("indianred", 0xCD5C5C),
    ("indigo", 0x4B0082),
    ("ivory", 0xFFFFF0),
    ("khaki", 0xF0E68C),
    ("lavender", 0xE6E6FA),
    ("lavenderblush", 0xFFF0F5),
    ("lawngreen", 0x7CFC00),
    ("lemonchiffon", 0xFFFACD),
    ("lightblue", 0xADD8E6),
    ("lightcoral", 0xF08080),
    ("lightcyan", 0xE0FFFF),
    ("lightgoldenrodyellow", 0xFAFAD2),
    ("lightgray", 0xD3D3D3),
    ("lightgreen", 0x90EE90),
    ("lightgrey", 0xD3D3D3),
    ("lightpink", 0xFFB6C1),
    ("lightsalmon", 0xFFA07A),
    ("lightseagreen", 0x20B2AA),
    ("lightskyblue", 0x87CEFA),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xB0C4DE),
    ("lightyellow", 0xFFFFE0),
    ("lime", 0x00FF00),
    ("limegreen", 0x32CD32),
    ("linen", 0xFAF0E6),
    ("magenta", 0xFF00FF),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66CDAA),
    ("mediumblue", 0x0000CD),
    ("mediumorchid", 0xBA55D3),
    ("mediumpurple", 0x9370DB),
    ("mediumseagreen", 0x3CB371),
    ("mediumslateblue", 0x7B68EE),
    ("mediumspringgreen", 0x00FA9A),
    ("mediumturquoise", 0x48D1CC),
    ("mediumvioletred", 0xC71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xF5FFFA),
    ("mistyrose", 0xFFE4E1),
    ("moccasin", 0xFFE4B5),
    ("navajowhite", 0xFFDEAD),
    ("navy", 0x000080),
    ("oldlace", 0xFDF5E6),
    ("olive", 0x808000),
    ("olivedrab", 0x6B8E23),
    ("orange", 0xFFA500),
    ("orangered", 0xFF4500),
    ("orchid", 0xDA70D6),
    ("palegoldenrod", 0xEEE8AA),
    ("palegreen", 0x98FB98),
    ("paleturquoise", 0xAFEEEE),
    ("palevioletred", 0xDB7093),
    ("papayawhip", 0xFFEFD5),
    ("peachpuff", 0xFFDAB9),
    ("peru", 0xCD853F),
    ("pink", 0xFFC0CB),
    ("plum", 0xDDA0DD),
    ("powderblue", 0xB0E0E6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xFF0000),
    ("rosybrown", 0xBC8F8F),
    ("royalblue", 0x4169E1),
    ("saddlebrown", 0x8B4513),
    ("salmon", 0xFA8072),
    ("sandybrown", 0xF4A460),
    ("seagreen", 0x2E8B57),
    ("seashell", 0xFFF5EE),
    ("sienna", 0xA0520D),
    ("silver", 0xC0C0C0),
    ("skyblue", 0x87CEEB),
    ("slateblue", 0x6A5ACD),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xFFFAFA),
    ("springgreen", 0x00FF7F),
    ("steelblue", 0x4682B4),
    ("tan", 0xD2B48C),
    ("teal", 0x008080),
    ("thistle", 0xD8BFD8),
    ("tomato", 0xFF6347),
    ("turquoise", 0x40E0D0),
    ("violet", 0xEE82EE),
    ("wheat", 0xF5DEB3),
    ("white", 0xFFFFFF),
    ("whitesmoke", 0xF5F5F5),
    ("yellow", 0xFFFF00),
    ("yellowgreen", 0x9ACD32),
];

/// Parse a CSS color string into straight [`Rgba`]. Returns `None` for
/// anything unrecognized (the caller then keeps the previous style, matching
/// the spec's "ignore invalid assignments").
pub fn parse_css(s: &str) -> Option<Rgba> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if lower == "transparent" {
        return Some(Rgba::TRANSPARENT);
    }
    if let Some(rest) = lower.strip_prefix('#') {
        return parse_hex(rest);
    }
    if let Some(open) = lower.find('(') {
        if lower.ends_with(')') {
            let name = lower[..open].trim();
            let args = &lower[open + 1..lower.len() - 1];
            match name {
                "rgb" | "rgba" => return parse_rgb(args),
                "hsl" | "hsla" => return parse_hsl(args),
                _ => return None,
            }
        }
    }
    named_color(&lower)
}

fn named_color(name: &str) -> Option<Rgba> {
    NAMED_COLORS
        .binary_search_by(|(n, _)| (*n).cmp(name))
        .ok()
        .map(|i| {
            let v = NAMED_COLORS[i].1;
            Rgba::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
        })
}

fn hex_val(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

fn parse_hex(s: &str) -> Option<Rgba> {
    let h = s.as_bytes();
    let v = |i: usize| hex_val(*h.get(i)?);
    match h.len() {
        3 => Some(Rgba::rgb(v(0)? * 17, v(1)? * 17, v(2)? * 17)),
        4 => Some(Rgba::new(v(0)? * 17, v(1)? * 17, v(2)? * 17, v(3)? * 17)),
        6 => Some(Rgba::rgb(
            (v(0)? << 4) | v(1)?,
            (v(2)? << 4) | v(3)?,
            (v(4)? << 4) | v(5)?,
        )),
        8 => Some(Rgba::new(
            (v(0)? << 4) | v(1)?,
            (v(2)? << 4) | v(3)?,
            (v(4)? << 4) | v(5)?,
            (v(6)? << 4) | v(7)?,
        )),
        _ => None,
    }
}

/// Split a functional-notation argument list on whitespace/commas, keeping a
/// lone `/` as its own token so modern `rgb(r g b / a)` and legacy
/// `rgba(r, g, b, a)` both parse. Returns (components, alpha_token).
///
/// The tokens borrow from `args` directly — the caller must keep `args`
/// alive, which it always does (it is the string being parsed).
fn split_args(args: &str) -> (Vec<&str>, Option<&str>) {
    let mut comps: Vec<&str> = Vec::new();
    let mut alpha: Option<&str> = None;
    let mut slash = false;
    for tok in args.split(|c: char| c == ',' || c.is_whitespace() || c == '/') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        if slash {
            alpha = Some(tok);
            slash = false;
        } else {
            comps.push(tok);
        }
    }
    (comps, alpha)
}

/// Parse a color channel: `0..255` number or `0%..100%`.
fn parse_channel(s: &str) -> Option<u8> {
    if let Some(p) = s.strip_suffix('%') {
        let v: f64 = p.trim().parse().ok()?;
        return Some((v / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8);
    }
    let v: f64 = s.parse().ok()?;
    Some(v.round().clamp(0.0, 255.0) as u8)
}

/// Parse an alpha: `0..1` number or `0%..100%`.
fn parse_alpha(s: &str) -> Option<u8> {
    if let Some(p) = s.strip_suffix('%') {
        let v: f64 = p.trim().parse().ok()?;
        return Some((v / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8);
    }
    let v: f64 = s.parse().ok()?;
    Some((v * 255.0).round().clamp(0.0, 255.0) as u8)
}

fn parse_rgb(args: &str) -> Option<Rgba> {
    let (comps, alpha) = split_args(args);
    if comps.len() < 3 {
        return None;
    }
    let r = parse_channel(comps[0])?;
    let g = parse_channel(comps[1])?;
    let b = parse_channel(comps[2])?;
    let a = match alpha {
        Some(a) => parse_alpha(a)?,
        None if comps.len() >= 4 => parse_alpha(comps[3])?,
        None => 255,
    };
    Some(Rgba::new(r, g, b, a))
}

fn parse_hsl(args: &str) -> Option<Rgba> {
    let (comps, alpha) = split_args(args);
    if comps.len() < 3 {
        return None;
    }
    let h = parse_hue(comps[0])?;
    let s = parse_pct(comps[1])?;
    let l = parse_pct(comps[2])?;
    let a = match alpha {
        Some(a) => parse_alpha(a)?,
        None if comps.len() >= 4 => parse_alpha(comps[3])?,
        None => 255,
    };
    let (r, g, b) = hsl_to_rgb(h, s, l);
    Some(Rgba::new(r, g, b, a))
}

/// Parse a hue in degrees (optionally suffixed `deg`/`rad`/`grad`/`turn`).
fn parse_hue(s: &str) -> Option<f64> {
    let s = s.trim();
    for (suffix, scale) in [
        ("deg", 1.0),
        ("rad", 180.0 / PI),
        ("grad", 0.9),
        ("turn", 360.0),
    ] {
        if let Some(p) = s.strip_suffix(suffix) {
            let v: f64 = p.trim().parse().ok()?;
            return Some(v * scale);
        }
    }
    s.parse::<f64>().ok()
}

/// Parse a percentage `0%..100%` into 0..1.
fn parse_pct(s: &str) -> Option<f64> {
    let p = s.strip_suffix('%')?;
    let v: f64 = p.trim().parse().ok()?;
    Some((v / 100.0).clamp(0.0, 1.0))
}

const PI: f64 = std::f64::consts::PI;

/// HSL (h in degrees, s/l in 0..1) -> RGB 0..255.
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0) / 360.0;
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s == 0.0 {
        let v = (l * 255.0).round() as u8;
        return (v, v, v);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let to_rgb = |t: f64| -> u8 {
        let mut t = t;
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let v = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 1.0 / 2.0 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    };
    (to_rgb(h + 1.0 / 3.0), to_rgb(h), to_rgb(h - 1.0 / 3.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_forms() {
        assert_eq!(parse_css("#f00"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(parse_css("#ff0000"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(parse_css("#00ff0080"), Some(Rgba::new(0, 255, 0, 128)));
        assert_eq!(parse_css("#f00f"), Some(Rgba::new(255, 0, 0, 255)));
    }

    #[test]
    fn rgb_forms() {
        assert_eq!(parse_css("rgb(255, 0, 0)"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(
            parse_css("rgba(0,0,255,0.5)"),
            Some(Rgba::new(0, 0, 255, 128))
        );
        assert_eq!(
            parse_css("rgb(0 128 0 / 50%)"),
            Some(Rgba::new(0, 128, 0, 128))
        );
        assert_eq!(parse_css("rgb(100%, 0%, 0%)"), Some(Rgba::rgb(255, 0, 0)));
    }

    #[test]
    fn hsl_forms() {
        assert_eq!(parse_css("hsl(0, 100%, 50%)"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(parse_css("hsl(120, 100%, 50%)"), Some(Rgba::rgb(0, 255, 0)));
        // gray
        assert_eq!(parse_css("hsl(0, 0%, 50%)"), Some(Rgba::rgb(128, 128, 128)));
    }

    #[test]
    fn named_and_transparent() {
        assert_eq!(parse_css("red"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(parse_css("REBECCAPURPLE"), Some(Rgba::rgb(102, 51, 153)));
        assert_eq!(parse_css("transparent"), Some(Rgba::TRANSPARENT));
        assert_eq!(parse_css("not-a-color"), None);
    }

    #[test]
    fn scale_alpha() {
        let c = Rgba::rgb(255, 0, 0).scale_alpha(0.5);
        assert_eq!(c.a, 128);
    }
}
