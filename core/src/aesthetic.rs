//! Unified Rust Design Engine: W3C APCA 0.0.98G-4g contrast, 6-axis deterministic
//! design audit, compact WDS/2 spec compiler, persistent taste-memory graph,
//! Bradley-Terry pairwise ranker, and visual critique planning.

use crate::config::Ctx;
use crate::fslock::{write_atomic, Lock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_VAR_DEPTH: usize = 16;
const UI_EXTENSIONS: &[&str] = &[
    "html", "htm", "css", "scss", "jsx", "tsx", "vue", "svelte", "astro",
];

// ---------------------------------------------------------------------------
// Archetypes & Anti-Slop Tables
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Archetype {
    pub id: &'static str,
    pub label: &'static str,
    pub polarity: &'static str,
    pub surfaces: [&'static str; 3],
    pub inks: [&'static str; 2],
    pub accent: &'static str,
    pub cta_bg: &'static str,
    pub cta_fg: &'static str,
    pub h1_ratio: f64,
    pub ws_target: f64,
}

pub const ARCHETYPES: &[Archetype] = &[
    Archetype {
        id: "obsidian-precision",
        label: "Obsidian Precision",
        polarity: "dark",
        surfaces: ["#0E0E11", "#16161B", "#201F25"],
        inks: ["#F4F2EE", "#C1BCB4"],
        accent: "#E0784B",
        cta_bg: "#B5471D",
        cta_fg: "#FFFFFF",
        h1_ratio: 2.6,
        ws_target: 0.36,
    },
    Archetype {
        id: "warm-atelier",
        label: "Warm Atelier Paper",
        polarity: "light",
        surfaces: ["#F7F5F0", "#FFFFFF", "#EDE9E0"],
        inks: ["#181715", "#57524A"],
        accent: "#C95B2E",
        cta_bg: "#B5471D",
        cta_fg: "#FFFFFF",
        h1_ratio: 2.4,
        ws_target: 0.38,
    },
    Archetype {
        id: "editorial-serif",
        label: "Editorial Monograph",
        polarity: "dark",
        surfaces: ["#111114", "#1A191F", "#25242C"],
        inks: ["#F6F3EC", "#C3BDB4"],
        accent: "#D98A4E",
        cta_bg: "#A8421A",
        cta_fg: "#FFFFFF",
        h1_ratio: 3.1,
        ws_target: 0.4,
    },
    Archetype {
        id: "technical-blueprint",
        label: "Technical Blueprint",
        polarity: "dark",
        surfaces: ["#0B0F14", "#131A22", "#1C2530"],
        inks: ["#EEF3F8", "#ADC0D4"],
        accent: "#5A9CF8",
        cta_bg: "#1F5FB8",
        cta_fg: "#FFFFFF",
        h1_ratio: 2.2,
        ws_target: 0.32,
    },
    Archetype {
        id: "kinetic-stage",
        label: "Kinetic 3D Stage",
        polarity: "dark",
        surfaces: ["#0C0C0F", "#15161D", "#1E202B"],
        inks: ["#F4F4F6", "#B9BCC6"],
        accent: "#E0784B",
        cta_bg: "#B5471D",
        cta_fg: "#FFFFFF",
        h1_ratio: 2.8,
        ws_target: 0.38,
    },
    Archetype {
        id: "split-contrast",
        label: "Swiss Split Contrast",
        polarity: "light",
        surfaces: ["#F4F3EF", "#FFFFFF", "#E6E3DB"],
        inks: ["#121316", "#4B4E57"],
        accent: "#1D4ED8",
        cta_bg: "#1E40AF",
        cta_fg: "#FFFFFF",
        h1_ratio: 2.7,
        ws_target: 0.36,
    },
];

const SLOP_COPY_PHRASES: &[&str] = &[
    "revolutionize your workflow",
    "elevate your",
    "unleash the power",
    "next-gen ai platform",
    "next gen ai platform",
    "welcome to our platform",
    "lorem ipsum",
    "acme corp",
];

const LAYOUT_THRASH_PROPS: &[&str] = &[
    "width",
    "height",
    "top",
    "left",
    "right",
    "bottom",
    "margin",
    "margin-top",
    "margin-left",
    "margin-right",
    "margin-bottom",
    "padding",
    "padding-top",
    "padding-left",
    "padding-right",
    "padding-bottom",
    "all",
];

// ---------------------------------------------------------------------------
// Color Parsing, CSS Variables & Exact W3C APCA 0.0.98G-4g
// ---------------------------------------------------------------------------

fn named_color(name: &str) -> Option<[u8; 3]> {
    match name {
        "black" => Some([0, 0, 0]),
        "white" => Some([255, 255, 255]),
        "red" => Some([255, 0, 0]),
        "green" => Some([0, 128, 0]),
        "blue" => Some([0, 0, 255]),
        "yellow" => Some([255, 255, 0]),
        "cyan" | "aqua" => Some([0, 255, 255]),
        "magenta" | "fuchsia" => Some([255, 0, 255]),
        "gray" | "grey" => Some([128, 128, 128]),
        "silver" => Some([192, 192, 192]),
        "maroon" => Some([128, 0, 0]),
        "olive" => Some([128, 128, 0]),
        "lime" => Some([0, 255, 0]),
        "teal" => Some([0, 128, 128]),
        "navy" => Some([0, 0, 128]),
        "purple" => Some([128, 0, 128]),
        "orange" => Some([255, 165, 0]),
        "pink" => Some([255, 192, 203]),
        "brown" => Some([165, 42, 42]),
        "coral" => Some([255, 127, 80]),
        "crimson" => Some([220, 20, 60]),
        "indigo" => Some([75, 0, 130]),
        "violet" => Some([238, 130, 238]),
        "gold" => Some([255, 215, 0]),
        "beige" => Some([245, 245, 220]),
        "ivory" => Some([255, 255, 240]),
        "linen" => Some([250, 240, 230]),
        "whitesmoke" => Some([245, 245, 245]),
        "lightgray" | "lightgrey" => Some([211, 211, 211]),
        "darkgray" | "darkgrey" => Some([169, 169, 169]),
        "dimgray" | "dimgrey" => Some([105, 105, 105]),
        "slategray" | "slategrey" => Some([112, 128, 144]),
        "darkslategray" | "darkslategrey" => Some([47, 79, 79]),
        _ => None,
    }
}

fn parse_rgb_component(tok: &str) -> Option<u8> {
    let t = tok.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let v: f64 = pct.trim().parse().ok()?;
        Some(((v / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8)
    } else {
        let v: f64 = t.parse().ok()?;
        Some(v.round().clamp(0.0, 255.0) as u8)
    }
}

fn parse_alpha_component(tok: &str) -> Option<f64> {
    let t = tok.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let v: f64 = pct.trim().parse().ok()?;
        Some((v / 100.0).clamp(0.0, 1.0))
    } else {
        let v: f64 = t.parse().ok()?;
        Some(v.clamp(0.0, 1.0))
    }
}

fn hue_to_rgb(p: f64, q: f64, mut t: f64) -> f64 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

fn hsl_to_rgb(h_deg: f64, s_pct: f64, l_pct: f64) -> [u8; 3] {
    let h = ((h_deg % 360.0) + 360.0) % 360.0 / 360.0;
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    if s == 0.0 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let r = (hue_to_rgb(p, q, h + 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (hue_to_rgb(p, q, h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue_to_rgb(p, q, h - 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

fn parse_angle_deg(tok: &str) -> Option<f64> {
    let t = tok.trim().to_ascii_lowercase();
    if let Some(v) = t.strip_suffix("deg") {
        v.trim().parse().ok()
    } else if let Some(v) = t.strip_suffix("rad") {
        v.trim().parse::<f64>().ok().map(|r| r.to_degrees())
    } else if let Some(v) = t.strip_suffix("turn") {
        v.trim().parse::<f64>().ok().map(|u| u * 360.0)
    } else if let Some(v) = t.strip_suffix("grad") {
        v.trim().parse::<f64>().ok().map(|g| g * 0.9)
    } else {
        t.parse().ok()
    }
}

/// Parses `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb(...)`, `rgba(...)`,
/// `hsl(...)`, `hsla(...)`, and standard CSS named colors into sRGB `[r, g, b]`.
pub fn parse_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || matches!(s.as_str(), "transparent" | "inherit" | "initial" | "unset" | "none" | "currentcolor") {
        return None;
    }
    if let Some(rgb) = named_color(&s) {
        return Some(rgb);
    }
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        return match hex.len() {
            3 | 4 => {
                let bytes = hex.as_bytes();
                let nibble = |b: u8| -> Option<u8> {
                    let v = (b as char).to_digit(16)? as u8;
                    Some(v * 16 + v)
                };
                if hex.len() == 4 && nibble(bytes[3])? == 0 {
                    return None;
                }
                Some([nibble(bytes[0])?, nibble(bytes[1])?, nibble(bytes[2])?])
            }
            6 | 8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                if hex.len() == 8 {
                    let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                    if a == 0 {
                        return None;
                    }
                }
                Some([r, g, b])
            }
            _ => None,
        };
    }

    if let Some(inner) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let (main_part, slash_alpha) = match inner.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (inner, None),
        };
        let parts: Vec<&str> = if main_part.contains(',') {
            main_part.split(',').map(str::trim).filter(|p| !p.is_empty()).collect()
        } else {
            main_part.split_whitespace().collect()
        };
        if parts.len() < 3 {
            return None;
        }
        if let Some(a_tok) = slash_alpha.or_else(|| parts.get(3).copied()) {
            if parse_alpha_component(a_tok)? <= 0.0 {
                return None;
            }
        }
        return Some([
            parse_rgb_component(parts[0])?,
            parse_rgb_component(parts[1])?,
            parse_rgb_component(parts[2])?,
        ]);
    }

    if let Some(inner) = s
        .strip_prefix("hsla(")
        .or_else(|| s.strip_prefix("hsl("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let (main_part, slash_alpha) = match inner.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (inner, None),
        };
        let parts: Vec<&str> = if main_part.contains(',') {
            main_part.split(',').map(str::trim).filter(|p| !p.is_empty()).collect()
        } else {
            main_part.split_whitespace().collect()
        };
        if parts.len() < 3 {
            return None;
        }
        if let Some(a_tok) = slash_alpha.or_else(|| parts.get(3).copied()) {
            if parse_alpha_component(a_tok)? <= 0.0 {
                return None;
            }
        }
        let h = parse_angle_deg(parts[0])?;
        let sat: f64 = parts[1].trim_end_matches('%').trim().parse().ok()?;
        let light: f64 = parts[2].trim_end_matches('%').trim().parse().ok()?;
        return Some(hsl_to_rgb(h, sat, light));
    }

    None
}

/// The alpha of a colour that `parse_color` reads, 1.0 without one.
fn color_alpha(raw: &str) -> f64 {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        return match hex.len() {
            4 => u8::from_str_radix(&hex[3..4], 16).map_or(1.0, |a| a as f64 / 15.0),
            8 => u8::from_str_radix(&hex[6..8], 16).map_or(1.0, |a| a as f64 / 255.0),
            _ => 1.0,
        };
    }
    let Some(inner) = s.split_once('(').map(|(_, r)| r.trim_end_matches(')')) else { return 1.0 };
    let alpha = inner.split_once('/').map(|(_, a)| a).or_else(|| inner.split(',').nth(3));
    alpha.and_then(parse_alpha_component).unwrap_or(1.0).clamp(0.0, 1.0)
}

/// A translucent colour as it looks on `base`; an opaque one, or a base that is itself translucent, stays as it is.
fn over_base(color: String, base: Option<&String>) -> String {
    let a = color_alpha(&color);
    let (Some(c), Some(b)) = (parse_color(&color), base.filter(|b| color_alpha(b) >= 1.0).and_then(|b| parse_color(b))) else { return color };
    if a >= 1.0 {
        return color;
    }
    let mix = |i: usize| (c[i] as f64 * a + b[i] as f64 * (1.0 - a)).round() as u8;
    format!("#{:02X}{:02X}{:02X}", mix(0), mix(1), mix(2))
}

pub fn srgb_to_y_apca(rgb: [u8; 3]) -> f64 {
    let r_lin = (rgb[0] as f64 / 255.0).powf(2.4);
    let g_lin = (rgb[1] as f64 / 255.0).powf(2.4);
    let b_lin = (rgb[2] as f64 / 255.0).powf(2.4);
    0.2126729 * r_lin + 0.7151522 * g_lin + 0.072175 * b_lin
}

/// Exact W3C APCA 0.0.98G-4g perceptual Lightness Contrast (Lc).
/// Positive = dark text on light background; Negative = light text on dark background.
pub fn apca_contrast(fg: &str, bg: &str) -> f64 {
    let Some(fg_rgb) = parse_color(fg) else {
        return 0.0;
    };
    let Some(bg_rgb) = parse_color(bg) else {
        return 0.0;
    };

    let mut txt_y = srgb_to_y_apca(fg_rgb);
    let mut bg_y = srgb_to_y_apca(bg_rgb);

    let blk_thrs = 0.022;
    let blk_clmp = 1.414;
    if txt_y < blk_thrs {
        txt_y += (blk_thrs - txt_y).powf(blk_clmp);
    }
    if bg_y < blk_thrs {
        bg_y += (blk_thrs - bg_y).powf(blk_clmp);
    }

    if (bg_y - txt_y).abs() < 0.0005 {
        return 0.0;
    }

    let norm_bg = 0.56;
    let norm_txt = 0.57;
    let rev_txt = 0.62;
    let rev_bg = 0.65;
    let scale_bow = 1.14;
    let scale_wob = 1.14;
    let lo_bow_offset = 0.027;
    let lo_wob_offset = 0.027;
    let lo_clip = 0.1;

    let lc = if bg_y > txt_y {
        let sapc = (bg_y.powf(norm_bg) - txt_y.powf(norm_txt)) * scale_bow;
        if sapc < lo_clip {
            return 0.0;
        }
        (sapc - lo_bow_offset) * 100.0
    } else {
        let sapc = (bg_y.powf(rev_bg) - txt_y.powf(rev_txt)) * scale_wob;
        if sapc > -lo_clip {
            return 0.0;
        }
        (sapc + lo_wob_offset) * 100.0
    };
    (lc * 100.0).round() / 100.0
}

/// Strips `/* ... */` CSS comments while preserving line count so line numbers stay accurate.
fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
        } else {
            let ch = css[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[derive(Clone, Debug)]
struct CssRule {
    selector: String,
    body: String,
    line: usize,
    in_media: bool,
}

fn line_at_offset(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].bytes().filter(|&b| b == b'\n').count() + 1
}

/// Extracts leaf CSS rules (including rules nested inside `@media` / `@supports`), ignoring `@keyframes`.
fn parse_css_rules(raw_css: &str) -> Vec<CssRule> {
    let css = strip_css_comments(raw_css);
    let mut rules = Vec::new();
    parse_css_scope(&css, 0, false, &mut rules);
    rules
}

fn parse_css_scope(src: &str, base_offset: usize, in_media: bool, out: &mut Vec<CssRule>) {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut seg_start = 0;
    while i < bytes.len() {
        match bytes[i] {
            b';' => {
                // Skip top-level at-statements like `@import ...;`
                if src[seg_start..i].trim_start().starts_with('@') {
                    seg_start = i + 1;
                }
                i += 1;
            }
            b'{' => {
                let header = src[seg_start..i].trim().to_string();
                let body_start = i + 1;
                let mut depth = 1usize;
                let mut j = body_start;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'{' {
                        depth += 1;
                    } else if bytes[j] == b'}' {
                        depth -= 1;
                    }
                    j += 1;
                }
                let body_end = if depth == 0 { j - 1 } else { j };
                let body = &src[body_start..body_end];
                let line = line_at_offset(src, seg_start);
                let _ = base_offset;
                let header_low = header.to_ascii_lowercase();
                if header_low.starts_with("@keyframes") || header_low.starts_with("@-webkit-keyframes") {
                    // Handled separately by motion scanner.
                } else if header_low.starts_with('@') {
                    parse_css_scope(body, base_offset + body_start, true, out);
                } else if body.contains('{') {
                    parse_css_scope(body, base_offset + body_start, in_media, out);
                } else if !header.is_empty() {
                    out.push(CssRule {
                        selector: header,
                        body: body.to_string(),
                        line,
                        in_media,
                    });
                }
                i = j;
                seg_start = j;
            }
            _ => i += 1,
        }
    }
}

/// Extracts `--token: value;` custom properties from CSS text (`:root`/`html`/`*` prioritized as defaults).
pub fn extract_css_variables(css: &str) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    let mut root_vars = HashMap::new();
    for rule in parse_css_rules(css) {
        let is_root = rule
            .selector
            .split(',')
            .any(|s| matches!(s.trim().to_ascii_lowercase().as_str(), ":root" | "html" | "*"));
        for decl in rule.body.split(';') {
            let Some((k, v)) = decl.split_once(':') else {
                continue;
            };
            let key = k.trim();
            if key.starts_with("--") && key.len() > 2 {
                let val = v.trim().trim_end_matches("!important").trim().to_string();
                if !val.is_empty() {
                    if is_root {
                        root_vars.insert(key.to_string(), val.clone());
                    }
                    vars.entry(key.to_string()).or_insert(val);
                }
            }
        }
    }
    for (k, v) in root_vars {
        vars.insert(k, v);
    }
    vars
}

/// Resolves `var(--token)` and `var(--token, fallback)` references with cycle detection.
pub fn resolve_css_var(value: &str, vars: &HashMap<String, String>) -> String {
    let mut visited = HashSet::new();
    resolve_css_var_inner(value.trim(), vars, &mut visited, 0)
}

fn resolve_css_var_inner(
    value: &str,
    vars: &HashMap<String, String>,
    visited: &mut HashSet<String>,
    depth: usize,
) -> String {
    if depth >= MAX_VAR_DEPTH || !value.contains("var(") {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find("var(") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 4..];
        let mut paren_depth = 1usize;
        let mut end_idx = None;
        for (idx, ch) in after.char_indices() {
            match ch {
                '(' => paren_depth += 1,
                ')' => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        end_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end_idx else {
            out.push_str(&rest[pos..]);
            return out;
        };
        let inner = after[..end].trim();
        let (name, fallback) = match split_top_level_comma(inner) {
            Some((n, f)) => (n.trim(), Some(f.trim())),
            None => (inner, None),
        };
        let resolved = if !visited.contains(name) {
            if let Some(raw_val) = vars.get(name) {
                visited.insert(name.to_string());
                let r = resolve_css_var_inner(raw_val, vars, visited, depth + 1);
                visited.remove(name);
                Some(r)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(val) = resolved {
            out.push_str(&val);
        } else if let Some(fb) = fallback {
            out.push_str(&resolve_css_var_inner(fb, vars, visited, depth + 1));
        } else {
            out.push_str(&rest[pos..pos + 4 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return Some((&s[..idx], &s[idx + 1..])),
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 6-Axis Deterministic Design Audit
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Blocker,
    Warn,
    Info,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ColorCheckBox {
    pub id: String,
    #[serde(default = "default_body_role")]
    pub role: String,
    pub fg_hex: String,
    pub bg_hex: String,
    #[serde(default = "default_font_size")]
    pub font_size_px: f64,
    #[serde(default)]
    pub line: usize,
}

fn default_body_role() -> String {
    "body".to_string()
}

fn default_font_size() -> f64 {
    14.0
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MotionInput {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub properties: Vec<String>,
    #[serde(default)]
    pub easing: String,
    #[serde(default)]
    pub infinite: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignAuditInput {
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub css: String,
    #[serde(default)]
    pub js: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub companion_css: String,
    #[serde(default = "default_apca_floor")]
    pub apca_floor: f64,
    #[serde(default)]
    pub allow_external_cdn: bool,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub fg_hex: Option<String>,
    #[serde(default)]
    pub bg_hex: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub font_size_px: Option<f64>,
    #[serde(default)]
    pub boxes: Vec<ColorCheckBox>,
    #[serde(default)]
    pub motions: Vec<MotionInput>,
}

fn default_apca_floor() -> f64 {
    60.0
}

impl Default for DesignAuditInput {
    fn default() -> Self {
        Self {
            html: String::new(),
            css: String::new(),
            js: String::new(),
            file: String::new(),
            companion_css: String::new(),
            apca_floor: 60.0,
            allow_external_cdn: false,
            strict: false,
            fg_hex: None,
            bg_hex: None,
            role: None,
            font_size_px: None,
            boxes: Vec::new(),
            motions: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditOptions {
    #[serde(default = "default_apca_floor")]
    pub apca_floor: f64,
    #[serde(default)]
    pub allow_external_cdn: bool,
    #[serde(default)]
    pub strict: bool,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            apca_floor: 60.0,
            allow_external_cdn: false,
            strict: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DesignFinding {
    pub rule_id: String,
    pub axis: String,
    pub severity: Severity,
    pub file: String,
    pub line: usize,
    pub message: String,
    pub fix_hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApcaPairReport {
    pub id: String,
    pub role: String,
    pub fg: String,
    pub bg: String,
    pub lc: f64,
    pub abs_lc: f64,
    pub required_lc: f64,
    pub passed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApcaAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub floor: f64,
    pub min_abs_lc: f64,
    pub pairs: Vec<ApcaPairReport>,
    pub fails: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TypographyAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub heading_body_ratio: Option<f64>,
    pub body_line_height: Option<f64>,
    pub off_grid_values: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LayoutAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub has_viewport: Option<bool>,
    pub has_border_box: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MotionAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub has_motion: bool,
    pub has_reduced_motion_guard: bool,
    pub gpu_composited_only: bool,
    pub non_composited_props: Vec<String>,
    pub curve_issues: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AntiSlopAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub flags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CspA11yAxisSummary {
    pub passed: bool,
    pub score: u32,
    pub violations: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuditAxes {
    pub apca: ApcaAxisSummary,
    pub typography: TypographyAxisSummary,
    pub layout: LayoutAxisSummary,
    pub motion: MotionAxisSummary,
    pub anti_slop: AntiSlopAxisSummary,
    pub csp_a11y: CspA11yAxisSummary,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DesignAuditReport {
    pub passed: bool,
    pub score: u32,
    pub grade: String,
    pub blockers: usize,
    pub warnings: usize,
    pub infos: usize,
    pub files_audited: Vec<String>,
    pub axes: AuditAxes,
    pub findings: Vec<DesignFinding>,
}

impl DesignAuditReport {
    pub fn format_text(&self) -> String {
        let mut out = format!(
            "Design Gate: {} · score {}/100 (grade {}) · {} blocker(s), {} warning(s)\n",
            if self.passed { "PASSED" } else { "FAILED" },
            self.score,
            self.grade,
            self.blockers,
            self.warnings
        );
        out.push_str(&format!(
            "Axes: apca={} typo={} layout={} motion={} anti-slop={} csp-a11y={}\n",
            self.axes.apca.score,
            self.axes.typography.score,
            self.axes.layout.score,
            self.axes.motion.score,
            self.axes.anti_slop.score,
            self.axes.csp_a11y.score,
        ));
        for f in &self.findings {
            let sev = match f.severity {
                Severity::Blocker => "BLOCKER",
                Severity::Warn => "WARN",
                Severity::Info => "INFO",
            };
            let loc = if f.line > 0 {
                format!("{}:{}", f.file, f.line)
            } else if !f.file.is_empty() {
                f.file.clone()
            } else {
                "-".to_string()
            };
            out.push_str(&format!(
                "  [{}] ({}/{}) {}: {} -> fix: {}\n",
                sev, f.axis, f.rule_id, loc, f.message, f.fix_hint
            ));
        }
        out
    }
}

fn clamp_score(v: f64) -> u32 {
    v.round().clamp(0.0, 100.0) as u32
}

fn grade_for(score: u32) -> &'static str {
    if score >= 90 {
        "A"
    } else if score >= 78 {
        "B"
    } else if score >= 65 {
        "C"
    } else if score >= 50 {
        "D"
    } else {
        "F"
    }
}

fn parse_decl_map(body: &str) -> Vec<(String, String)> {
    let mut decls = Vec::new();
    for part in body.split(';') {
        if let Some((k, v)) = part.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_end_matches("!important").trim().to_string();
            if !key.is_empty() && !val.is_empty() {
                decls.push((key, val));
            }
        }
    }
    decls
}

fn parse_font_size_px(val: &str) -> Option<f64> {
    let s = val.trim().to_ascii_lowercase();
    // The upper bound of a clamp() is the size on a desktop.
    if let Some(max) = s.strip_prefix("clamp(").and_then(|r| r.strip_suffix(')')).and_then(|r| r.rsplit(',').next()) {
        return parse_font_size_px(max);
    }
    if let Some(px) = s.strip_suffix("px") {
        px.trim().parse().ok()
    } else if let Some(rem) = s.strip_suffix("rem").or_else(|| s.strip_suffix("em")) {
        rem.trim().parse::<f64>().ok().map(|r| r * 16.0)
    } else {
        None
    }
}

fn role_for_selector(selector: &str) -> &'static str {
    let low = selector.to_ascii_lowercase();
    if low.contains(".btn")
        || low.contains("button")
        || low.contains(".cta")
        || low.contains(".tab")
        || low.contains("[type=\"submit\"]")
        || low.contains("[type='submit']")
    {
        "cta"
    } else if low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|tok| matches!(tok, "h1" | "h2" | "h3" | "hero-title" | "display"))
    {
        "heading"
    } else {
        "body"
    }
}

fn extract_solid_bg_color(raw: &str, vars: &HashMap<String, String>) -> Option<String> {
    let resolved = resolve_css_var(raw, vars);
    let low = resolved.trim().to_ascii_lowercase();
    if low.contains("gradient(") || low.contains("url(") {
        return None;
    }
    if parse_color(&resolved).is_some() {
        return Some(resolved.trim().to_string());
    }
    // `background: #0e0e11 no-repeat`
    for tok in resolved.split_whitespace() {
        if parse_color(tok).is_some() {
            return Some(tok.to_string());
        }
    }
    None
}

fn extract_style_tag_css(html: &str) -> String {
    static STYLE_RE: OnceLock<Regex> = OnceLock::new();
    let re = STYLE_RE.get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>(.*?)</style>").unwrap());
    let mut out = String::new();
    for cap in re.captures_iter(html) {
        if let Some(m) = cap.get(1) {
            out.push_str(m.as_str());
            out.push('\n');
        }
    }
    out
}

fn extract_script_tag_js(html: &str) -> String {
    static SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCRIPT_RE.get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>(.*?)</script>").unwrap());
    let mut out = String::new();
    for cap in re.captures_iter(html) {
        if let Some(m) = cap.get(1) {
            out.push_str(m.as_str());
            out.push('\n');
        }
    }
    out
}

fn extract_css_color_pairs(
    css: &str,
    global_vars: &HashMap<String, String>,
) -> Vec<ColorCheckBox> {
    let mut pairs = Vec::new();
    let rules = parse_css_rules(css);

    // Find global root/html/body background as fallback for `body { color: ... }`
    let mut root_bg: Option<String> = None;
    for rule in &rules {
        let is_root_bg = rule.selector.split(',').any(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                ":root" | "html" | "body"
            )
        });
        if is_root_bg {
            for (k, v) in parse_decl_map(&rule.body) {
                if k == "background" || k == "background-color" {
                    if let Some(c) = extract_solid_bg_color(&v, global_vars) {
                        root_bg = Some(c);
                    }
                }
            }
        }
    }

    for rule in rules {
        let mut local_vars = global_vars.clone();
        let decls = parse_decl_map(&rule.body);
        for (k, v) in &decls {
            if k.starts_with("--") {
                local_vars.insert(k.clone(), v.clone());
            }
        }
        let mut fg = None;
        let mut bg = None;
        let mut fs_px = None;
        for (k, v) in &decls {
            match k.as_str() {
                "color" => {
                    let res = resolve_css_var(v, &local_vars);
                    if parse_color(&res).is_some() {
                        fg = Some(res);
                    }
                }
                "background" | "background-color" => {
                    if let Some(c) = extract_solid_bg_color(v, &local_vars) {
                        bg = Some(c);
                    }
                }
                "font-size" => {
                    let res = resolve_css_var(v, &local_vars);
                    if let Some(px) = parse_font_size_px(&res) {
                        fs_px = Some(px);
                    }
                }
                _ => {}
            }
        }
        let is_body = rule
            .selector
            .split(',')
            .any(|s| s.trim().eq_ignore_ascii_case("body"));
        if bg.is_none() && is_body {
            bg = root_bg.clone();
        }
        // A translucent fill is seen on the page behind it, not as the full colour.
        let bg = bg.map(|b| over_base(b, root_bg.as_ref()));
        if let (Some(fg_hex), Some(bg_hex)) = (fg, bg) {
            let role = role_for_selector(&rule.selector);
            let default_fs = if role == "heading" { 24.0 } else { 14.0 };
            pairs.push(ColorCheckBox {
                id: rule.selector.chars().take(48).collect(),
                role: role.to_string(),
                fg_hex,
                bg_hex,
                font_size_px: fs_px.unwrap_or(default_fs),
                line: rule.line,
            });
        }
    }
    pairs
}

fn extract_inline_style_pairs(
    html: &str,
    global_vars: &HashMap<String, String>,
) -> Vec<ColorCheckBox> {
    static INLINE_RE: OnceLock<Regex> = OnceLock::new();
    let re = INLINE_RE.get_or_init(|| {
        Regex::new(r#"(?is)<([a-z0-9-]+)[^>]*\bstyle\s*=\s*(?:"([^"]*)"|'([^']*)')[^>]*>"#).unwrap()
    });
    let mut pairs = Vec::new();
    for cap in re.captures_iter(html) {
        let tag = cap.get(1).map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_default();
        let style = cap
            .get(2)
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        let line = cap.get(0).map(|m| line_at_offset(html, m.start())).unwrap_or(0);
        let decls = parse_decl_map(style);
        let mut fg = None;
        let mut bg = None;
        let mut fs_px = None;
        for (k, v) in &decls {
            match k.as_str() {
                "color" => {
                    let res = resolve_css_var(v, global_vars);
                    if parse_color(&res).is_some() {
                        fg = Some(res);
                    }
                }
                "background" | "background-color" => {
                    if let Some(c) = extract_solid_bg_color(v, global_vars) {
                        bg = Some(c);
                    }
                }
                "font-size" => {
                    if let Some(px) = parse_font_size_px(&resolve_css_var(v, global_vars)) {
                        fs_px = Some(px);
                    }
                }
                _ => {}
            }
        }
        if let (Some(fg_hex), Some(bg_hex)) = (fg, bg) {
            let role = if matches!(tag.as_str(), "button" | "a") {
                "cta"
            } else if matches!(tag.as_str(), "h1" | "h2" | "h3") {
                "heading"
            } else {
                "body"
            };
            let default_fs = if role == "heading" { 24.0 } else { 14.0 };
            pairs.push(ColorCheckBox {
                id: format!("inline:<{}>", tag),
                role: role.to_string(),
                fg_hex,
                bg_hex,
                font_size_px: fs_px.unwrap_or(default_fs),
                line,
            });
        }
    }
    pairs
}

fn suggest_contrast_fix(bg_hex: &str, role: &str) -> String {
    let bg_y = parse_color(bg_hex).map(srgb_to_y_apca).unwrap_or(0.0);
    if bg_y < 0.25 {
        if role == "cta" {
            "Use crisp light text such as #FFFFFF or #F4F2EE on dark surfaces (|Lc| >= 60).".to_string()
        } else {
            "Lighten foreground text toward #F4F2EE / #EEF3F8 or deepen background for |Lc| >= 75.".to_string()
        }
    } else {
        "Darken foreground text toward #181715 / #121316 or lighten background surface.".to_string()
    }
}

fn check_motion_axis(
    css: &str,
    motions: &[MotionInput],
    file: &str,
    findings: &mut Vec<DesignFinding>,
) -> MotionAxisSummary {
    static TR_RE: OnceLock<Regex> = OnceLock::new();
    static KF_RE: OnceLock<Regex> = OnceLock::new();
    static ANIM_RE: OnceLock<Regex> = OnceLock::new();
    static RM_RE: OnceLock<Regex> = OnceLock::new();
    static HAS_ANIM_PROP_RE: OnceLock<Regex> = OnceLock::new();

    let tr_re = TR_RE.get_or_init(|| Regex::new(r"(?i)transition(?:-property)?\s*:\s*([^;}{]+)").unwrap());
    let kf_re = KF_RE.get_or_init(|| Regex::new(r"(?is)@keyframes\s+[\w-]+\s*\{((?:[^{}]|\{[^{}]*\})*)\}").unwrap());
    let anim_re = ANIM_RE.get_or_init(|| Regex::new(r"(?i)\banimation(?:-timing-function)?\s*:\s*([^;}{]+)").unwrap());
    let rm_re = RM_RE.get_or_init(|| Regex::new(r"(?i)@media\s*\([^)]*prefers-reduced-motion").unwrap());
    let has_anim_re = HAS_ANIM_PROP_RE.get_or_init(|| Regex::new(r"(?i)\b(?:transition(?:-property)?|animation(?:-name)?)\s*:").unwrap());

    let clean_css = strip_css_comments(css);
    let mut non_composited = Vec::<String>::new();
    let mut add_non_comp = |p: &str| {
        if !non_composited.iter().any(|x| x == p) {
            non_composited.push(p.to_string());
        }
    };
    let mut curve_issues = Vec::<String>::new();

    for cap in tr_re.captures_iter(&clean_css) {
        let raw_val = cap[1].trim().to_ascii_lowercase();
        let line = cap.get(0).map(|m| line_at_offset(&clean_css, m.start())).unwrap_or(0);
        for &prop in LAYOUT_THRASH_PROPS {
            if has_word(&raw_val, prop) {
                add_non_comp(prop);
            }
        }
        if has_word(&raw_val, "linear") {
            let msg = "CSS transition uses robotic 'linear' timing".to_string();
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_LINEAR_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line,
                message: msg,
                fix_hint: "Replace 'linear' with cubic-bezier(0.22, 1, 0.36, 1) or ease-out.".into(),
            });
        }
        if has_ease_in_only(&raw_val) {
            let msg = "CSS transition uses sluggish 'ease-in' timing".to_string();
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_EASE_IN_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line,
                message: msg,
                fix_hint: "Use cubic-bezier(0.22, 1, 0.36, 1) or ease-out for responsive UI entry.".into(),
            });
        }
    }

    for cap in kf_re.captures_iter(&clean_css) {
        let kf_body = cap[1].to_ascii_lowercase();
        for &prop in LAYOUT_THRASH_PROPS {
            if prop == "all" {
                continue;
            }
            if kf_body_declares(&kf_body, prop) {
                add_non_comp(prop);
            }
        }
    }

    for cap in anim_re.captures_iter(&clean_css) {
        let val = cap[1].to_ascii_lowercase();
        let line = cap.get(0).map(|m| line_at_offset(&clean_css, m.start())).unwrap_or(0);
        if has_word(&val, "linear") && !has_word(&val, "infinite") {
            let msg = "CSS animation uses robotic 'linear' timing".to_string();
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_LINEAR_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line,
                message: msg,
                fix_hint: "Use cubic-bezier(0.22, 1, 0.36, 1) for non-infinite UI animations.".into(),
            });
        }
        if has_ease_in_only(&val) {
            let msg = "CSS animation uses sluggish 'ease-in' timing".to_string();
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_EASE_IN_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line,
                message: msg,
                fix_hint: "Replace 'ease-in' with ease-out or cubic-bezier(0.22, 1, 0.36, 1).".into(),
            });
        }
    }

    for m in motions {
        for p in &m.properties {
            let low = p.trim().to_ascii_lowercase();
            if LAYOUT_THRASH_PROPS.contains(&low.as_str()) {
                add_non_comp(&low);
            }
        }
        let easing = m.easing.trim().to_ascii_lowercase();
        let label = if m.name.is_empty() { "unnamed" } else { m.name.as_str() };
        if easing == "linear" && !m.infinite {
            let msg = format!("Motion '{}' uses robotic 'linear' easing", label);
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_LINEAR_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line: 0,
                message: msg,
                fix_hint: "Use an expressive out-curve such as cubic-bezier(0.22, 1, 0.36, 1).".into(),
            });
        } else if easing == "ease-in" {
            let msg = format!("Motion '{}' uses sluggish 'ease-in' easing", label);
            curve_issues.push(msg.clone());
            findings.push(DesignFinding {
                rule_id: "MOTION_EASE_IN_CURVE".into(),
                axis: "motion".into(),
                severity: Severity::Warn,
                file: file.into(),
                line: 0,
                message: msg,
                fix_hint: "Use ease-out or cubic-bezier(0.22, 1, 0.36, 1).".into(),
            });
        }
    }

    if !non_composited.is_empty() {
        findings.push(DesignFinding {
            rule_id: "MOTION_NON_COMPOSITED".into(),
            axis: "motion".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: format!(
                "Non-composited animation properties ({}); animate transform/opacity only.",
                non_composited.join(", ")
            ),
            fix_hint: "Animate GPU-composited `transform` and `opacity` instead of layout properties.".into(),
        });
    }

    let has_motion = !motions.is_empty() || kf_re.is_match(&clean_css) || has_anim_re.is_match(&clean_css);
    let has_reduced_motion_guard = rm_re.is_match(&clean_css);
    if has_motion && !has_reduced_motion_guard {
        findings.push(DesignFinding {
            rule_id: "MOTION_NO_REDUCED_MOTION".into(),
            axis: "motion".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: "Missing @media (prefers-reduced-motion: reduce) guard for animated CSS/motion.".into(),
            fix_hint: "Add `@media (prefers-reduced-motion: reduce) { *, *::before, *::after { animation-duration: 0.01ms !important; transition-duration: 0.01ms !important; } }`.".into(),
        });
    }

    let mut score = 100.0;
    if !non_composited.is_empty() {
        score -= (non_composited.len() as f64 * 25.0).min(50.0);
    }
    if !curve_issues.is_empty() {
        score -= (curve_issues.len() as f64 * 15.0).min(30.0);
    }
    if has_motion && !has_reduced_motion_guard {
        score -= 20.0;
    }

    let gpu_composited_only = non_composited.is_empty();
    let reduced_motion_ok = !has_motion || has_reduced_motion_guard;
    MotionAxisSummary {
        passed: gpu_composited_only && reduced_motion_ok && curve_issues.is_empty(),
        score: clamp_score(score),
        has_motion,
        has_reduced_motion_guard,
        gpu_composited_only,
        non_composited_props: non_composited,
        curve_issues,
    }
}

fn has_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wbytes = word.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident(bytes[abs - 1]);
        let right = abs + wbytes.len();
        let right_ok = right >= bytes.len() || !is_ident(bytes[right]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn has_ease_in_only(val: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = val[start..].find("ease-in") {
        let abs = start + pos;
        let after = &val[abs + "ease-in".len()..];
        let left_ok = abs == 0
            || !val.as_bytes()[abs - 1].is_ascii_alphanumeric()
                && val.as_bytes()[abs - 1] != b'-';
        let right_ok = !after.starts_with("-out")
            && after
                .as_bytes()
                .first()
                .map(|b| !b.is_ascii_alphanumeric() && *b != b'-')
                .unwrap_or(true);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn kf_body_declares(kf_body: &str, prop: &str) -> bool {
    for part in kf_body.split([';', '{', '}']) {
        if let Some((lhs, _)) = part.split_once(':') {
            if lhs.trim() == prop {
                return true;
            }
        }
    }
    false
}

fn check_typography_axis(
    css: &str,
    vars: &HashMap<String, String>,
    file: &str,
    findings: &mut Vec<DesignFinding>,
) -> TypographyAxisSummary {
    let rules = parse_css_rules(css);
    let mut body_fs: Option<f64> = None;
    let mut heading_fs: Option<f64> = None;
    let mut body_lh: Option<f64> = None;
    let mut off_grid = Vec::<String>::new();
    let mut warn_count = 0usize;

    for rule in &rules {
        let sels: Vec<String> = rule
            .selector
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        let is_body = sels.iter().any(|s| matches!(s.as_str(), "body" | ":root" | "html" | "p"));
        let is_h1 = sels.iter().any(|s| {
            s == "h1"
                || s.ends_with(" h1")
                || s.contains(".hero-title")
                || s.contains(".display")
        });
        let is_prose = sels
            .iter()
            .any(|s| matches!(s.as_str(), "p" | "article" | ".prose" | ".article" | "main p"));

        let decls = parse_decl_map(&rule.body);
        let mut rule_fs = None;
        let mut rule_lh_raw = None;

        for (k, v) in &decls {
            let resolved = resolve_css_var(v, vars);
            match k.as_str() {
                "font-size" => {
                    if let Some(px) = parse_font_size_px(&resolved) {
                        rule_fs = Some(px);
                        if is_body && body_fs.is_none() {
                            body_fs = Some(px);
                        }
                        if is_h1 {
                            heading_fs = Some(heading_fs.map_or(px, |cur| cur.max(px)));
                        }
                    }
                }
                "line-height" => {
                    rule_lh_raw = Some(resolved.clone());
                }
                "max-width" if is_prose => {
                    let low = resolved.trim().to_ascii_lowercase();
                    if let Some(ch) = low.strip_suffix("ch").and_then(|n| n.trim().parse::<f64>().ok()) {
                        if ch > 95.0 {
                            warn_count += 1;
                            findings.push(DesignFinding {
                                rule_id: "TYPO_MEASURE_WIDE".into(),
                                axis: "typography".into(),
                                severity: Severity::Warn,
                                file: file.into(),
                                line: rule.line,
                                message: format!("Prose max-width is {:.0}ch (> 95ch), hurting readability.", ch),
                                fix_hint: "Constrain prose blocks to 60ch-75ch (`max-width: 68ch`).".into(),
                            });
                        }
                    } else if let Some(px) = low.strip_suffix("px").and_then(|n| n.trim().parse::<f64>().ok()) {
                        if px > 1100.0 {
                            warn_count += 1;
                            findings.push(DesignFinding {
                                rule_id: "TYPO_MEASURE_WIDE".into(),
                                axis: "typography".into(),
                                severity: Severity::Warn,
                                file: file.into(),
                                line: rule.line,
                                message: format!("Prose max-width is {:.0}px (> 1100px), hurting readability.", px),
                                fix_hint: "Constrain prose line length to 60ch-75ch (`max-width: 68ch`).".into(),
                            });
                        }
                    }
                }
                "padding" | "padding-top" | "padding-right" | "padding-bottom" | "padding-left"
                | "margin" | "margin-top" | "margin-right" | "margin-bottom" | "margin-left"
                | "gap" | "row-gap" | "column-gap" => {
                    for tok in resolved.split_whitespace() {
                        if let Some(px_str) = tok.to_ascii_lowercase().strip_suffix("px") {
                            if let Ok(val) = px_str.parse::<f64>() {
                                let rounded = val.round();
                                if (val - rounded).abs() < 0.01 {
                                    let iv = rounded as i64;
                                    // Ignore 0, hairlines (1-2px), negative offsets, and 999/9999px (caught by anti-slop)
                                    if (3..500).contains(&iv) && iv % 4 != 0 {
                                        let entry = format!("{}: {}px", k, iv);
                                        if !off_grid.contains(&entry) {
                                            off_grid.push(entry);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if is_body && body_lh.is_none() {
            if let Some(lh_str) = rule_lh_raw {
                let low = lh_str.trim().to_ascii_lowercase();
                if let Ok(unitless) = low.parse::<f64>() {
                    body_lh = Some(unitless);
                } else if let (Some(lh_px), Some(fs)) = (parse_font_size_px(&low), rule_fs.or(body_fs)) {
                    if fs > 0.0 {
                        body_lh = Some((lh_px / fs * 100.0).round() / 100.0);
                    }
                }
            }
        }
    }

    let heading_body_ratio = match (heading_fs, body_fs) {
        (Some(h), Some(b)) if b > 0.0 => {
            let ratio = (h / b * 100.0).round() / 100.0;
            if ratio < 1.4 {
                warn_count += 1;
                findings.push(DesignFinding {
                    rule_id: "TYPO_SCALE_RATIO".into(),
                    axis: "typography".into(),
                    severity: Severity::Warn,
                    file: file.into(),
                    line: 0,
                    message: format!(
                        "Heading/body font-size ratio is {:.2}x ({}px / {}px < 1.4x).",
                        ratio, h, b
                    ),
                    fix_hint: "Increase display/h1 scale to at least 1.5x-2.4x body font-size for clear hierarchy.".into(),
                });
            }
            Some(ratio)
        }
        _ => None,
    };

    if let Some(lh) = body_lh {
        if !(1.35..=1.85).contains(&lh) {
            warn_count += 1;
            findings.push(DesignFinding {
                rule_id: "TYPO_LINE_HEIGHT".into(),
                axis: "typography".into(),
                severity: Severity::Warn,
                file: file.into(),
                line: 0,
                message: format!("Body line-height is {:.2} (expected 1.35..1.85).", lh),
                fix_hint: "Set body `line-height` between 1.45 and 1.65 for comfortable reading.".into(),
            });
        }
    }

    if !off_grid.is_empty() {
        warn_count += 1;
        findings.push(DesignFinding {
            rule_id: "SPACING_OFF_GRID".into(),
            axis: "typography".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: format!(
                "Off-grid spacing values outside 4/8px scale: {}",
                off_grid.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
            ),
            fix_hint: "Snap padding, margin, and gap spacing to multiples of 4px or 8px (8, 12, 16, 24, 32px).".into(),
        });
    }

    let score = clamp_score(100.0 - warn_count as f64 * 18.0);
    TypographyAxisSummary {
        passed: warn_count == 0,
        score,
        heading_body_ratio,
        body_line_height: body_lh,
        off_grid_values: off_grid,
    }
}

fn check_layout_axis(
    html: &str,
    css: &str,
    vars: &HashMap<String, String>,
    file: &str,
    findings: &mut Vec<DesignFinding>,
) -> LayoutAxisSummary {
    static VIEWPORT_RE: OnceLock<Regex> = OnceLock::new();
    static FULL_DOC_RE: OnceLock<Regex> = OnceLock::new();
    static BOX_SIZING_RE: OnceLock<Regex> = OnceLock::new();
    static OVERFLOW_X_RE: OnceLock<Regex> = OnceLock::new();

    let viewport_re = VIEWPORT_RE
        .get_or_init(|| Regex::new(r#"(?is)<meta\b[^>]*name\s*=\s*["']viewport["'][^>]*>"#).unwrap());
    let full_doc_re = FULL_DOC_RE.get_or_init(|| Regex::new(r"(?is)<!doctype\b|<html\b").unwrap());
    let box_sizing_re = BOX_SIZING_RE.get_or_init(|| Regex::new(r"(?i)box-sizing\s*:\s*border-box").unwrap());
    let overflow_x_re = OVERFLOW_X_RE.get_or_init(|| Regex::new(r"(?i)overflow-x\s*:\s*(?:hidden|clip)").unwrap());

    let mut blocker_count = 0usize;
    let mut warn_count = 0usize;

    let is_full_doc = full_doc_re.is_match(html);
    let has_viewport = if is_full_doc {
        let ok = viewport_re.is_match(html);
        if !ok {
            blocker_count += 1;
            findings.push(DesignFinding {
                rule_id: "LAYOUT_MISSING_VIEWPORT".into(),
                axis: "layout".into(),
                severity: Severity::Blocker,
                file: file.into(),
                line: 1,
                message: "Full HTML document is missing <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">.".into(),
                fix_hint: "Add `<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">` inside `<head>`.".into(),
            });
        }
        Some(ok)
    } else {
        None
    };

    let clean_css = strip_css_comments(css);
    let has_css_rules = !parse_css_rules(&clean_css).is_empty();
    let has_border_box = box_sizing_re.is_match(&clean_css) || box_sizing_re.is_match(html);
    if has_css_rules && !has_border_box {
        warn_count += 1;
        findings.push(DesignFinding {
            rule_id: "LAYOUT_MISSING_BORDER_BOX".into(),
            axis: "layout".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: "CSS lacks `box-sizing: border-box` reset, risking padding/border layout overflow.".into(),
            fix_hint: "Add `*, *::before, *::after { box-sizing: border-box; }` at the top of CSS.".into(),
        });
    }

    // 100vw overflow check
    let has_overflow_guard = overflow_x_re.is_match(&clean_css);
    for rule in parse_css_rules(&clean_css) {
        let decls = parse_decl_map(&rule.body);
        let has_max_w_100 = decls.iter().any(|(k, v)| {
            k == "max-width" && (v.contains("100%") || v.contains("clamp("))
        });
        for (k, v) in &decls {
            let resolved = resolve_css_var(v, vars);
            let low = resolved.to_ascii_lowercase();
            if low.contains("100vw") && !has_overflow_guard && !has_max_w_100 && !low.contains("clamp(") {
                warn_count += 1;
                findings.push(DesignFinding {
                    rule_id: "LAYOUT_100VW_OVERFLOW".into(),
                    axis: "layout".into(),
                    severity: Severity::Warn,
                    file: file.into(),
                    line: rule.line,
                    message: format!("Rule '{}' uses `100vw` without `overflow-x: hidden/clip` or `max-width: 100%`.", rule.selector),
                    fix_hint: "Use `width: 100%` or pair `100vw` with `max-width: 100%` / `overflow-x: clip`.".into(),
                });
            }
            if k == "width" && !rule.in_media && !has_max_w_100 && !low.contains("clamp(") {
                if let Some(px) = low.strip_suffix("px").and_then(|n| n.trim().parse::<f64>().ok()) {
                    if px >= 600.0 {
                        warn_count += 1;
                        findings.push(DesignFinding {
                            rule_id: "LAYOUT_RIGID_WIDTH".into(),
                            axis: "layout".into(),
                            severity: Severity::Warn,
                            file: file.into(),
                            line: rule.line,
                            message: format!("Rule '{}' sets rigid fixed `width: {:.0}px` without `max-width: 100%` or `@media`.", rule.selector, px),
                            fix_hint: "Replace fixed `width` with `max-width: ...; width: 100%;` or `clamp(...)`.".into(),
                        });
                    }
                }
            }
        }

        // Undersized interactive targets
        let is_interactive = role_for_selector(&rule.selector) == "cta"
            || rule
                .selector
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("a"));
        if is_interactive {
            for (k, v) in &decls {
                if k == "height" || k == "min-height" {
                    if let Some(px) = parse_font_size_px(&resolve_css_var(v, vars)) {
                        if px > 0.0 && px < 36.0 {
                            warn_count += 1;
                            findings.push(DesignFinding {
                                rule_id: "LAYOUT_SMALL_TARGET".into(),
                                axis: "layout".into(),
                                severity: Severity::Warn,
                                file: file.into(),
                                line: rule.line,
                                message: format!("Interactive target '{}' has {} {:.0}px (< 36px touch target).", rule.selector, k, px),
                                fix_hint: "Ensure buttons and interactive controls meet >= 36px-44px hit-target height.".into(),
                            });
                        }
                    }
                }
            }
        }
    }

    let score = clamp_score(100.0 - blocker_count as f64 * 35.0 - warn_count as f64 * 15.0);
    LayoutAxisSummary {
        passed: blocker_count == 0 && warn_count == 0,
        score,
        has_viewport,
        has_border_box,
    }
}

/// True for a grid that cannot fit a phone: a track of 160 px or more next to another one, or three to six equal
/// columns with a gap of 16 px or more. `auto-fit` and `auto-fill` wrap by themselves.
fn is_rigid_grid(columns: &str, gap_px: f64) -> bool {
    let v = columns.trim().to_ascii_lowercase();
    if ["auto-fit", "auto-fill", "subgrid", "none"].iter().any(|k| v.contains(k)) {
        return false;
    }
    if let Some(n) = v.strip_prefix("repeat(").and_then(|r| r.split(',').next()).and_then(|n| n.trim().parse::<u32>().ok()) {
        return (3..=6).contains(&n) && v.contains("fr") && gap_px >= 16.0;
    }
    let mut depth = 0i32;
    let tracks: Vec<&str> = v
        .split(|c: char| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            c.is_whitespace() && depth == 0
        })
        .filter(|t| !t.is_empty() && !t.starts_with('['))
        .collect();
    let wide = tracks.iter().any(|t| {
        let px = t.strip_suffix("rem").and_then(|n| n.parse::<f64>().ok()).map(|n| n * 16.0)
            .or_else(|| t.strip_suffix("px").and_then(|n| n.parse::<f64>().ok()));
        px.is_some_and(|p| p >= 160.0)
    });
    let equal = (3..=6).contains(&tracks.len()) && tracks.iter().all(|t| *t == "1fr") && gap_px >= 16.0;
    (tracks.len() >= 2 && wide) || equal
}

/// Deterministic checks for defects blind reviews found again and again: a multi-column page without a breakpoint, a
/// table of figures without tabular digits, a large inline SVG without a viewBox and cartoon drawings. Each rule needs
/// strong evidence and stays silent in doubt, because a false alarm costs a repair round.
fn blind_defects(html: &str, css: &str, js: &str, vars: &HashMap<String, String>, file: &str) -> Vec<DesignFinding> {
    static BREAKPOINT_RE: OnceLock<Regex> = OnceLock::new();
    static FIGURE_CELL_RE: OnceLock<Regex> = OnceLock::new();
    static SVG_RE: OnceLock<Regex> = OnceLock::new();
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();
    static FILL_RE: OnceLock<Regex> = OnceLock::new();
    static FILLED_PATH_RE: OnceLock<Regex> = OnceLock::new();
    let breakpoint_re = BREAKPOINT_RE.get_or_init(|| Regex::new(r"(?i)@media[^{]*(?:width|orientation)|@container").unwrap());
    let figure_re = FIGURE_CELL_RE.get_or_init(|| Regex::new(r"(?is)<td\b[^>]*>\s*(?:<[^>]+>\s*)*[€$£+\-−~]?\s*\d").unwrap());
    let svg_re = SVG_RE.get_or_init(|| Regex::new(r"(?is)<svg\b([^>]*)>(.*?)</svg>").unwrap());
    let size_re = SIZE_RE.get_or_init(|| Regex::new(r#"(?i)(?:^|\s)(?:width|height)\s*=\s*["']?(\d+(?:\.\d+)?)(?:px)?["'\s]"#).unwrap());
    let fill_re = FILL_RE.get_or_init(|| Regex::new(r#"(?i)\bfill\s*[:=]\s*["']?(#[0-9a-f]{3,8}|var\(--[\w-]+\))"#).unwrap());
    let path_re = FILLED_PATH_RE.get_or_init(|| Regex::new(r#"(?i)<path\b[^>]*\bfill\s*[:=]\s*["']?(?:#|var\(|url\()"#).unwrap());

    let mut out = Vec::new();
    let mut warn = |rule: &str, axis: &str, line: usize, message: String, fix: &str| {
        out.push(DesignFinding {
            rule_id: rule.into(),
            axis: axis.into(),
            severity: Severity::Warn,
            file: file.into(),
            line,
            message,
            fix_hint: fix.into(),
        });
    };
    let low = html.to_ascii_lowercase();
    let clean_css = strip_css_comments(css);
    let full_doc = low.contains("<!doctype") || low.contains("<html");

    if full_doc && !breakpoint_re.is_match(&clean_css) && !js.contains("matchMedia") {
        let rigid = parse_css_rules(&clean_css).into_iter().find(|rule| {
            let decls = parse_decl_map(&rule.body);
            let px = |key: &str| decls.iter().filter(|(k, _)| k.as_str() == key).filter_map(|(_, v)| parse_font_size_px(&resolve_css_var(v, vars))).fold(0.0, f64::max);
            let gap = px("gap").max(px("column-gap"));
            decls.iter().any(|(k, v)| k.as_str() == "grid-template-columns" && is_rigid_grid(&resolve_css_var(v, vars), gap))
        });
        if let Some(rule) = rigid {
            warn("LAYOUT_NO_BREAKPOINT", "layout", rule.line,
                 format!("Multi-column rule '{}' has no width breakpoint anywhere in the page, so a 390 px phone gets squeezed columns.", rule.selector),
                 "Add `@media (max-width: 720px)` that sets the grid to one full-width column.");
        }
    }

    // A monospace stack has digits of one width by nature.
    if low.contains("<table") && figure_re.find_iter(html).count() >= 4 {
        let style = format!("{}\n{}", clean_css, low).to_ascii_lowercase();
        if !["tabular-nums", "\"tnum\"", "'tnum'", "monospace"].iter().any(|k| style.contains(k)) {
            warn("TYPO_NO_TABULAR_NUMS", "typography", 0,
                 "A table of figures has no `tabular-nums`, so the digits do not line up in the column.".into(),
                 "Set `font-variant-numeric: tabular-nums` on the table and on key figures.");
        }
    }

    let sets_viewbox = js.to_ascii_lowercase().contains("viewbox");
    for m in svg_re.captures_iter(html) {
        let (attrs, inner) = (&m[1], &m[2]);
        let line = line_at_offset(html, m.get(0).map(|x| x.start()).unwrap_or(0));
        let has_viewbox = attrs.to_ascii_lowercase().contains("viewbox");
        let padded = format!("{} ", attrs);
        let largest = size_re.captures_iter(&padded).filter_map(|c| c[1].parse::<f64>().ok()).fold(0.0, f64::max);
        if !has_viewbox && !sets_viewbox && largest >= 200.0 {
            warn("LAYOUT_SVG_NO_VIEWBOX", "layout", line,
                 format!("Inline SVG of {:.0} px has no `viewBox`, so it is cut off instead of scaled on a phone.", largest),
                 "Add a `viewBox` and size the SVG with `width: 100%; height: auto`.");
        }
        // A chart has labels, lines or a polyline; an icon is small. A cartoon is many filled shapes in many colours.
        let inner_low = inner.to_ascii_lowercase();
        let chart = ["<text", "<polyline", "<line", "<symbol", "<foreignobject"].iter().any(|k| inner_low.contains(k));
        let fills: std::collections::HashSet<String> = fill_re.captures_iter(inner).map(|c| c[1].to_ascii_lowercase()).collect();
        let round = inner_low.matches("<ellipse").count() + inner_low.matches("<circle").count();
        if !chart && fills.len() >= 4 && round >= 2 && path_re.find_iter(inner).count() >= 3 {
            warn("SLOP_CLIPART_SVG", "anti-slop", line,
                 format!("Inline SVG looks like a clip-art drawing: {} fill colours on filled paths and {} round shapes.", fills.len(), round),
                 "Replace the drawing by typography, 1px hairlines, a tonal field or an abstract geometric accent.");
        }
    }
    out
}

fn check_anti_slop_axis(
    html: &str,
    css: &str,
    js: &str,
    file: &str,
    findings: &mut Vec<DesignFinding>,
) -> AntiSlopAxisSummary {
    static PILL_RE: OnceLock<Regex> = OnceLock::new();
    static TRANS_ALL_RE: OnceLock<Regex> = OnceLock::new();
    static PURPLE_RE: OnceLock<Regex> = OnceLock::new();
    static CYAN_RE: OnceLock<Regex> = OnceLock::new();
    static GRADIENT_RE: OnceLock<Regex> = OnceLock::new();
    static FULL_DOC_RE: OnceLock<Regex> = OnceLock::new();
    static MAIN_RE: OnceLock<Regex> = OnceLock::new();
    static H1_RE: OnceLock<Regex> = OnceLock::new();

    let pill_re = PILL_RE.get_or_init(|| Regex::new(r"(?i)border-radius\s*:\s*9{3,4}px").unwrap());
    let trans_all_re = TRANS_ALL_RE.get_or_init(|| Regex::new(r"(?i)transition\s*:\s*all\b").unwrap());
    let purple_re = PURPLE_RE.get_or_init(|| {
        Regex::new(r"(?i)(#8b5cf6|#a855f7|#9333ea|139,\s*92,\s*246|168,\s*85,\s*247)").unwrap()
    });
    let cyan_re = CYAN_RE.get_or_init(|| {
        Regex::new(r"(?i)(#06b6d4|#22d3ee|#00f5d4|6,\s*182,\s*212|34,\s*211,\s*238)").unwrap()
    });
    let gradient_re = GRADIENT_RE.get_or_init(|| Regex::new(r"(?i)gradient").unwrap());
    let full_doc_re = FULL_DOC_RE.get_or_init(|| Regex::new(r"(?is)<!doctype\b|<html\b").unwrap());
    let main_re = MAIN_RE.get_or_init(|| Regex::new(r"(?is)<main\b").unwrap());
    let h1_re = H1_RE.get_or_init(|| Regex::new(r"(?is)<h1\b").unwrap());

    let mut flags = Vec::new();
    let mut blocker_count = 0usize;
    let mut warn_count = 0usize;

    let combined_style = format!("{}\n{}", css, html);
    if let Some(m) = pill_re.find(&combined_style) {
        flags.push("SLOP_PILL_999PX".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "SLOP_PILL_999PX".into(),
            axis: "anti-slop".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: line_at_offset(&combined_style, m.start()),
            message: "999px/9999px pill border-radius detected; use crisp calibrated radii (6-24px).".into(),
            fix_hint: "Replace `999px`/`9999px` with calibrated radii like `6px`, `10px`, or `16px`.".into(),
        });
    }
    if let Some(m) = trans_all_re.find(&combined_style) {
        flags.push("SLOP_TRANSITION_ALL".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "SLOP_TRANSITION_ALL".into(),
            axis: "anti-slop".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: line_at_offset(&combined_style, m.start()),
            message: "transition: all detected; animate transform and opacity explicitly.".into(),
            fix_hint: "Replace `transition: all ...` with explicit `transition: transform 200ms cubic-bezier(0.22,1,0.36,1), opacity 200ms ease-out;`.".into(),
        });
    }
    if purple_re.is_match(&combined_style) && cyan_re.is_match(&combined_style) && gradient_re.is_match(&combined_style) {
        flags.push("SLOP_PURPLE_CYAN_GRADIENT".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "SLOP_PURPLE_CYAN_GRADIENT".into(),
            axis: "anti-slop".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: 0,
            message: "Generic purple-to-cyan AI gradient default detected.".into(),
            fix_hint: "Use a restrained, purposeful surface & accent palette from a WDS/2 archetype.".into(),
        });
    }

    let copy_low = format!("{}\n{}", html, js).to_ascii_lowercase();
    if SLOP_COPY_PHRASES.iter().any(|p| copy_low.contains(p)) {
        flags.push("SLOP_GENERIC_COPY".to_string());
        warn_count += 1;
        findings.push(DesignFinding {
            rule_id: "SLOP_GENERIC_COPY".into(),
            axis: "anti-slop".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: "Generic placeholder/hype marketing copy detected.".into(),
            fix_hint: "Replace placeholder hype slogans with concrete, domain-authentic copy.".into(),
        });
    }

    if full_doc_re.is_match(html) && (!main_re.is_match(html) || !h1_re.is_match(html)) {
        flags.push("SLOP_MISSING_LANDMARKS".to_string());
        warn_count += 1;
        findings.push(DesignFinding {
            rule_id: "SLOP_MISSING_LANDMARKS".into(),
            axis: "anti-slop".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 1,
            message: "Full HTML page is missing semantic `<main>` or `<h1>` landmark.".into(),
            fix_hint: "Wrap primary content in `<main>` and include a clear `<h1>` heading.".into(),
        });
    }

    let score = clamp_score(100.0 - blocker_count as f64 * 28.0 - warn_count as f64 * 14.0);
    AntiSlopAxisSummary {
        passed: blocker_count == 0 && warn_count == 0,
        score,
        flags,
    }
}

fn check_csp_a11y_axis(
    html: &str,
    css: &str,
    js: &str,
    file: &str,
    allow_external_cdn: bool,
    findings: &mut Vec<DesignFinding>,
) -> CspA11yAxisSummary {
    static INLINE_HANDLER_RE: OnceLock<Regex> = OnceLock::new();
    static UNSAFE_EVAL_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_CSS_IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    static IMG_RE: OnceLock<Regex> = OnceLock::new();
    static ALT_RE: OnceLock<Regex> = OnceLock::new();
    static INTERACTIVE_HTML_RE: OnceLock<Regex> = OnceLock::new();
    static FOCUS_VISIBLE_RE: OnceLock<Regex> = OnceLock::new();

    // Quoted attribute handlers `onClick="..."` or HTML `onclick=...` (avoids JSX `onClick={fn}`)
    let inline_handler_re = INLINE_HANDLER_RE.get_or_init(|| {
        Regex::new(r#"(?i)\bon(?:click|submit|change|input|keydown|keyup|load|error|mouseover)\s*=\s*["']"#).unwrap()
    });
    let unsafe_eval_re = UNSAFE_EVAL_RE.get_or_init(|| Regex::new(r"\b(?:eval|new\s+Function)\s*\(").unwrap());
    let ext_tag_re = EXT_TAG_RE.get_or_init(|| {
        Regex::new(r#"(?i)<(?:script|link)\b[^>]*(?:src|href)\s*=\s*["']https?://"#).unwrap()
    });
    let ext_import_re = EXT_IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?i)\bimport\s+[^;]*?["']https?://"#).unwrap()
    });
    let ext_css_import_re = EXT_CSS_IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?i)@import\s+(?:url\()?["']?https?://"#).unwrap()
    });
    let img_re = IMG_RE.get_or_init(|| Regex::new(r"(?is)<img\b[^>]*>").unwrap());
    let alt_re = ALT_RE.get_or_init(|| Regex::new(r#"(?is)\balt\s*="#).unwrap());
    let interactive_html_re = INTERACTIVE_HTML_RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:button|a|input|select|textarea)\b").unwrap()
    });
    let focus_visible_re = FOCUS_VISIBLE_RE.get_or_init(|| Regex::new(r"(?i):focus-visible\b").unwrap());

    let mut violations = Vec::new();
    let mut blocker_count = 0usize;
    let mut warn_count = 0usize;

    if let Some(m) = inline_handler_re.find(html) {
        violations.push("CSP_INLINE_HANDLER".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "CSP_INLINE_HANDLER".into(),
            axis: "csp-a11y".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: line_at_offset(html, m.start()),
            message: "Inline DOM event handler violates strict CSP; use addEventListener().".into(),
            fix_hint: "Remove inline `on*=` attributes and attach listeners via `addEventListener()`.".into(),
        });
    }

    let script_combined = format!("{}\n{}", js, html);
    if let Some(m) = unsafe_eval_re.find(&script_combined) {
        violations.push("CSP_UNSAFE_EVAL".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "CSP_UNSAFE_EVAL".into(),
            axis: "csp-a11y".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: line_at_offset(&script_combined, m.start()),
            message: "eval() or new Function() is blocked by strict CSP.".into(),
            fix_hint: "Replace dynamic code evaluation with static functions or JSON parsing.".into(),
        });
    }

    if !allow_external_cdn
        && (ext_tag_re.is_match(html) || ext_import_re.is_match(js) || ext_css_import_re.is_match(css))
    {
        violations.push("CSP_EXTERNAL_CDN".to_string());
        blocker_count += 1;
        findings.push(DesignFinding {
            rule_id: "CSP_EXTERNAL_CDN".into(),
            axis: "csp-a11y".into(),
            severity: Severity::Blocker,
            file: file.into(),
            line: 0,
            message: "External http(s):// CDN dependency detected; blocked by offline/CSP policy.".into(),
            fix_hint: "Bundle assets locally or pass `--allow-cdn` only for intentionally online pages.".into(),
        });
    }

    for m in img_re.find_iter(html) {
        if !alt_re.is_match(m.as_str()) {
            violations.push("A11Y_MISSING_ALT".to_string());
            blocker_count += 1;
            findings.push(DesignFinding {
                rule_id: "A11Y_MISSING_ALT".into(),
                axis: "csp-a11y".into(),
                severity: Severity::Blocker,
                file: file.into(),
                line: line_at_offset(html, m.start()),
                message: "<img> element is missing an `alt` attribute.".into(),
                fix_hint: "Add descriptive `alt=\"...\"` (or `alt=\"\"` for purely decorative images).".into(),
            });
            break;
        }
    }

    let has_controls = interactive_html_re.is_match(html);
    let has_css = !css.trim().is_empty();
    if has_controls && has_css && !focus_visible_re.is_match(css) {
        violations.push("A11Y_MISSING_FOCUS_VISIBLE".to_string());
        warn_count += 1;
        findings.push(DesignFinding {
            rule_id: "A11Y_MISSING_FOCUS_VISIBLE".into(),
            axis: "csp-a11y".into(),
            severity: Severity::Warn,
            file: file.into(),
            line: 0,
            message: "Interactive controls present without `:focus-visible` keyboard focus styles.".into(),
            fix_hint: "Add `:focus-visible { outline: 2px solid var(--accent, #E0784B); outline-offset: 2px; }`.".into(),
        });
    }

    let score = clamp_score(100.0 - blocker_count as f64 * 35.0 - warn_count as f64 * 12.0);
    CspA11yAxisSummary {
        passed: blocker_count == 0 && warn_count == 0,
        score,
        violations,
    }
}

/// Layer-1 Deterministic 6-Axis Design Audit.
pub fn audit_artifact(input: &DesignAuditInput) -> DesignAuditReport {
    let apca_floor = if input.apca_floor.is_finite() && input.apca_floor > 0.0 {
        input.apca_floor
    } else {
        60.0
    };
    let file = if input.file.is_empty() {
        "artifact".to_string()
    } else {
        input.file.clone()
    };

    let inline_css = extract_style_tag_css(&input.html);
    let effective_css = if input.css.trim().is_empty() {
        inline_css.clone()
    } else if inline_css.trim().is_empty() {
        input.css.clone()
    } else {
        format!("{}\n{}", input.css, inline_css)
    };

    let inline_js = extract_script_tag_js(&input.html);
    let effective_js = if input.js.trim().is_empty() {
        inline_js
    } else if inline_js.trim().is_empty() {
        input.js.clone()
    } else {
        format!("{}\n{}", input.js, inline_js)
    };

    let var_source = if input.companion_css.trim().is_empty() {
        effective_css.clone()
    } else {
        format!("{}\n{}", input.companion_css, effective_css)
    };
    let vars = extract_css_variables(&var_source);

    let mut findings: Vec<DesignFinding> = Vec::new();

    // 1. APCA perceptual contrast evaluation
    let mut color_checks: Vec<ColorCheckBox> = Vec::new();
    if let (Some(fg), Some(bg)) = (&input.fg_hex, &input.bg_hex) {
        color_checks.push(ColorCheckBox {
            id: "primary".to_string(),
            role: input.role.clone().unwrap_or_else(|| "cta".to_string()),
            fg_hex: resolve_css_var(fg, &vars),
            bg_hex: resolve_css_var(bg, &vars),
            font_size_px: input.font_size_px.unwrap_or(14.0),
            line: 0,
        });
    }
    for b in &input.boxes {
        color_checks.push(ColorCheckBox {
            id: b.id.clone(),
            role: b.role.clone(),
            fg_hex: resolve_css_var(&b.fg_hex, &vars),
            bg_hex: resolve_css_var(&b.bg_hex, &vars),
            font_size_px: b.font_size_px,
            line: b.line,
        });
    }
    if color_checks.is_empty() {
        color_checks.extend(extract_css_color_pairs(&effective_css, &vars));
        color_checks.extend(extract_inline_style_pairs(&input.html, &vars));
    }

    let mut apca_pairs = Vec::new();
    let mut apca_fails = Vec::new();
    let mut min_abs_lc = f64::INFINITY;

    for pair in &color_checks {
        let lc = apca_contrast(&pair.fg_hex, &pair.bg_hex);
        let abs_lc = (lc.abs() * 100.0).round() / 100.0;
        min_abs_lc = min_abs_lc.min(abs_lc);
        let req = if pair.role == "heading" && pair.font_size_px >= 24.0 {
            apca_floor.min(45.0)
        } else if pair.role == "body" && pair.font_size_px < 15.0 {
            apca_floor.max(75.0)
        } else {
            apca_floor
        };
        let ok = abs_lc >= req;
        if !ok {
            apca_fails.push(format!("{}: |Lc|={} < {}", pair.id, abs_lc, req));
            findings.push(DesignFinding {
                rule_id: "APCA_LOW_CONTRAST".into(),
                axis: "apca".into(),
                severity: Severity::Blocker,
                file: file.clone(),
                line: pair.line,
                message: format!(
                    "APCA contrast too low on {} ({} on {}): |Lc|={} < {}",
                    pair.id, pair.fg_hex, pair.bg_hex, abs_lc, req
                ),
                fix_hint: suggest_contrast_fix(&pair.bg_hex, &pair.role),
            });
        }
        apca_pairs.push(ApcaPairReport {
            id: pair.id.clone(),
            role: pair.role.clone(),
            fg: pair.fg_hex.clone(),
            bg: pair.bg_hex.clone(),
            lc,
            abs_lc,
            required_lc: req,
            passed: ok,
        });
    }
    if !min_abs_lc.is_finite() {
        min_abs_lc = 0.0;
    }

    let apca_score = if apca_pairs.is_empty() {
        100
    } else {
        let passed_n = apca_pairs.iter().filter(|p| p.passed).count() as f64;
        let total = apca_pairs.len() as f64;
        let pass_rate = passed_n / total;
        let mean_lc = apca_pairs.iter().map(|p| p.abs_lc).sum::<f64>() / total;
        clamp_score(55.0 * pass_rate + 45.0 * (mean_lc / 82.0).min(1.0) - 25.0 * (1.0 - pass_rate))
    };

    let apca_summary = ApcaAxisSummary {
        passed: apca_fails.is_empty(),
        score: apca_score,
        floor: apca_floor,
        min_abs_lc,
        pairs: apca_pairs,
        fails: apca_fails,
    };

    // 2. Typography & Spacing Rhythm
    let mut typo_summary = check_typography_axis(&effective_css, &vars, &file, &mut findings);

    // 3. Layout & Responsive Integrity (the 390 px and hierarchy checks follow after the axes)
    let layout_css = if effective_css.trim().is_empty() {
        input.companion_css.as_str()
    } else {
        effective_css.as_str()
    };
    let mut layout_summary = check_layout_axis(&input.html, layout_css, &vars, &file, &mut findings);

    // 4. 60fps GPU Motion Craft
    let motion_summary = check_motion_axis(&effective_css, &input.motions, &file, &mut findings);

    // 5. Anti-AI-Slop & Originality
    let mut anti_slop_summary = check_anti_slop_axis(&input.html, &effective_css, &effective_js, &file, &mut findings);

    // Defects a blind reviewer names on a phone. Each one is a warning, never a blocker.
    for f in blind_defects(&input.html, layout_css, &effective_js, &vars, &file) {
        let (passed, score) = match f.axis.as_str() {
            "layout" => (&mut layout_summary.passed, &mut layout_summary.score),
            "typography" => (&mut typo_summary.passed, &mut typo_summary.score),
            _ => {
                anti_slop_summary.flags.push(f.rule_id.clone());
                (&mut anti_slop_summary.passed, &mut anti_slop_summary.score)
            }
        };
        *passed = false;
        *score = score.saturating_sub(15);
        findings.push(f);
    }

    // 6. Security / CSP & A11y
    let a11y_css = if effective_css.trim().is_empty() {
        input.companion_css.as_str()
    } else {
        effective_css.as_str()
    };
    let csp_summary = check_csp_a11y_axis(
        &input.html,
        a11y_css,
        &effective_js,
        &file,
        input.allow_external_cdn,
        &mut findings,
    );

    let overall = 0.25 * apca_summary.score as f64
        + 0.15 * typo_summary.score as f64
        + 0.15 * layout_summary.score as f64
        + 0.15 * motion_summary.score as f64
        + 0.15 * anti_slop_summary.score as f64
        + 0.15 * csp_summary.score as f64;

    let min_axis = [
        apca_summary.score,
        typo_summary.score,
        layout_summary.score,
        motion_summary.score,
        anti_slop_summary.score,
        csp_summary.score,
    ]
    .into_iter()
    .min()
    .unwrap_or(100) as f64;

    let score = clamp_score(overall - (60.0 - min_axis).max(0.0) * 0.4);
    let blockers = findings.iter().filter(|f| f.severity == Severity::Blocker).count();
    let warnings = findings.iter().filter(|f| f.severity == Severity::Warn).count();
    let infos = findings.iter().filter(|f| f.severity == Severity::Info).count();
    let passed = blockers == 0
        && motion_summary.gpu_composited_only
        && (!motion_summary.has_motion || motion_summary.has_reduced_motion_guard)
        && (!input.strict || warnings == 0);

    DesignAuditReport {
        passed,
        score,
        grade: grade_for(score).to_string(),
        blockers,
        warnings,
        infos,
        files_audited: vec![file],
        axes: AuditAxes {
            apca: apca_summary,
            typography: typo_summary,
            layout: layout_summary,
            motion: motion_summary,
            anti_slop: anti_slop_summary,
            csp_a11y: csp_summary,
        },
        findings,
    }
}

pub fn is_ui_artifact_path(path: &str) -> bool {
    let ext = Path::new(path.trim())
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    UI_EXTENSIONS.contains(&ext.as_str())
}

fn collect_ui_files_in_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            if matches!(
                name,
                "node_modules" | ".git" | "target" | ".penelope" | "dist" | "build" | ".next" | ".turbo"
            ) {
                continue;
            }
            collect_ui_files_in_dir(&p, out);
        } else if p.is_file() && is_ui_artifact_path(&p.to_string_lossy()) {
            out.push(p);
        }
    }
}

fn gather_companion_css(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Ok(raw) = fs::read_to_string(p) {
            if ext == "css" || ext == "scss" {
                out.push_str(&raw);
                out.push('\n');
            } else if ext == "html" || ext == "htm" {
                let s = extract_style_tag_css(&raw);
                if !s.is_empty() {
                    out.push_str(&s);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn input_for_file(
    path: &Path,
    raw: &str,
    companion_css: String,
    opts: &AuditOptions,
) -> DesignAuditInput {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut input = DesignAuditInput {
        file: path.display().to_string(),
        companion_css,
        apca_floor: opts.apca_floor,
        allow_external_cdn: opts.allow_external_cdn,
        strict: opts.strict,
        ..Default::default()
    };
    match ext.as_str() {
        "css" | "scss" => input.css = raw.to_string(),
        "html" | "htm" | "vue" | "svelte" | "astro" => input.html = raw.to_string(),
        "jsx" | "tsx" => {
            input.html = raw.to_string();
            input.js = raw.to_string();
        }
        _ => input.html = raw.to_string(),
    }
    input
}

/// Audits a single UI file or recursively audits all UI files under a directory.
pub fn audit_path(path: &Path, opts: &AuditOptions) -> Result<DesignAuditReport, String> {
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    if path.is_file() {
        if !is_ui_artifact_path(&path.to_string_lossy()) {
            return Err(format!(
                "not a supported UI artifact file ({}): {}",
                UI_EXTENSIONS.join(", "),
                path.display()
            ));
        }
        let raw = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let mut sibling_paths = Vec::new();
        if let Some(parent) = path.parent() {
            if let Ok(entries) = fs::read_dir(parent) {
                for e in entries.flatten() {
                    let ep = e.path();
                    if ep.is_file() && ep != path && is_ui_artifact_path(&ep.to_string_lossy()) {
                        sibling_paths.push(ep);
                    }
                }
            }
            if let Some(grand) = parent.parent() {
                if let Ok(entries) = fs::read_dir(grand) {
                    for e in entries.flatten() {
                        let ep = e.path();
                        let ext = ep.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
                        if ep.is_file() && (ext == "css" || ext == "scss") {
                            sibling_paths.push(ep);
                        }
                    }
                }
            }
        }
        sibling_paths.sort();
        let companion_css = gather_companion_css(&sibling_paths);
        return Ok(audit_artifact(&input_for_file(path, &raw, companion_css, opts)));
    }

    let mut files = Vec::new();
    collect_ui_files_in_dir(path, &mut files);
    if files.is_empty() {
        return Err(format!("no UI files found under {}", path.display()));
    }
    let companion_css = gather_companion_css(&files);

    let mut reports = Vec::with_capacity(files.len());
    for f in &files {
        let raw = fs::read_to_string(f).map_err(|e| format!("cannot read {}: {e}", f.display()))?;
        reports.push(audit_artifact(&input_for_file(
            f,
            &raw,
            companion_css.clone(),
            opts,
        )));
    }

    Ok(merge_reports(reports))
}

fn merge_reports(reports: Vec<DesignAuditReport>) -> DesignAuditReport {
    if reports.len() == 1 {
        return reports.into_iter().next().unwrap();
    }
    let n = reports.len() as f64;
    let mut files_audited = Vec::new();
    let mut findings = Vec::new();
    let mut all_pairs = Vec::new();
    let mut all_fails = Vec::new();
    let mut off_grid = Vec::new();
    let mut non_comp = Vec::new();
    let mut curve_issues = Vec::new();
    let mut slop_flags = Vec::new();
    let mut csp_violations = Vec::new();

    let (mut sum_apca, mut sum_typo, mut sum_layout, mut sum_motion, mut sum_slop, mut sum_csp) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut sum_score = 0u32;
    let mut min_abs_lc = f64::INFINITY;
    let mut has_viewport: Option<bool> = None;
    let mut has_border_box = false;
    let mut has_motion = false;
    let mut has_rm_guard = false;
    let mut gpu_only = true;
    let mut all_passed = true;
    let mut floor = 60.0;

    for r in reports {
        floor = r.axes.apca.floor;
        all_passed &= r.passed;
        sum_score += r.score;
        sum_apca += r.axes.apca.score;
        sum_typo += r.axes.typography.score;
        sum_layout += r.axes.layout.score;
        sum_motion += r.axes.motion.score;
        sum_slop += r.axes.anti_slop.score;
        sum_csp += r.axes.csp_a11y.score;
        if !r.axes.apca.pairs.is_empty() {
            min_abs_lc = min_abs_lc.min(r.axes.apca.min_abs_lc);
        }
        if let Some(vp) = r.axes.layout.has_viewport {
            has_viewport = Some(has_viewport.unwrap_or(true) && vp);
        }
        has_border_box |= r.axes.layout.has_border_box;
        has_motion |= r.axes.motion.has_motion;
        has_rm_guard |= r.axes.motion.has_reduced_motion_guard;
        gpu_only &= r.axes.motion.gpu_composited_only;

        files_audited.extend(r.files_audited);
        findings.extend(r.findings);
        all_pairs.extend(r.axes.apca.pairs);
        all_fails.extend(r.axes.apca.fails);
        off_grid.extend(r.axes.typography.off_grid_values);
        non_comp.extend(r.axes.motion.non_composited_props);
        curve_issues.extend(r.axes.motion.curve_issues);
        slop_flags.extend(r.axes.anti_slop.flags);
        csp_violations.extend(r.axes.csp_a11y.violations);
    }

    if !min_abs_lc.is_finite() {
        min_abs_lc = 0.0;
    }
    let blockers = findings.iter().filter(|f| f.severity == Severity::Blocker).count();
    let warnings = findings.iter().filter(|f| f.severity == Severity::Warn).count();
    let infos = findings.iter().filter(|f| f.severity == Severity::Info).count();
    let score = (sum_score as f64 / n).round() as u32;

    DesignAuditReport {
        passed: all_passed && blockers == 0,
        score,
        grade: grade_for(score).to_string(),
        blockers,
        warnings,
        infos,
        files_audited,
        axes: AuditAxes {
            apca: ApcaAxisSummary {
                passed: all_fails.is_empty(),
                score: (sum_apca as f64 / n).round() as u32,
                floor,
                min_abs_lc,
                pairs: all_pairs,
                fails: all_fails,
            },
            typography: TypographyAxisSummary {
                passed: off_grid.is_empty(),
                score: (sum_typo as f64 / n).round() as u32,
                heading_body_ratio: None,
                body_line_height: None,
                off_grid_values: off_grid,
            },
            layout: LayoutAxisSummary {
                passed: has_viewport != Some(false),
                score: (sum_layout as f64 / n).round() as u32,
                has_viewport,
                has_border_box,
            },
            motion: MotionAxisSummary {
                passed: gpu_only && (!has_motion || has_rm_guard) && curve_issues.is_empty(),
                score: (sum_motion as f64 / n).round() as u32,
                has_motion,
                has_reduced_motion_guard: has_rm_guard,
                gpu_composited_only: gpu_only,
                non_composited_props: non_comp,
                curve_issues,
            },
            anti_slop: AntiSlopAxisSummary {
                passed: slop_flags.is_empty(),
                score: (sum_slop as f64 / n).round() as u32,
                flags: slop_flags,
            },
            csp_a11y: CspA11yAxisSummary {
                passed: csp_violations.is_empty(),
                score: (sum_csp as f64 / n).round() as u32,
                violations: csp_violations,
            },
        },
        findings,
    }
}

// ---------------------------------------------------------------------------
// Persistent Taste-Memory Graph + Bradley-Terry Ranker
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LikedPalette {
    #[serde(default)]
    pub surfaces: Vec<String>,
    #[serde(default)]
    pub inks: Vec<String>,
    #[serde(default)]
    pub accent: Option<String>,
    #[serde(default)]
    pub cta_bg: Option<String>,
    #[serde(default)]
    pub cta_fg: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TasteComparison {
    pub a: String,
    pub b: String,
    #[serde(default = "default_tie")]
    pub winner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prob_a: Option<f64>,
}

fn default_tie() -> String {
    "tie".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TasteDecision {
    pub at: u64,
    pub archetype: Option<String>,
    pub polarity: Option<String>,
    pub liked: bool,
    pub palette: Option<LikedPalette>,
    pub avoided: Option<String>,
    pub note: String,
}

#[derive(Clone, Debug, Default)]
pub struct TasteDecisionInput {
    pub archetype: Option<String>,
    pub polarity: Option<String>,
    pub liked: bool,
    pub palette: Option<LikedPalette>,
    pub avoided: Option<String>,
    pub comparison: Option<TasteComparison>,
    pub note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TasteMemory {
    pub project_id: String,
    pub polarity: String,
    pub preferred_archetypes: Vec<String>,
    pub archetype_history: Vec<String>,
    pub liked_palettes: Vec<LikedPalette>,
    pub avoided_patterns: Vec<String>,
    pub comparisons: Vec<TasteComparison>,
    pub decisions: Vec<TasteDecision>,
    pub updated_at: u64,
}

pub fn sanitize_project_key(project_id: &str) -> String {
    let s: String = project_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "default".to_string()
    } else {
        s
    }
}

pub fn default_taste_memory(project_id: &str) -> TasteMemory {
    TasteMemory {
        project_id: sanitize_project_key(project_id),
        polarity: "dark".to_string(),
        preferred_archetypes: Vec::new(),
        archetype_history: Vec::new(),
        liked_palettes: Vec::new(),
        avoided_patterns: Vec::new(),
        comparisons: Vec::new(),
        decisions: Vec::new(),
        updated_at: 0,
    }
}

fn normalize_taste_memory(project_id: &str, mut mem: TasteMemory) -> TasteMemory {
    let key = sanitize_project_key(if mem.project_id.trim().is_empty() {
        project_id
    } else {
        &mem.project_id
    });
    mem.project_id = key;
    mem.polarity = if mem.polarity == "light" {
        "light".to_string()
    } else {
        "dark".to_string()
    };
    fn tail<T>(v: &mut Vec<T>, keep: usize) {
        if v.len() > keep {
            let drain = v.len() - keep;
            v.drain(0..drain);
        }
    }
    tail(&mut mem.preferred_archetypes, 8);
    tail(&mut mem.archetype_history, 24);
    tail(&mut mem.liked_palettes, 8);
    tail(&mut mem.avoided_patterns, 16);
    tail(&mut mem.comparisons, 64);
    tail(&mut mem.decisions, 24);
    mem
}

pub fn taste_memory_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("taste-memory.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn load_taste_memory(ctx: &Ctx, project_id: &str) -> TasteMemory {
    let path = taste_memory_path(ctx);
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<TasteMemory>(&s).ok())
        .map(|m| normalize_taste_memory(project_id, m))
        .unwrap_or_else(|| default_taste_memory(project_id))
}

pub fn save_taste_memory(
    ctx: &Ctx,
    project_id: &str,
    mem: &TasteMemory,
) -> Result<TasteMemory, String> {
    fs::create_dir_all(&ctx.root).map_err(|e| format!("cannot create {}: {e}", ctx.root.display()))?;
    let _lock = Lock::take(&ctx.root, "taste-memory.lock")?;
    let mut normalized = normalize_taste_memory(project_id, mem.clone());
    normalized.project_id = sanitize_project_key(project_id);
    normalized.updated_at = now_ms();
    let bytes = serde_json::to_vec_pretty(&normalized).map_err(|e| e.to_string())?;
    let path = taste_memory_path(ctx);
    write_atomic(&path, &bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(normalized)
}

pub fn record_taste_decision(
    ctx: &Ctx,
    project_id: &str,
    decision: TasteDecisionInput,
) -> Result<TasteMemory, String> {
    let mut mem = load_taste_memory(ctx, project_id);
    let polarity = decision
        .polarity
        .as_deref()
        .filter(|p| matches!(*p, "light" | "dark"))
        .map(str::to_string);
    let archetype = decision
        .archetype
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let avoided = decision
        .avoided
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let note: String = decision.note.chars().take(160).collect();

    if let Some(ref pol) = polarity {
        if decision.liked {
            mem.polarity = pol.clone();
        }
    }
    if let Some(ref arch) = archetype {
        mem.archetype_history.push(arch.clone());
        if decision.liked && !mem.preferred_archetypes.contains(arch) {
            mem.preferred_archetypes.push(arch.clone());
        }
    }
    if let Some(ref pal) = decision.palette {
        if decision.liked {
            mem.liked_palettes.push(pal.clone());
        }
    }
    if let Some(ref pat) = avoided {
        if !mem.avoided_patterns.contains(pat) {
            mem.avoided_patterns.push(pat.clone());
        }
    }
    if let Some(comp) = decision.comparison {
        if !comp.a.trim().is_empty() && !comp.b.trim().is_empty() {
            mem.comparisons.push(comp);
        }
    }
    mem.decisions.push(TasteDecision {
        at: now_ms(),
        archetype,
        polarity,
        liked: decision.liked,
        palette: decision.palette,
        avoided,
        note,
    });
    save_taste_memory(ctx, project_id, &mem)
}

pub fn reset_taste_memory(ctx: &Ctx, project_id: &str) -> Result<TasteMemory, String> {
    save_taste_memory(ctx, project_id, &default_taste_memory(project_id))
}

/// Returns `(decisions_count, comparisons_count)` for sleep consolidation reporting.
pub fn taste_stats(ctx: &Ctx) -> (usize, usize) {
    let path = taste_memory_path(ctx);
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<TasteMemory>(&s).ok())
        .map(|m| (m.decisions.len(), m.comparisons.len()))
        .unwrap_or((0, 0))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BradleyTerryEntry {
    pub id: String,
    pub elo: f64,
    pub beta: f64,
    pub gamma: f64,
    pub wins: f64,
    pub comparisons: f64,
    pub win_rate: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BradleyTerryResult {
    pub ids: Vec<String>,
    pub ranking: Vec<BradleyTerryEntry>,
    pub matrix: Vec<Vec<f64>>,
}

/// Symmetrical pairwise Bradley-Terry ranker using iterative MM (Ford/Hunter) with
/// Laplace smoothing (0.25) and 80 iterations, matching `aesthetic-gate.js`.
pub fn bradley_terry_rank(
    comparisons: &[TasteComparison],
    items: &[String],
) -> BradleyTerryResult {
    let mut ids: Vec<String> = Vec::new();
    let mut idx_map: HashMap<String, usize> = HashMap::new();
    let mut add_id = |id: &str| {
        let s = id.trim();
        if !s.is_empty() && !idx_map.contains_key(s) {
            let idx = ids.len();
            ids.push(s.to_string());
            idx_map.insert(s.to_string(), idx);
        }
    };
    for item in items {
        add_id(item);
    }
    for c in comparisons {
        add_id(&c.a);
        add_id(&c.b);
    }

    let n = ids.len();
    if n == 0 {
        return BradleyTerryResult {
            ids: Vec::new(),
            ranking: Vec::new(),
            matrix: Vec::new(),
        };
    }

    let mut raw_wins = vec![vec![0.0_f64; n]; n];
    let mut raw_counts = vec![vec![0.0_f64; n]; n];

    for c in comparisons {
        let (Some(&i), Some(&j)) = (idx_map.get(c.a.trim()), idx_map.get(c.b.trim())) else {
            continue;
        };
        if i == j {
            continue;
        }
        let w = c.weight.filter(|v| v.is_finite()).unwrap_or(1.0).max(0.01);
        let p_a = if let Some(pa) = c.prob_a.filter(|v| v.is_finite()) {
            pa.clamp(0.0, 1.0)
        } else {
            let win = c.winner.trim();
            if win == "a" || win == ids[i] {
                1.0
            } else if win == "b" || win == ids[j] {
                0.0
            } else {
                0.5
            }
        };
        raw_wins[i][j] += w * p_a;
        raw_wins[j][i] += w * (1.0 - p_a);
        raw_counts[i][j] += w;
        raw_counts[j][i] += w;
    }

    let reg = 0.25_f64;
    let mut win_prob = vec![vec![0.5_f64; n]; n];
    let mut total_pair_weight = vec![vec![0.0_f64; n]; n];

    for i in 0..n {
        for j in (i + 1)..n {
            let cnt = raw_counts[i][j];
            if cnt > 0.0 {
                let p_ij = (raw_wins[i][j] + reg) / (cnt + 2.0 * reg);
                win_prob[i][j] = p_ij;
                win_prob[j][i] = 1.0 - p_ij;
                total_pair_weight[i][j] = cnt;
                total_pair_weight[j][i] = cnt;
            } else {
                win_prob[i][j] = 0.5;
                win_prob[j][i] = 0.5;
                total_pair_weight[i][j] = reg;
                total_pair_weight[j][i] = reg;
            }
        }
    }

    let mut gamma = vec![1.0_f64; n];
    for _ in 0..80 {
        let mut next_g = vec![0.0_f64; n];
        for i in 0..n {
            let mut wins_i = 0.0;
            let mut denom = 0.0;
            for j in 0..n {
                if i == j {
                    continue;
                }
                let n_ij = total_pair_weight[i][j];
                wins_i += n_ij * win_prob[i][j];
                denom += n_ij / (gamma[i] + gamma[j]);
            }
            next_g[i] = (wins_i / denom.max(1e-9)).max(1e-9);
        }
        let log_mean = next_g.iter().map(|g| g.ln()).sum::<f64>() / n as f64;
        let scale = log_mean.exp();
        for g in &mut next_g {
            *g /= scale;
        }
        gamma = next_g;
    }

    let mut ranking: Vec<BradleyTerryEntry> = (0..n)
        .map(|i| {
            let mut observed_wins = 0.0;
            let mut observed_games = 0.0;
            for j in 0..n {
                if i == j {
                    continue;
                }
                observed_wins += raw_wins[i][j];
                observed_games += raw_counts[i][j];
            }
            let g = gamma[i];
            let win_rate = if observed_games > 0.0 {
                ((observed_wins / observed_games) * 1000.0).round() / 1000.0
            } else {
                0.5
            };
            BradleyTerryEntry {
                id: ids[i].clone(),
                elo: ((1500.0 + 400.0 * g.log10()) * 10.0).round() / 10.0,
                beta: (g.ln() * 1000.0).round() / 1000.0,
                gamma: (g * 10000.0).round() / 10000.0,
                wins: (observed_wins * 100.0).round() / 100.0,
                comparisons: observed_games,
                win_rate,
            }
        })
        .collect();

    ranking.sort_by(|a, b| {
        b.elo
            .partial_cmp(&a.elo)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });

    let matrix = win_prob
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| (v * 10000.0).round() / 10000.0)
                .collect()
        })
        .collect();

    BradleyTerryResult {
        ids,
        ranking,
        matrix,
    }
}

// ---------------------------------------------------------------------------
// Anti-Mode-Collapse Diversity Guard & Compact WDS/2 Spec Compiler
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArchetypeChoice {
    pub archetype: String,
    pub label: String,
    pub polarity: String,
    pub surfaces: [String; 3],
    pub inks: [String; 2],
    pub accent: String,
    pub cta_bg: String,
    pub cta_fg: String,
    pub h1_ratio: f64,
    pub ws_target: f64,
    pub recent_excluded: Vec<String>,
    pub diversity_score: f64,
}

/// Content domain from the goal; each domain has a suitable archetype.
pub fn detect_domain(goal: &str) -> &'static str {
    let low = goal.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| has_word(&low, w));
    // The kind of screen names the layout more surely than the trade: a booking dashboard of a hotel is a dashboard.
    if any(&["dashboard", "telemetry", "telemetrie", "metrics", "kpi", "kpis", "monitoring", "analytics", "cockpit"]) {
        "telemetry-dashboard"
    } else if any(&["settings", "einstellungen", "preferences"]) {
        "desktop-settings"
    } else if any(&["bäckerei", "backerei", "backstube", "bakery", "bäcker", "café", "cafe", "bistro", "restaurant", "atelier", "hotel", "manufaktur", "handwerk", "florist", "winery", "weingut"]) {
        "craft-hospitality"
    } else if any(&["landing", "landingpage", "hero", "portfolio", "agency", "agentur", "magazine", "magazin", "editorial"]) {
        "editorial-landing"
    } else {
        "general"
    }
}

/// The layout plan of a domain, one line for the brief.
fn domain_layout(domain: &str) -> &'static str {
    match domain {
        "craft-hospitality" => "daylight editorial; oversized name as hero with CTA and today's hours beside it, products as a typeset price list, not cards.",
        "telemetry-dashboard" => "1 lead KPI at 2x size, the others in one compact row, slim alert strip, then a wide SVG chart.",
        "desktop-settings" => "calm 2 columns: 220px nav, form max 720px; rows split by hairlines; sticky save bar; on phones a section picker with chevron.",
        "editorial-landing" => "strong typographic hero on an asymmetric grid, 1 CTA, generous space.",
        _ => "1 primary task leads on an asymmetric grid, all else stays quiet.",
    }
}

fn domain_archetype(domain: &str) -> Option<&'static str> {
    match domain {
        "craft-hospitality" => Some("warm-atelier"),
        "telemetry-dashboard" => Some("technical-blueprint"),
        "desktop-settings" => Some("split-contrast"),
        "editorial-landing" => Some("editorial-serif"),
        _ => None,
    }
}

/// Explicit polarity wish in the goal (dark/light, German and English). The first wish wins ("dark mode first, light
/// mode later"), a negated one does not count, and "light" needs a word of the interface after it ("a light touch" is
/// no wish).
pub fn explicit_polarity(goal: &str) -> Option<&'static str> {
    const SURFACE: &[&str] = &["mode", "theme", "ui", "design", "look", "palette", "background", "scheme", "version", "page", "site", "website", "app", "dashboard", "interface", "landing", "settings"];
    let low = goal.to_lowercase();
    let words: Vec<&str> = low.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    words.iter().enumerate().find_map(|(i, w)| {
        if i > 0 && matches!(words[i - 1], "no" | "not" | "without" | "kein" | "keine" | "keinen" | "nicht" | "ohne") {
            return None;
        }
        match *w {
            "dark" | "darkmode" | "dunkel" | "dunkle" | "dunkler" | "dunkles" | "dunklen" | "dunklem" => Some("dark"),
            "lightmode" | "hell" | "helle" | "heller" | "helles" | "hellen" | "hellem" => Some("light"),
            "light" if words.get(i + 1).is_some_and(|n| SURFACE.contains(n)) => Some("light"),
            "white" if words.get(i + 1) == Some(&"background") => Some("light"),
            _ => None,
        }
    })
}

/// True for a dark #RGB or #RRGGBB colour, None for anything else.
fn hex_is_dark(hex: &str) -> Option<bool> {
    let h = hex.trim().trim_start_matches('#');
    let full: String = match h.len() {
        3 => h.chars().flat_map(|c| std::iter::repeat(c).take(2)).collect(),
        6 => h.to_string(),
        _ => return None,
    };
    let v = u32::from_str_radix(&full, 16).ok()?;
    let (r, g, b) = ((v >> 16) & 255, (v >> 8) & 255, v & 255);
    let luma = 0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64;
    Some(luma < 128.0)
}

/// Offline-safe type pairing: stacks of fonts that systems ship, the tracking of the display size and the line length.
#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TypePairing {
    pub display: &'static str,
    pub body: &'static str,
    pub mono: &'static str,
    pub tracking: &'static str,
    pub measure: &'static str,
    /// `font-variant-numeric` of every figure.
    pub numeric: &'static str,
}

/// The type pairing of an archetype.
pub fn type_pairing(arch_id: &str) -> TypePairing {
    const MONO: &str = "ui-monospace,Consolas,monospace";
    let (display, body, tracking, measure) = match arch_id {
        "warm-atelier" => ("Charter,Georgia,serif", "system-ui,sans-serif", "-.015em", "62ch"),
        "editorial-serif" => ("Palatino,Georgia,serif", "system-ui,sans-serif", "-.02em", "64ch"),
        "technical-blueprint" => ("Bahnschrift,system-ui,sans-serif", "system-ui,sans-serif", "-.01em", "70ch"),
        "kinetic-stage" => ("Avenir Next,system-ui,sans-serif", "system-ui,sans-serif", "-.03em", "56ch"),
        "split-contrast" => ("Helvetica Neue,Arial,sans-serif", "Helvetica Neue,Arial,sans-serif", "-.025em", "66ch"),
        _ => ("system-ui,sans-serif", "system-ui,sans-serif", "-.02em", "68ch"),
    };
    TypePairing { display, body, mono: MONO, tracking, measure, numeric: "tabular-nums" }
}

pub fn pick_next_archetype(
    history: &[String],
    preferred_polarity: Option<&str>,
) -> ArchetypeChoice {
    pick_archetype_for(history, preferred_polarity, "general", false)
}

/// Domain-aware pick. `strict` makes the polarity a hard filter, so an explicit
/// dark/light wish beats taste memory and the archetype default.
pub fn pick_archetype_for(
    history: &[String],
    preferred_polarity: Option<&str>,
    domain: &str,
    strict: bool,
) -> ArchetypeChoice {
    let hist_list: Vec<&str> = history
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let recent_tail: Vec<String> = hist_list
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(|s| (*s).to_string())
        .collect();
    let last_used = hist_list.last().copied();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for h in &hist_list {
        *counts.entry(*h).or_insert(0) += 1;
    }

    // Dark tokens with the surfaces of a light archetype contradict each other, so a known polarity is a filter.
    let known = ARCHETYPES.iter().any(|a| Some(a.polarity) == preferred_polarity);
    let mut candidates: Vec<(&Archetype, f64)> = ARCHETYPES
        .iter()
        .enumerate()
        .filter(|(_, a)| !known || Some(a.polarity) == preferred_polarity)
        .map(|(idx, arch)| {
            let mut score = 100.0 - idx as f64 * 0.1;
            let used_count = *counts.get(arch.id).unwrap_or(&0) as f64;
            score -= used_count * 18.0;
            if Some(arch.id) == last_used {
                score -= 90.0;
            } else if recent_tail.iter().any(|r| r == arch.id) {
                score -= 45.0;
            }
            if let Some(pref) = preferred_polarity {
                if arch.polarity == pref {
                    score += if strict { 1000.0 } else { 12.0 };
                } else if strict {
                    score -= 1000.0;
                }
            }
            if domain_archetype(domain) == Some(arch.id) {
                score += 40.0;
            }
            (arch, score)
        })
        .collect();

    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let (chosen, best_score) = candidates[0];

    ArchetypeChoice {
        archetype: chosen.id.to_string(),
        label: chosen.label.to_string(),
        polarity: chosen.polarity.to_string(),
        surfaces: chosen.surfaces.map(str::to_string),
        inks: chosen.inks.map(str::to_string),
        accent: chosen.accent.to_string(),
        cta_bg: chosen.cta_bg.to_string(),
        cta_fg: chosen.cta_fg.to_string(),
        h1_ratio: chosen.h1_ratio,
        ws_target: chosen.ws_target,
        recent_excluded: recent_tail,
        diversity_score: (best_score * 10.0).round() / 10.0,
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    let clean = text.trim();
    if clean.is_empty() {
        return 0;
    }
    ((clean.chars().count() as f64) / 3.8).ceil().max(1.0) as usize
}

pub fn detect_prompt_mode(goal: &str, explicit_mode: &str) -> String {
    let m = explicit_mode.trim().to_ascii_lowercase();
    if !m.is_empty() && m != "auto" {
        return m;
    }
    let low = goal.to_ascii_lowercase();
    let has_word_any = |words: &[&str]| words.iter().any(|w| has_word(&low, w));
    if has_word_any(&["3d", "three.js", "threejs", "webgl", "shader", "glsl", "particle", "globe", "scene"]) {
        "3d-web-stage".to_string()
    } else if has_word_any(&["scroll", "gsap", "lenis", "landing", "hero", "agency", "story"]) {
        "scroll-editorial".to_string()
    } else if has_word_any(&["remotion", "video", "motion", "reel", "intro"]) {
        "remotion-motion".to_string()
    } else {
        "app-ui".to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompiledDesignSpec {
    pub schema: String,
    pub mode: String,
    pub stage: String,
    pub archetype: String,
    pub spec: serde_json::Value,
    pub compact_text: String,
    pub tokens: usize,
    pub max_tokens: usize,
    pub fits_budget: bool,
}

/// The hard budget of the brief in tokens.
pub const DESIGN_SPEC_MAX_TOKENS: usize = 280;

pub fn compile_design_spec(
    goal: &str,
    taste_memory: Option<&TasteMemory>,
    mode: &str,
) -> CompiledDesignSpec {
    let clean_goal = {
        let collapsed: String = goal.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            "UI gestalten".to_string()
        } else {
            collapsed
        }
    };
    let resolved_mode = detect_prompt_mode(&clean_goal, mode);
    let is_3d = resolved_mode == "3d-web-stage";
    let is_scroll = resolved_mode == "scroll-editorial";

    let history = taste_memory
        .map(|m| m.archetype_history.as_slice())
        .unwrap_or(&[]);
    let domain = detect_domain(&clean_goal);
    let explicit_pol = explicit_polarity(&clean_goal);
    // Explicit dark/light in the goal beats taste memory and the archetype default.
    // A craft or hospitality page is daylight unless the goal asks for dark, whatever the rotation or the memory says.
    let fixed_pol = explicit_pol.or((domain == "craft-hospitality").then_some("light"));
    let mem_pol = taste_memory.map(|m| m.polarity.as_str());
    let arch = pick_archetype_for(history, fixed_pol.or(mem_pol), domain, fixed_pol.is_some());
    let pol = arch.polarity.clone();

    // A liked palette applies only when its surfaces match the archetype polarity.
    let palette_override = taste_memory
        .and_then(|m| m.liked_palettes.last())
        .filter(|p| {
            p.surfaces
                .first()
                .and_then(|s| hex_is_dark(s))
                .map_or(true, |dark| dark == (pol == "dark"))
        });

    let surfaces = match palette_override {
        Some(p) if p.surfaces.len() >= 2 => p.surfaces.iter().take(3).cloned().collect::<Vec<_>>(),
        _ => arch.surfaces.to_vec(),
    };
    let inks = match palette_override {
        Some(p) if p.inks.len() >= 2 => p.inks.iter().take(2).cloned().collect::<Vec<_>>(),
        _ => arch.inks.to_vec(),
    };
    let accent = palette_override
        .and_then(|p| p.accent.clone())
        .unwrap_or_else(|| arch.accent.clone());
    let cta_bg = palette_override
        .and_then(|p| p.cta_bg.clone())
        .unwrap_or_else(|| arch.cta_bg.clone());
    let raw_cta_fg = palette_override
        .and_then(|p| p.cta_fg.clone())
        .unwrap_or_else(|| arch.cta_fg.clone());
    let cta_fg = if apca_contrast(&raw_cta_fg, &cta_bg).abs() >= 60.0 {
        raw_cta_fg
    } else {
        "#FFFFFF".to_string()
    };

    let stage = if is_3d || is_scroll {
        "tauri_preview_local_server".to_string()
    } else {
        "sandboxed_blob_iframe".to_string()
    };

    let mut spec = serde_json::json!({
        "schema": "WDS/2",
        "ad": "WDS/3",
        "mode": resolved_mode,
        "domain": domain,
        "stage": stage,
        "arch": arch.archetype,
        "type": type_pairing(&arch.archetype),
        "layout": domain_layout(domain),
        "tokens": {
            "pol": pol,
            "bg": surfaces,
            "fg": inks,
            "accent": accent,
            "cta": [cta_bg, cta_fg],
            "apca_min": { "body": 75, "cta": 60, "display": 48 },
            "grid_px": 8
        },
        "motion": {
            "ease": "cubic-bezier(0.22,1,0.36,1)",
            "ms": [180, 680],
            "gpu": ["transform", "opacity"],
            "rm": true
        },
        "bans": ["cdn", "inline-on*", "pill-999px", "purple-cyan", "transition:all", "linear-ui"],
        "verify": ["apca>=60", "8px-grid", "gpu-only", "reduced-motion"]
    });
    if is_3d {
        spec["webgl"] = serde_json::json!({
            "dpr_max": 2,
            "fallback": "contextlost-guard",
            "offline": true
        });
    }

    // The brief for the model: direction in plain words. The structured `spec` stays for the interface, so the brief
    // does not repeat it as JSON.
    let t = type_pairing(&arch.archetype);
    let layout = if is_3d {
        "1 full-bleed canvas stage, DPR max 2, contextlost fallback, text stays legible on top."
    } else {
        domain_layout(domain)
    };
    // One line of craft per kind of screen: a chart grammar only where charts are, elsewhere the idea that makes the
    // page its own.
    let detail = if domain == "telemetry-dashboard" {
        "Charts: 1.5-2px line, faint grid, direct labels no line crosses, translucent fill."
    } else {
        "Signature: 1 memorable idea taken from the subject."
    };
    let brief = format!(
        "WDS/3 {}, {pol}. Design directly in one clean pass — do not loop, no bloated CSS/JS. Write once, then stop: no browser or screenshots.\n\
Color: bg {}; ink {}; accent {accent}; CTA {cta_bg}/{cta_fg}. APCA text 75+, CTA 60+.\n\
Type: {} / {}; h1 {}; {}; figures tabular-nums.\n\
Layout: {layout}\n\
Focus: exactly 1 dominant point above the fold, never 3 equal boxes.\n\
Craft: no clip-art drawings (food, houses, people), chunky blocks or empty bands. Use type, 1px hairlines, tonal fields, geometric accents. {detail}\n\
390px: 1-line nav or toggle, no orphan word; sidebars full width under 720px, labels uncut; input, select, textarea 100%; alerts slim, above the fold.\n\
Motion: transform/opacity, reduced-motion. No CDN, inline handlers, pills, purple-cyan.",
        arch.label, surfaces.join(" "), inks.join(" "), t.display, t.body, t.tracking, t.measure,
    );
    // The goal is in the prompt already; the header only names it.
    let max_header_chars = ((DESIGN_SPEC_MAX_TOKENS as f64 * 3.8) as isize - brief.chars().count() as isize - 20).clamp(0, 48) as usize;
    let goal_chars: Vec<char> = clean_goal.chars().collect();
    let goal_header = if goal_chars.len() > max_header_chars {
        let keep = max_header_chars.saturating_sub(1);
        let prefix: String = goal_chars.into_iter().take(keep).collect();
        format!("{prefix}…")
    } else {
        clean_goal
    };

    let compact_text = format!("[WDS/2 TASK={goal_header}]\n{brief}");
    let tokens = estimate_tokens(&compact_text);

    CompiledDesignSpec {
        schema: "WDS/2".to_string(),
        mode: resolved_mode,
        stage,
        archetype: arch.archetype,
        spec,
        compact_text,
        tokens,
        max_tokens: DESIGN_SPEC_MAX_TOKENS,
        fits_budget: tokens <= DESIGN_SPEC_MAX_TOKENS,
    }
}

// ---------------------------------------------------------------------------
// Visual Critique & ScreenCodec Verification Blueprint
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ViewportSpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CritiquePatch {
    pub rule_id: String,
    pub axis: String,
    pub severity: Severity,
    pub location: String,
    pub instruction: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VisualCritiquePlan {
    pub target: String,
    pub url: Option<String>,
    pub audit_passed: bool,
    pub score: u32,
    pub grade: String,
    pub viewports: Vec<ViewportSpec>,
    pub patches: Vec<CritiquePatch>,
    pub screencodec_steps: Vec<String>,
}

impl VisualCritiquePlan {
    pub fn format_text(&self) -> String {
        let mut out = format!(
            "Visual Critique Plan · target={} · score={}/100 (grade {}) · {}\n",
            self.target,
            self.score,
            self.grade,
            if self.audit_passed {
                "STATIC GATE PASSED"
            } else {
                "PATCHES REQUIRED BEFORE SHIP"
            }
        );
        if let Some(u) = &self.url {
            out.push_str(&format!("URL: {u}\n"));
        }
        out.push_str("Viewports:\n");
        for vp in &self.viewports {
            out.push_str(&format!("  - {}: {}x{}\n", vp.name, vp.width, vp.height));
        }
        if !self.patches.is_empty() {
            out.push_str("Patch Instructions:\n");
            for (idx, p) in self.patches.iter().enumerate() {
                let tag = match p.severity {
                    Severity::Blocker => "BLOCKER",
                    Severity::Warn => "WARN",
                    Severity::Info => "INFO",
                };
                out.push_str(&format!(
                    "  {}. [{}] ({}/{}) {}: {}\n",
                    idx + 1,
                    tag,
                    p.axis,
                    p.rule_id,
                    p.location,
                    p.instruction
                ));
            }
        }
        out.push_str("ScreenCodec Visual Self-Critique Loop:\n");
        for (idx, step) in self.screencodec_steps.iter().enumerate() {
            out.push_str(&format!("  {}. {}\n", idx + 1, step));
        }
        out
    }
}

pub fn build_visual_critique_plan(
    target: &str,
    url: Option<&str>,
    audit: &DesignAuditReport,
) -> VisualCritiquePlan {
    let viewports = vec![
        ViewportSpec {
            name: "desktop".to_string(),
            width: 1440,
            height: 900,
        },
        ViewportSpec {
            name: "mobile".to_string(),
            width: 390,
            height: 844,
        },
    ];

    let mut ordered_findings = audit.findings.clone();
    ordered_findings.sort_by_key(|f| match f.severity {
        Severity::Blocker => 0u8,
        Severity::Warn => 1u8,
        Severity::Info => 2u8,
    });

    let patches: Vec<CritiquePatch> = ordered_findings
        .into_iter()
        .map(|f| {
            let location = if f.line > 0 {
                format!("{}:{}", f.file, f.line)
            } else {
                f.file
            };
            CritiquePatch {
                rule_id: f.rule_id,
                axis: f.axis,
                severity: f.severity,
                location,
                instruction: format!("{} -> {}", f.message, f.fix_hint),
            }
        })
        .collect();

    let resolved_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("file://{}", target));

    let screencodec_steps = vec![
        format!(
            "screen open {{\"url\": \"{}\", \"task\": \"inspect visual hierarchy, contrast, and overflow\"}}",
            resolved_url
        ),
        "screen resize {\"width\": 1440, \"height\": 900} -> screen screenshot + snapshot (desktop): verify F/Z-pattern hierarchy, above-the-fold clarity, and zero horizontal scroll (scrollWidth <= innerWidth).".to_string(),
        "screen resize {\"width\": 390, \"height\": 844} -> screen screenshot + snapshot (mobile): verify responsive wrapping, >= 36px touch targets, and no clipped text.".to_string(),
        "Verify interactive focus states (:focus-visible), reduced-motion fallback, and domain-authentic copy.".to_string(),
        format!(
            "After patching findings, re-run `penelope design check {} --min-score 85` until 0 blockers.",
            target
        ),
    ];

    VisualCritiquePlan {
        target: target.to_string(),
        url: url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        audit_passed: audit.passed,
        score: audit.score,
        grade: audit.grade.clone(),
        viewports,
        patches,
        screencodec_steps,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ctx(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "penelope-aesthetic-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn color_parser_and_apca_math_match_w3c_spec() {
        assert_eq!(parse_color("#0e0e11"), Some([14, 14, 17]));
        assert_eq!(parse_color("#fff"), Some([255, 255, 255]));
        assert_eq!(parse_color("#112233ff"), Some([17, 34, 51]));
        assert_eq!(parse_color("#11223300"), None);
        assert_eq!(parse_color("rgb(244, 242, 238)"), Some([244, 242, 238]));
        assert_eq!(parse_color("rgba(255 255 255 / 0.8)"), Some([255, 255, 255]));
        assert_eq!(parse_color("rgba(0, 0, 0, 0)"), None);
        assert_eq!(parse_color("hsl(0, 100%, 50%)"), Some([255, 0, 0]));
        assert_eq!(parse_color("hsla(240 100% 50% / 0.5)"), Some([0, 0, 255]));
        assert_eq!(parse_color("black"), Some([0, 0, 0]));
        assert_eq!(parse_color("white"), Some([255, 255, 255]));
        assert_eq!(parse_color("transparent"), None);

        // Exact APCA 0.0.98G-4g sanity checks
        let bow = apca_contrast("#000000", "#FFFFFF");
        assert!((bow - 106.04).abs() < 0.05, "black on white: {bow}");
        let wob = apca_contrast("#FFFFFF", "#000000");
        assert!((wob - -107.88).abs() < 0.05, "white on black: {wob}");
        let obsidian = apca_contrast("#F4F2EE", "#0E0E11");
        assert!(obsidian.abs() >= 95.0, "obsidian primary text: {obsidian}");
        let low = apca_contrast("#555555", "#444444");
        assert_eq!(low, 0.0);
    }

    #[test]
    fn css_variable_resolution_handles_fallbacks_and_cycles() {
        let css = r#"
            :root {
                --bg-surface: #0E0E11;
                --ink: var(--ink-primary, #F4F2EE);
                --ink-primary: #F4F2EE;
                --cycle-a: var(--cycle-b);
                --cycle-b: var(--cycle-a);
            }
        "#;
        let vars = extract_css_variables(css);
        assert_eq!(resolve_css_var("var(--bg-surface)", &vars), "#0E0E11");
        assert_eq!(resolve_css_var("var(--ink)", &vars), "#F4F2EE");
        assert_eq!(resolve_css_var("var(--missing, #FFFFFF)", &vars), "#FFFFFF");
        let cyc = resolve_css_var("var(--cycle-a)", &vars);
        assert!(cyc.contains("var(--cycle-"), "cycle terminates cleanly: {cyc}");
    }

    #[test]
    fn six_axis_audit_catches_blockers_and_passes_clean_artifact() {
        let bad_html = r#"<!doctype html>
<html>
<head><title>Bad</title></head>
<body>
  <script src="https://cdn.example.com/app.js"></script>
  <img src="hero.png">
  <button onclick="go()">Revolutionize your workflow</button>
  <div style="color: #666666; background: #555555">Low contrast</div>
</body>
</html>"#;
        let bad_css = r#"
:root { --bg: #0e0e11; }
.card {
  width: 900px;
  padding: 13px;
  border-radius: 9999px;
  background: linear-gradient(135deg, #8b5cf6, #06b6d4);
  transition: all 0.3s linear;
}
h1 { font-size: 16px; }
body { font-size: 14px; line-height: 1.1; }
.btn { height: 24px; }
"#;
        let bad_js = "eval('1+1');";
        let rep = audit_artifact(&DesignAuditInput {
            html: bad_html.into(),
            css: bad_css.into(),
            js: bad_js.into(),
            file: "bad.html".into(),
            ..Default::default()
        });
        assert!(!rep.passed);
        assert!(rep.blockers >= 6, "expected multiple blockers, got {:?}", rep.findings);
        assert!(!rep.axes.apca.passed);
        assert!(!rep.axes.typography.passed);
        assert!(!rep.axes.layout.passed);
        assert!(!rep.axes.motion.passed);
        assert!(!rep.axes.anti_slop.passed);
        assert!(!rep.axes.csp_a11y.passed);

        let clean_html = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Obsidian Studio</title>
</head>
<body>
  <main>
    <h1>Precision Systems</h1>
    <p>Deterministic engineering console for local builds.</p>
    <img src="diagram.png" alt="System architecture diagram">
    <button class="btn" type="button">Run Check</button>
  </main>
</body>
</html>"#;
        let clean_css = r#"
*, *::before, *::after { box-sizing: border-box; }
:root { --bg: #0E0E11; --fg: #F4F2EE; --cta-bg: #B5471D; --cta-fg: #FFFFFF; }
body { color: var(--fg); background: var(--bg); font-size: 14px; line-height: 1.55; margin: 0; }
h1 { font-size: 36px; color: var(--fg); background: var(--bg); }
.btn {
  color: var(--cta-fg);
  background: var(--cta-bg);
  min-height: 40px;
  padding: 8px 16px;
  border-radius: 8px;
  transition: transform 220ms cubic-bezier(0.22, 1, 0.36, 1), opacity 220ms ease-out;
}
.btn:focus-visible { outline: 2px solid #E0784B; outline-offset: 2px; }
@media (prefers-reduced-motion: reduce) {
  .btn { transition: none; }
}
"#;
        let ok = audit_artifact(&DesignAuditInput {
            html: clean_html.into(),
            css: clean_css.into(),
            file: "clean.html".into(),
            ..Default::default()
        });
        assert!(ok.passed, "expected clean artifact to pass: {:?}", ok.findings);
        assert_eq!(ok.blockers, 0);
        assert!(ok.score >= 90, "score={}", ok.score);
        assert_eq!(ok.grade, "A");
    }

    #[test]
    fn audit_path_resolves_companion_css_across_directory() {
        let dir = std::env::temp_dir().join(format!("penelope-audit-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("tokens.css"),
            ":root { --bg: #0E0E11; --fg: #F4F2EE; }\n*, *::before, *::after { box-sizing: border-box; }\n",
        )
        .unwrap();
        fs::write(
            dir.join("card.css"),
            ".card { color: var(--fg); background: var(--bg); padding: 16px; border-radius: 8px; }\n",
        )
        .unwrap();
        let rep = audit_path(&dir, &AuditOptions::default()).unwrap();
        assert!(rep.passed, "{:?}", rep.findings);
        assert_eq!(rep.files_audited.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wds2_spec_compiler_fits_budget_and_rotates_archetypes() {
        let first = compile_design_spec("Build a dark telemetry dashboard for GPU clusters", None, "auto");
        assert!(first.fits_budget, "tokens={}", first.tokens);
        assert!(first.tokens <= DESIGN_SPEC_MAX_TOKENS);
        assert!(first.compact_text.starts_with("[WDS/2 TASK="));

        let long_goal = "design ".repeat(120);
        let clipped = compile_design_spec(&long_goal, None, "3d-web-stage");
        assert!(clipped.fits_budget, "clipped tokens={}", clipped.tokens);
        assert_eq!(clipped.mode, "3d-web-stage");
        assert_eq!(clipped.stage, "tauri_preview_local_server");

        let a1 = pick_next_archetype(&[], Some("dark"));
        let a2 = pick_next_archetype(std::slice::from_ref(&a1.archetype), Some("dark"));
        assert_ne!(a1.archetype, a2.archetype, "anti-mode-collapse must rotate");
    }

    #[test]
    fn a_translucent_fill_is_measured_on_the_page_behind_it() {
        let pair = |css: &str| {
            let p = extract_css_color_pairs(css, &HashMap::new()).pop().unwrap();
            (p.bg_hex.clone(), apca_contrast(&p.fg_hex, &p.bg_hex).abs())
        };
        // Light text on an 11 % light veil over a dark page reads well; before, it was measured on the full light colour.
        let (bg, lc) = pair("body{background:#0E0E11} .nav button:hover{color:#F4F2EE;background:rgba(244,242,238,.11)}");
        assert_eq!(bg, "#272729");
        assert!(lc > 90.0, "{lc}");
        // The same veil on a light page stays a real defect.
        assert!(pair("body{background:#FFFFFF} .x{color:#F4F2EE;background:rgb(0 0 0 / 5%)}").1 < 10.0);
        // Opaque colours and a page without a known background stay as they are.
        assert_eq!(pair("body{background:#0E0E11} .x{color:#FFF;background:#FF0000}").0, "#FF0000");
        assert_eq!(pair(".x{color:#FFF;background:#FF000080}").0, "#FF000080");
        assert_eq!(["#0008", "#00000080", "hsl(0 0% 0% / .5)", "rgba(0,0,0,.25)", "#000", "black"].map(|c| (color_alpha(c) * 100.0).round()), [53.0, 50.0, 50.0, 25.0, 100.0, 100.0]);
    }

    #[test]
    fn blind_defects_warn_without_blocking_and_stay_silent_on_good_pages() {
        let page = |css: &str, body: &str| {
            let html = format!("<!doctype html><html lang=\"en\"><head><meta name=\"viewport\" content=\"width=device-width\"><style>*{{box-sizing:border-box}} {css}</style></head><body><main><h1>T</h1>{body}</main></body></html>");
            blind_defects(&html, &extract_style_tag_css(&html), &extract_script_tag_js(&html), &HashMap::new(), "x.html")
                .into_iter().map(|f| { assert_eq!(f.severity, Severity::Warn); f.rule_id }).collect::<Vec<_>>()
        };
        // Columns without a breakpoint.
        assert_eq!(page(".app{display:grid;grid-template-columns:240px 1fr}", ""), ["LAYOUT_NO_BREAKPOINT"]);
        assert_eq!(page(".k{display:grid;gap:24px;grid-template-columns:repeat(3,1fr)}", ""), ["LAYOUT_NO_BREAKPOINT"]);
        assert_eq!(page(".app{grid-template-columns:240px 1fr} @media (prefers-reduced-motion:reduce){*{transition:none}}", ""), ["LAYOUT_NO_BREAKPOINT"]);
        for ok in [".app{grid-template-columns:240px 1fr} @media (max-width:720px){.app{grid-template-columns:1fr}}",
                   ".k{gap:24px;grid-template-columns:repeat(auto-fit,minmax(240px,1fr))}",
                   ".row{grid-template-columns:24px 1fr auto}", ".seg{gap:2px;grid-template-columns:repeat(3,1fr)}"] {
            assert!(page(ok, "").is_empty(), "{ok}");
        }
        // Figures in a table.
        let table = "<table><tr><td>Oven</td><td>3.2</td><td>€1</td></tr><tr><td>Car</td><td><b>9</b></td><td>12</td></tr></table>";
        assert_eq!(page("", table), ["TYPO_NO_TABULAR_NUMS"]);
        assert!(page("td{font-variant-numeric:tabular-nums}", table).is_empty());
        assert!(page("", "<table><tr><td>Mon</td><td>7 to 12</td></tr></table>").is_empty(), "a short table of hours is no data table");
        // Drawings.
        let loaf = r##"<svg viewBox="0 0 400 300"><ellipse fill="#c84"/><ellipse fill="#a62"/><path fill="#e9b" d="M0 0"/><path fill="#fff" d="M1 1"/><path fill="#321" d="M2 2"/></svg>"##;
        assert_eq!(page("", loaf), ["SLOP_CLIPART_SVG"]);
        assert!(page("", &loaf.replace("</svg>", "<text>kWh</text></svg>")).is_empty(), "a labelled chart");
        assert_eq!(page("", "<svg width=\"800\" height=\"300\"><path d=\"M0 0\"/></svg>"), ["LAYOUT_SVG_NO_VIEWBOX"]);
        assert!(page("", "<svg width=\"24\" height=\"24\"><path d=\"M0 0\"/></svg>").is_empty());
        // CSS shorter than the page on purpose: a fragment is no page.
        assert!(blind_defects("<div></div>", ".a{grid-template-columns:240px 1fr}", "", &HashMap::new(), "a").is_empty());
    }

    #[test]
    fn domain_and_explicit_polarity_route_the_archetype() {
        assert_eq!(detect_domain("Website für eine Bäckerei im Dorf"), "craft-hospitality");
        assert_eq!(detect_domain("energy dashboard for grid load"), "telemetry-dashboard");
        assert_eq!(detect_domain("settings page for the app"), "desktop-settings");
        assert_eq!(detect_domain("poem about rivers"), "general");
        assert_eq!(explicit_polarity("eine helle Seite"), Some("light"));
        assert_eq!(explicit_polarity("dark mode please"), Some("dark"));
        assert_eq!(explicit_polarity("no preference"), None);

        let bakery = compile_design_spec("Landing page for a village bakery", None, "auto");
        assert_eq!(bakery.archetype, "warm-atelier");
        assert_eq!(bakery.spec["tokens"]["pol"], "light");
        for part in ["clip-art", "390px", "Design directly in one clean pass — do not loop", "no browser or screenshots", "tabular-nums", "exactly 1 dominant", "textarea 100%", "Signature:"] {
            assert!(bakery.compact_text.contains(part), "{part} is missing: {}", bakery.compact_text);
        }
        assert!(compile_design_spec("energy dashboard", None, "auto").compact_text.contains("translucent fill"));
        // The palettes the brief hands out pass the gate that checks the page: every ink on every surface.
        for a in ARCHETYPES {
            for (ink, surface) in a.inks.iter().flat_map(|i| a.surfaces.iter().map(move |s| (i, s))) {
                assert!(apca_contrast(ink, surface).abs() >= 60.0, "{}: {ink} on {surface}", a.id);
            }
            assert!(apca_contrast(a.cta_fg, a.cta_bg).abs() >= 60.0, "{}", a.id);
        }
        // Rotation and a dark taste memory never turn a bakery dark; an explicit wish does.
        let mut mem = default_taste_memory("default");
        mem.polarity = "dark".into();
        for _ in 0..8 {
            let s = compile_design_spec("Landing page for a village bakery", Some(&mem), "auto");
            assert_eq!(s.spec["tokens"]["pol"], "light", "{}", s.archetype);
            mem.archetype_history.push(s.archetype);
        }
        mem.polarity = "light".into();
        let dark = compile_design_spec("Dark mode landing page for a bakery", Some(&mem), "auto");
        assert_eq!(dark.spec["tokens"]["pol"], "dark");
        // Surfaces and inks belong to the same polarity.
        assert_eq!(hex_is_dark(dark.spec["tokens"]["bg"][0].as_str().unwrap()), Some(true));
        assert_eq!(hex_is_dark(dark.spec["tokens"]["fg"][0].as_str().unwrap()), Some(false));

        // Every archetype, mode and domain stays in the budget.
        for goal in ["bakery", "energy dashboard", "settings page", "landing page", "todo"] {
            for mode in ["app-ui", "3d-web-stage", "scroll-editorial"] {
                let mut m = default_taste_memory("default");
                for _ in 0..ARCHETYPES.len() {
                    for pol in ["", "dark mode ", "light mode "] {
                        let s = compile_design_spec(&format!("{pol}{goal} {}", "with many words ".repeat(9)), Some(&m), mode);
                        assert!(s.fits_budget && s.tokens <= 280, "{} {goal} {mode}: {}", s.archetype, s.tokens);
                        m.archetype_history.push(s.archetype);
                    }
                }
            }
        }
        assert_eq!(explicit_polarity("dark mode first, light mode later"), Some("dark"));
        assert_eq!(explicit_polarity("a light touch of colour"), None);
        assert_eq!(explicit_polarity("kein dark mode"), None);
        assert_eq!(explicit_polarity("on a white background"), Some("light"));
        assert_eq!(detect_domain("admin dashboard of a hotel"), "telemetry-dashboard");
        assert_eq!(detect_domain("landing page for a studio"), "editorial-landing");

        let light_wish = pick_archetype_for(&[], Some("dark"), "general", true);
        let forced = pick_archetype_for(&[], Some("light"), "general", true);
        assert_eq!(light_wish.polarity, "dark");
        assert_eq!(forced.polarity, "light");

        assert_eq!(hex_is_dark("#0E0E11"), Some(true));
        assert_eq!(hex_is_dark("#F7F5F0"), Some(false));
        assert_eq!(hex_is_dark("nope"), None);
    }

    #[test]
    fn a_goal_that_asks_for_dark_wins_over_a_light_taste() {
        let taste = TasteMemory { polarity: "light".into(), ..default_taste_memory("t") };
        for (goal, want) in [("settings page, dark mode first", "dark"), ("Eine dunkle Übersicht", "dark"), ("a lightweight page for a bakery", "light")] {
            let s = compile_design_spec(goal, Some(&taste), "auto");
            let arch = ARCHETYPES.iter().find(|a| a.id == s.archetype).unwrap();
            assert_eq!((s.spec["tokens"]["pol"].as_str(), arch.polarity), (Some(want), want), "{goal}");
        }
        assert_eq!(parse_font_size_px("clamp(2rem, 5vw, 4rem)"), Some(64.0));
    }

    #[test]
    fn taste_memory_persists_atomically_and_bradley_terry_converges() {
        let (ctx, dir) = temp_ctx("taste");
        let m1 = record_taste_decision(
            &ctx,
            "web-app",
            TasteDecisionInput {
                archetype: Some("obsidian-precision".into()),
                polarity: Some("dark".into()),
                liked: true,
                avoided: Some("pill-999px".into()),
                comparison: Some(TasteComparison {
                    a: "obsidian-precision".into(),
                    b: "warm-atelier".into(),
                    winner: "a".into(),
                    weight: None,
                    prob_a: None,
                }),
                note: "sharp monochrome contrast".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(m1.project_id, "web-app");
        assert_eq!(m1.decisions.len(), 1);
        assert_eq!(m1.comparisons.len(), 1);
        assert!(taste_memory_path(&ctx).exists());

        let loaded = load_taste_memory(&ctx, "web-app");
        assert_eq!(loaded.preferred_archetypes, vec!["obsidian-precision"]);
        assert_eq!(loaded.avoided_patterns, vec!["pill-999px"]);

        let bt = bradley_terry_rank(
            &[
                TasteComparison {
                    a: "obsidian-precision".into(),
                    b: "warm-atelier".into(),
                    winner: "a".into(),
                    weight: None,
                    prob_a: None,
                },
                TasteComparison {
                    a: "obsidian-precision".into(),
                    b: "technical-blueprint".into(),
                    winner: "a".into(),
                    weight: None,
                    prob_a: None,
                },
                TasteComparison {
                    a: "warm-atelier".into(),
                    b: "technical-blueprint".into(),
                    winner: "a".into(),
                    weight: None,
                    prob_a: None,
                },
            ],
            &[],
        );
        assert_eq!(bt.ranking[0].id, "obsidian-precision");
        assert_eq!(bt.ranking[1].id, "warm-atelier");
        assert_eq!(bt.ranking[2].id, "technical-blueprint");
        assert!(bt.ranking[0].elo > bt.ranking[1].elo);

        let reset = reset_taste_memory(&ctx, "web-app").unwrap();
        assert!(reset.decisions.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_path_gate_and_critique_plan_cover_viewports() {
        assert!(is_ui_artifact_path("src/App.tsx"));
        assert!(is_ui_artifact_path("public/index.html"));
        assert!(is_ui_artifact_path("styles/theme.css"));
        assert!(!is_ui_artifact_path("core/src/main.rs"));
        assert!(!is_ui_artifact_path("scripts/train.py"));
        assert!(!is_ui_artifact_path("README.md"));

        let rep = audit_artifact(&DesignAuditInput {
            css: ".btn { border-radius: 999px; }".into(),
            file: "ui/styles.css".into(),
            ..Default::default()
        });
        let plan = build_visual_critique_plan("ui/styles.css", Some("http://127.0.0.1:4173"), &rep);
        assert!(!plan.audit_passed);
        assert_eq!(plan.viewports.len(), 2);
        assert_eq!((plan.viewports[0].width, plan.viewports[0].height), (1440, 900));
        assert_eq!((plan.viewports[1].width, plan.viewports[1].height), (390, 844));
        assert!(!plan.patches.is_empty());
        assert!(!plan.screencodec_steps.is_empty());
    }
}
