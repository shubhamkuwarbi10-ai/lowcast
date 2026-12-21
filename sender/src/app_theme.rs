//! Look of the window app: flat (square corners, no shadows), an indigo-to-cyan accent,
//! one colour per device type, and the app icon (drawn in code, so there is no image
//! file to keep in step).

use eframe::egui::{self, Color32, CornerRadius, Shadow, Stroke, Theme, Visuals};

pub const ACCENT: Color32 = Color32::from_rgb(0x54, 0x68, 0xFF);
pub const ACCENT2: Color32 = Color32::from_rgb(0x22, 0xC3, 0xE6);
pub const GOOD: Color32 = Color32::from_rgb(0x2E, 0xC2, 0x7E);
pub const OKAY: Color32 = Color32::from_rgb(0x9A, 0xCD, 0x32);
pub const WARN: Color32 = Color32::from_rgb(0xF5, 0xA5, 0x24);
pub const BAD: Color32 = Color32::from_rgb(0xF2, 0x54, 0x5B);
pub const VIOLET: Color32 = Color32::from_rgb(0x8B, 0x5C, 0xF6);

/// Badge colour for a device type.
pub fn kind_color(kind: &str) -> Color32 {
    match kind {
        "tv" => ACCENT,
        "phone" => Color32::from_rgb(0x14, 0xB8, 0xA6),
        "tablet" => WARN,
        "pc" => VIOLET,
        _ => Color32::from_rgb(0x64, 0x74, 0x8B),
    }
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()), f(a.a(), b.a()))
}

pub fn apply(ctx: &egui::Context) {
    ctx.style_mut_of(Theme::Dark, |s| colors(&mut s.visuals, true));
    ctx.style_mut_of(Theme::Light, |s| colors(&mut s.visuals, false));
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.18;
        let v = &mut s.visuals;
        v.window_corner_radius = CornerRadius::ZERO;
        v.menu_corner_radius = CornerRadius::ZERO;
        v.window_shadow = Shadow::NONE;
        v.popup_shadow = Shadow::NONE;
        v.slider_trailing_fill = true;
        let w = &mut v.widgets;
        for wv in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            wv.corner_radius = CornerRadius::ZERO;
            wv.expansion = 0.0;
        }
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}

fn colors(v: &mut Visuals, dark: bool) {
    let rgb = Color32::from_rgb;
    let (panel, deep, faint, idle, hover, line, text) = if dark {
        (rgb(0x13, 0x15, 0x1D), rgb(0x0C, 0x0E, 0x14), rgb(0x1A, 0x1D, 0x28), rgb(0x24, 0x28, 0x37), rgb(0x2E, 0x34, 0x4A), rgb(0x2A, 0x2E, 0x3D), rgb(0xD5, 0xDA, 0xE6))
    } else {
        (rgb(0xF6, 0xF7, 0xFB), rgb(0xFF, 0xFF, 0xFF), rgb(0xEE, 0xF0, 0xF7), rgb(0xE4, 0xE7, 0xF1), rgb(0xD8, 0xDE, 0xF2), rgb(0xD5, 0xD9, 0xE6), rgb(0x1E, 0x22, 0x30))
    };
    v.panel_fill = panel;
    v.window_fill = panel;
    v.extreme_bg_color = deep;
    v.faint_bg_color = faint;
    v.hyperlink_color = if dark { ACCENT2 } else { ACCENT };
    v.warn_fg_color = WARN;
    v.error_fg_color = BAD;
    v.selection.bg_fill = if dark { ACCENT } else { mix(ACCENT, Color32::WHITE, 0.25) };
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = panel;
    w.noninteractive.weak_bg_fill = panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0, line);
    w.noninteractive.fg_stroke = Stroke::new(1.0, mix(text, panel, 0.12));
    for (wv, fill) in [(&mut w.inactive, idle), (&mut w.hovered, hover), (&mut w.open, hover)] {
        wv.bg_fill = fill;
        wv.weak_bg_fill = fill;
        wv.fg_stroke = Stroke::new(1.0, text);
    }
    w.inactive.bg_stroke = Stroke::NONE;
    w.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    w.open.bg_stroke = Stroke::new(1.0, ACCENT);
    // egui draws "strong" text in the active colour, so it must read on the panel too:
    // white on a full accent in the dark theme, dark text on a lighter accent in light.
    let (active_fill, strong) = if dark { (ACCENT, Color32::WHITE) } else { (mix(ACCENT, Color32::WHITE, 0.55), rgb(0x0B, 0x0E, 0x18)) };
    w.active.bg_fill = active_fill;
    w.active.weak_bg_fill = active_fill;
    w.active.bg_stroke = Stroke::new(1.0, ACCENT);
    w.active.fg_stroke = Stroke::new(1.5, strong);
    v.window_stroke = Stroke::new(1.0, line);
}

/// A section title with a short accent bar in front.
pub fn heading(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(4.0, 20.0), egui::Sense::hover());
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(r.left_top(), ACCENT2);
        mesh.colored_vertex(r.right_top(), ACCENT2);
        mesh.colored_vertex(r.right_bottom(), ACCENT);
        mesh.colored_vertex(r.left_bottom(), ACCENT);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));
        ui.heading(text);
    });
}

/// A thin indigo-to-cyan strip, used under the title bar.
pub fn gradient_strip(ui: &egui::Ui, rect: egui::Rect) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), ACCENT);
    mesh.colored_vertex(rect.right_top(), ACCENT2);
    mesh.colored_vertex(rect.right_bottom(), ACCENT2);
    mesh.colored_vertex(rect.left_bottom(), ACCENT);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(egui::Shape::mesh(mesh));
}

// ---------- icon ----------

/// The app icon as RGBA: a square indigo-to-cyan tile with a white screen outline and
/// cast waves in its lower-left corner. 4×4 supersampled for smooth edges.
pub fn icon_rgba(size: u32) -> Vec<u8> {
    let n = size as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let white = |x: f32, y: f32| -> bool {
        // Screen frame, open at the lower left where the waves are.
        let (l, t, r, b, th) = (0.16, 0.20, 0.84, 0.72, 0.065);
        let in_outer = x >= l && x <= r && y >= t && y <= b;
        let in_inner = x > l + th && x < r - th && y > t + th && y < b - th;
        let gap = x < 0.52 && y > 0.40;
        if in_outer && !in_inner && !gap {
            return true;
        }
        // Waves around (0.16, 0.84): a dot and two quarter rings.
        let (dx, dy) = (x - 0.16, y - 0.84);
        if dx < -0.01 || dy > 0.01 {
            return false;
        }
        let d = (dx * dx + dy * dy).sqrt();
        d < 0.075 || (0.15..0.215).contains(&d) || (0.29..0.355).contains(&d)
    };
    for py in 0..size {
        for px in 0..size {
            let mut cover = 0.0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (px as f32 + (sx as f32 + 0.5) / 4.0) / n;
                    let y = (py as f32 + (sy as f32 + 0.5) / 4.0) / n;
                    cover += white(x, y) as u8 as f32 / 16.0;
                }
            }
            let g = mix(ACCENT, ACCENT2, (px + py) as f32 / (2.0 * n));
            let c = mix(g, Color32::WHITE, cover);
            out.extend_from_slice(&[c.r(), c.g(), c.b(), 255]);
        }
    }
    out
}

pub fn icon() -> egui::IconData {
    egui::IconData { rgba: icon_rgba(64), width: 64, height: 64 }
}

/// A Windows .ico (16, 32, 48 and 256 px, 32-bit) for shortcuts. The .exe itself has no
/// icon resource because that needs the Windows SDK's resource compiler at build time.
pub fn ico_file() -> Vec<u8> {
    let sizes = [16u32, 32, 48, 256];
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let rgba = icon_rgba(s);
            let mask_row = s.div_ceil(32) * 4;
            let mut b = Vec::new();
            // BITMAPINFOHEADER; height counts the colour rows and the mask rows.
            for v in [40u32, s, s * 2] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&32u16.to_le_bytes());
            for v in [0u32, s * s * 4 + mask_row * s, 0, 0, 0, 0] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            for y in (0..s).rev() {
                for x in 0..s {
                    let i = ((y * s + x) * 4) as usize;
                    b.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
                }
            }
            b.extend(std::iter::repeat_n(0u8, (mask_row * s) as usize));
            b
        })
        .collect();
    let mut f = Vec::new();
    f.extend_from_slice(&[0, 0, 1, 0]);
    f.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, img) in sizes.iter().zip(&images) {
        let d = if *s >= 256 { 0 } else { *s as u8 };
        f.extend_from_slice(&[d, d, 0, 0]);
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&(img.len() as u32).to_le_bytes());
        f.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        f.extend(img);
    }
    f
}
