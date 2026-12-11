use std::ops::Range;
use std::rc::Rc;

use barsql_sql::lang;
use gpui_kit::component::input::EditorState;
use gpui_kit::component::{ActiveTheme, RopeExt};
use gpui_kit::*;

use super::QueryTab;
use crate::theme;

// The run glyphs' column, this far into the gutter, so a hovered glyph's square lines up with the Run button above.
pub(super) const GLYPH_INSET: Pixels = px(3.);

// The run glyphs' column width. It grows with the editor's text.
pub(super) fn glyph_strip(cx: &App) -> Pixels {
    px((theme::editor_font_size(cx) * 1.25).round())
}

// GPUI Kit keeps room for three digits of line numbers, right-aligned, so a shorter count leaves some of it empty.
// The strip it reserves for the glyphs gives that back, so the numbers start just after the glyphs at any count.
pub(super) fn sync_glyph_strip(editor: &Entity<EditorState>, window: &Window, cx: &mut App) {
    let digits = editor.read(cx).text().lines_len().max(1).ilog10() as usize + 1;
    let text_system = window.text_system();
    let font_id = text_system.resolve_font(&font(cx.theme().mono_font_family.clone()));
    let size = px(theme::editor_font_size(cx));
    let digit = ('0'..='9').map(|d| text_system.layout_width(font_id, size, d)).fold(px(0.), Pixels::max);
    let strip = (GLYPH_INSET + glyph_strip(cx) - digit * 3usize.saturating_sub(digits) as f32).max(px(0.));
    editor.update(cx, |state, cx| state.set_gutter_decorations_width(strip, cx));
}

pub(super) fn run_lines_of(sql: &str, driver: &barsql_core::DriverType) -> Rc<[usize]> {
    let spans = lang::statement_spans(sql, Some(driver));
    let mut lines: Vec<usize> = spans.iter(sql).map(|s| s.run_line).collect();
    lines.dedup();
    lines.into()
}

// The run lines on the editor's laid-out rows, which are zero-based.
pub(super) fn visible_run_lines(lines: &[usize], rows: Range<usize>) -> &[usize] {
    let (start, end) = (lines.partition_point(|&l| l <= rows.start), lines.partition_point(|&l| l <= rows.end));
    &lines[start..end.max(start)]
}

impl QueryTab {
    // A glyph sits in the gutter's strip before the line numbers, on the line where its statement's code starts. The
    // editor comes first in the tree, so its prepaint has laid out this frame's lines.
    pub(super) fn run_glyphs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let editor = self.editor.clone();
        let tab = cx.entity().downgrade();
        let running = self.running.is_some();
        let run_lines = self.run_lines.clone();
        let accent = cx.theme().primary;
        let (mono, font_size) = (font(cx.theme().mono_font_family.clone()), px(theme::editor_font_size(cx)));
        let width = glyph_strip(cx);
        canvas(
            move |bounds, window, cx| {
                let state = editor.read(cx);
                let line_height = state.line_height()?;
                // The capitals' height, and their baseline's offset in a row, as GPUI places a line's text.
                let text_system = window.text_system();
                let font_id = text_system.resolve_font(&mono);
                let (ascent, descent) =
                    (text_system.ascent(font_id, font_size), text_system.descent(font_id, font_size).abs());
                let caps = ((line_height - ascent - descent) / 2. + ascent, text_system.cap_height(font_id, font_size));
                let left = state.input_bounds().left() + GLYPH_INSET;
                let strip = Bounds::from_corners(point(left, bounds.top()), point(left + width, bounds.bottom()));
                let text = state.text();
                let mut glyphs: Vec<(usize, Bounds<Pixels>)> = Vec::new();
                for &line in visible_run_lines(&run_lines, state.visible_row_range()?) {
                    let start = text.line_start_offset(line - 1);
                    let Some(at) = state.range_to_bounds(&(start..start)) else { continue };
                    let row = Bounds::new(point(strip.left(), at.top()), size(width, line_height));
                    if row.bottom() > bounds.top() && row.top() < bounds.bottom() {
                        glyphs.push((line, row));
                    }
                }
                Some((window.insert_hitbox(strip, HitboxBehavior::Normal), glyphs, caps))
            },
            move |bounds, prepaint, window, _| {
                let Some((hitbox, glyphs, caps)) = prepaint else { return };
                let hovered = (!running && hitbox.is_hovered(window))
                    .then(|| glyphs.iter().position(|(_, row)| row.contains(&window.mouse_position())))
                    .flatten();
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for (ix, (_, row)) in glyphs.iter().enumerate() {
                        let hover = hovered == Some(ix);
                        let opacity = if running {
                            0.2
                        } else if hover {
                            1.
                        } else {
                            0.6
                        };
                        let hover = hover.then(|| accent.opacity(0.16));
                        paint_run_glyph(*row, caps, accent.opacity(opacity), hover, window);
                    }
                });
                if hovered.is_some() {
                    window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
                }
                let (lines, move_hitbox) = (glyphs.clone(), hitbox.clone());
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                    if !phase.bubble() {
                        return;
                    }
                    let now = (!running && move_hitbox.is_hovered(window))
                        .then(|| lines.iter().position(|(_, rect)| rect.contains(&event.position)))
                        .flatten();
                    if now != hovered {
                        window.refresh();
                    }
                });
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if !phase.bubble() || event.button != MouseButton::Left || running || !hitbox.is_hovered(window) {
                        return;
                    }
                    if let Some(&(line, _)) = glyphs.iter().find(|(_, rect)| rect.contains(&event.position)) {
                        cx.stop_propagation();
                        let _ = tab.update(cx, |tab, cx| tab.run_line(line, window, cx));
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }
}

// A play triangle with rounded corners, centred in its row of the strip and on the line's capitals, on a faint square
// while hovered. `caps` is their baseline's offset in the row and their height. It's placed in device pixels, as text
// is: GPUI rounds a baseline to the nearest one, halves toward zero.
fn paint_run_glyph(row: Bounds<Pixels>, caps: (Pixels, Pixels), color: Hsla, hover: Option<Hsla>, window: &mut Window) {
    let scale = window.scale_factor();
    let (device, logical) = (|value: Pixels| f32::from(value) * scale, |value: f32| px(value / scale));
    let baseline = (device(row.top() + caps.0) - 0.5).ceil();
    let height = device(row.size.height * 0.4).round();
    let width = (height * 0.9).round();
    let top = (baseline - device(caps.1) / 2. - height / 2.).round();
    // The square is whole pixels, so its edges stay sharp. Of the room the triangle leaves across it, the odd pixel
    // goes before the base, as the tip's side looks emptier.
    let pad = (3. * scale).round();
    let side = height + 2. * pad;
    let back_left = (device(row.center().x) - side / 2.).round();
    let left = back_left + ((side - width) / 2.).ceil();
    if let Some(hover) = hover {
        let back = Bounds::new(point(logical(back_left), logical(top - pad)), size(logical(side), logical(side)));
        window.paint_quad(fill(back, hover).corner_radii(px(4.)));
    }
    let (left, right, top, bottom) = (logical(left), logical(left + width), logical(top), logical(top + height));
    let middle = (top + bottom) / 2.;
    let corners = [point(left, top), point(right, middle), point(left, bottom)];
    if let Ok(path) = rounded_triangle(corners, f32::from(bottom - top) * 0.18).build() {
        window.paint_path(path, color);
    }
}

// One fill, so a translucent color stays even where the rounded corners meet the sides.
fn rounded_triangle(corners: [Point<Pixels>; 3], radius: f32) -> PathBuilder {
    let at = |p: Point<Pixels>| (f32::from(p.x), f32::from(p.y));
    let toward = |(x, y): (f32, f32), (to_x, to_y): (f32, f32)| {
        let t = (radius / (to_x - x).hypot(to_y - y)).min(0.5);
        point(px(x + (to_x - x) * t), px(y + (to_y - y) * t))
    };
    let mut path = PathBuilder::fill();
    for ix in 0..3 {
        let (prev, corner, next) = (at(corners[(ix + 2) % 3]), at(corners[ix]), at(corners[(ix + 1) % 3]));
        if ix == 0 {
            path.move_to(toward(corner, prev));
        } else {
            path.line_to(toward(corner, prev));
        }
        path.curve_to(toward(corner, next), corners[ix]);
    }
    path.close();
    path
}
