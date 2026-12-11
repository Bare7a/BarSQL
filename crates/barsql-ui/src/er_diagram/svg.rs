// The diagram as a standalone SVG, from the canvas' layout.

use std::fmt::Write as _;

use barsql_core::SqlDialect;
use barsql_sql::display_type;
use gpui_kit::{Hsla, Rgba};

use super::layout::{BODY_PAD, BOX_W, ErTable, HEADER_H, Layout, ROW_H, Spot};
use super::link::Link;

// One rem at the default zoom, and the margin around the diagram, in px.
pub(crate) const REM: f32 = 13.;
pub(crate) const MARGIN: f32 = 24.;
pub(crate) const FONT: &str = "Inter, -apple-system, 'Segoe UI', sans-serif";

pub struct Palette {
    pub background: Hsla,
    pub header: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub key: Hsla,
    pub link: Hsla,
    pub edge: Hsla,
}

pub struct Look<'a> {
    pub palette: Palette,
    // Key, link, table and view.
    pub icons: [&'a str; 4],
    // A text's width in px at a size, semibold or not.
    pub measure: &'a dyn Fn(&str, f32, bool) -> f32,
}

pub fn render(
    tables: &[ErTable],
    layout: &Layout,
    keys_only: bool,
    dialect: Option<SqlDialect>,
    look: &Look,
    rows: impl Fn(&str) -> Option<String>,
) -> String {
    let palette = &look.palette;
    let fit = |text: &str, room: f32, size: f32, bold: bool| fit(text, room, size, bold, look.measure);
    let icons: Vec<_> = ["key", "link", "table", "view"].into_iter().zip(look.icons).collect();
    document((layout.width, layout.height), &icons, palette.background, |out| {
        edges(out, layout, palette);
        for (ix, (table, at)) in tables.iter().zip(&layout.boxes).enumerate() {
            let (x, y, w, h) = (at.x * REM, at.y * REM, BOX_W * REM, at.h * REM);
            let (pad, gap, header, side) = (0.615 * REM, 0.462 * REM, HEADER_H * REM, 0.923 * REM);
            let shell = Frame {
                id: format!("box{ix}"),
                at: (x, y, w, h),
                header,
                fill: palette.background,
                header_fill: palette.header,
                border: palette.border,
                rounded: true,
                divider: true,
                dashed: table.view,
            };
            frame(out, &shell, |out| {
                let middle = y + header / 2. + 4.;
                let (kind, color) = if table.view { ("view", palette.link) } else { ("table", palette.muted) };
                icon(out, kind, (x + pad, y + (header - side) / 2.), side, color);
                let estimate = rows(&table.name);
                let estimate_w = estimate.as_deref().map_or(0., |rows| (look.measure)(rows, 11., false) + gap);
                let name = fit(&table.name, w - pad * 2. - side - gap - estimate_w, 12., true);
                text(out, x + pad + side + gap, middle, 12., palette.text, r#" font-weight="600""#, &name);
                if let Some(rows) = estimate {
                    text(out, x + w - pad, middle, 11., palette.muted, r#" text-anchor="end""#, &rows);
                }
                for (row, column) in table.shown(keys_only).iter().enumerate() {
                    let top = y + header + (BODY_PAD + ROW_H * row as f32) * REM;
                    let base = top + ROW_H * REM / 2. + 4.;
                    let kind = match (column.is_primary, column.is_foreign) {
                        (true, _) => Some(("key", palette.key)),
                        (false, true) => Some(("link", palette.link)),
                        _ => None,
                    };
                    if let Some((id, color)) = kind {
                        icon(out, id, (x + pad, top + (ROW_H * REM - side) / 2.), side, color);
                    }
                    let type_name = fit(&display_type(dialect, &column.data_type), 6.154 * REM, 11., false);
                    let type_w = (look.measure)(&type_name, 11., false);
                    let name_room = w - pad * 2. - side - gap * 2. - type_w;
                    let name = fit(&column.name, name_room, 12., false);
                    text(out, x + pad + side + gap, base, 12., palette.text, "", &name);
                    text(out, x + w - pad, base, 11., palette.muted, r#" text-anchor="end""#, &type_name);
                }
            });
        }
    })
}

// The document around `body`: size in rems, Lucide `icons` as (id, file) symbols, and the background.
pub(crate) fn document(
    size: (f32, f32),
    icons: &[(&str, &str)],
    background: Hsla,
    body: impl FnOnce(&mut String),
) -> String {
    let (width, height) = (size.0 * REM + MARGIN * 2., size.1 * REM + MARGIN * 2.);
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width:.0}" height="{height:.0}" viewBox="0 0 {width:.0} {height:.0}" font-family="{FONT}">"#
    );
    out.push_str("<defs>");
    for (id, icon) in icons {
        let _ = write!(
            out,
            r#"<symbol id="{id}" viewBox="0 0 24 24"><g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{}</g></symbol>"#,
            inner(icon)
        );
    }
    out.push_str("</defs>");
    let _ = write!(out, r#"<rect width="100%" height="100%" {}/>"#, paint("fill", background));
    let _ = write!(out, r#"<g transform="translate({MARGIN} {MARGIN})">"#);
    body(&mut out);
    out.push_str("</g></svg>\n");
    out
}

// A box in px, with its header band, clip and border.
pub(crate) struct Frame {
    pub id: String,
    pub at: (f32, f32, f32, f32),
    pub header: f32,
    pub fill: Hsla,
    pub header_fill: Hsla,
    pub border: Hsla,
    // A rounded fill and header path, or square ones left to the clip.
    pub rounded: bool,
    pub divider: bool,
    pub dashed: bool,
}

// Draws `frame` with `content` inside its clip, under the border.
pub(crate) fn frame(out: &mut String, frame: &Frame, content: impl FnOnce(&mut String)) {
    let Frame { ref id, at: (x, y, w, h), header, .. } = *frame;
    // Clipped like the canvas' box.
    let _ = write!(
        out,
        r#"<clipPath id="{id}"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="6"/></clipPath><g clip-path="url(#{id})">"#
    );
    let fill = paint("fill", frame.fill);
    let header_fill = paint("fill", frame.header_fill);
    if frame.rounded {
        let _ = write!(out, r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="6" {fill}/>"#);
        let _ = write!(
            out,
            r#"<path d="M{x} {} a6 6 0 0 1 6 -6 h{} a6 6 0 0 1 6 6 v{} h{} z" {header_fill}/>"#,
            y + 6.,
            w - 12.,
            header - 6.,
            -w
        );
    } else {
        let _ = write!(out, r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" {fill}/>"#);
        let _ = write!(out, r#"<rect x="{x}" y="{y}" width="{w}" height="{header}" {header_fill}/>"#);
    }
    if frame.divider {
        let _ = write!(
            out,
            r#"<line x1="{x}" y1="{}" x2="{}" y2="{}" {}/>"#,
            y + header,
            x + w,
            y + header,
            paint("stroke", frame.border)
        );
    }
    content(out);
    out.push_str("</g>");
    // GPUI draws a box's border inside it, over what it holds.
    let _ = write!(
        out,
        r#"<rect x="{}" y="{}" width="{}" height="{}" rx="5.5" fill="none" {}{}/>"#,
        x + 0.5,
        y + 0.5,
        w - 1.,
        h - 1.,
        paint("stroke", frame.border),
        if frame.dashed { r#" stroke-dasharray="4 3""# } else { "" }
    );
}

// `extra` holds attributes that go between the size and the fill, each with a leading space.
pub(crate) fn text(out: &mut String, x: f32, base: f32, size: f32, color: Hsla, extra: &str, body: &str) {
    let _ = write!(
        out,
        r#"<text x="{x}" y="{base}" font-size="{size}"{extra} {}>{}</text>"#,
        paint("fill", color),
        escape(body)
    );
}

pub(crate) fn icon(out: &mut String, id: &str, (x, y): (f32, f32), side: f32, color: Hsla) {
    let _ =
        write!(out, r##"<use href="#{id}" x="{x}" y="{y}" width="{side}" height="{side}" color="{}"/>"##, hex(color));
}

fn edges(out: &mut String, layout: &Layout, palette: &Palette) {
    for edge in &layout.edges {
        link(out, &layout.path(edge), palette.edge);
    }
}

// A line and its ends, as the canvas draws them unlit.
pub(crate) fn link(out: &mut String, link: &Link, color: Hsla) {
    let p = |(x, y): Spot| format!("{} {}", x * REM, y * REM);
    let [start, c1, c2, end] = link.curve;
    let mut d = format!("M{} L{} C{} {} {} L{}", p(link.from), p(start), p(c1), p(c2), p(end), p(link.to));
    let (strokes, heads) = link.ends(false);
    for (start, end) in strokes {
        let _ = write!(d, " M{} L{}", p(start), p(end));
    }
    let _ = write!(out, r#"<path d="{d}" fill="none" stroke-width="1.5" {}/>"#, paint("stroke", color));
    for [tip, left, right] in heads {
        let _ = write!(out, r#"<path d="M{} L{} L{} Z" {}/>"#, p(tip), p(left), p(right), paint("fill", color));
    }
}

// Cut to `room` px with an ellipsis, as the canvas truncates.
pub(crate) fn fit(text: &str, room: f32, size: f32, bold: bool, measure: &dyn Fn(&str, f32, bool) -> f32) -> String {
    if measure(text, size, bold) <= room {
        return text.to_string();
    }
    let mut width = measure("…", size, bold);
    let mut cut = String::new();
    for ch in text.chars() {
        width += measure(ch.encode_utf8(&mut [0; 4]), size, bold);
        if width > room {
            break;
        }
        cut.push(ch);
    }
    cut + "…"
}

// What a Lucide file holds inside its <svg> element.
pub(crate) fn inner(icon: &str) -> &str {
    let start = icon.find('>').map_or(0, |ix| ix + 1);
    let end = icon.rfind("</svg>").unwrap_or(icon.len());
    icon.get(start..end).unwrap_or_default()
}

// SVG 1.1 has no #rrggbbaa, so alpha goes in its own attribute.
pub(crate) fn paint(attribute: &str, color: Hsla) -> String {
    let alpha = color.to_rgb().a;
    match alpha < 1. {
        true => format!(r#"{attribute}="{}" {attribute}-opacity="{alpha:.2}""#, hex(color)),
        false => format!(r#"{attribute}="{}""#, hex(color)),
    }
}

pub(crate) fn hex(color: Hsla) -> String {
    let Rgba { r, g, b, .. } = color.to_rgb();
    let byte = |v: f32| (v * 255.).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))
}

pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use barsql_core::ColumnInfo;
    use gpui_kit::hsla;

    use super::*;
    use crate::er_diagram::layout::arrange;

    fn column(name: &str, primary: bool, foreign: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "integer".into(),
            is_primary: primary,
            is_foreign: !foreign.is_empty(),
            foreign_table: foreign.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_svg_draws_each_table_its_keys_and_their_lines() {
        let long = "a_column_name_far_too_long_to_fit_in_the_box";
        let tables = vec![
            ErTable::new("users".into(), vec![column("id", true, "")]),
            ErTable::new("posts".into(), vec![column("id", true, ""), column("author_id", false, "users")]),
            ErTable::new("notes".into(), vec![column(long, false, "")]),
        ];
        let layout = arrange(&tables, false);
        let gray = hsla(0., 0., 0.5, 1.);
        let palette = Palette {
            background: gray,
            header: gray,
            border: gray,
            text: gray,
            muted: gray,
            key: gray,
            link: gray,
            edge: gray.opacity(0.6),
        };
        let icon = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M1 1"/></svg>"#;
        let measure = |text: &str, size: f32, _: bool| text.chars().count() as f32 * size * 0.6;
        let look = Look { palette, icons: [icon; 4], measure: &measure };
        let rows = |table: &str| (table == "posts").then(|| "1.2k".to_string());
        let svg = render(&tables, &layout, false, None, &look, rows);
        assert!(svg.starts_with("<svg") && svg.ends_with("</svg>\n"));
        for text in [">users</text>", ">posts</text>", ">author_id</text>", ">1.2k</text>", ">integer</text>"] {
            assert!(svg.contains(text), "{text}");
        }
        assert!(!svg.contains(long) && svg.contains("a_column_name_far…</text>"), "cut to the box");
        assert_eq!(svg.matches(r##"href="#key""##).count(), 2);
        assert_eq!(svg.matches(r##"href="#link""##).count(), 1);
        assert_eq!(svg.matches(r##"href="#table""##).count(), 3, "an icon in each header");
        assert_eq!(svg.matches(" C").count(), 1, "one line for one key");
        assert!(svg.contains(r#"<path d="M1 1"/>"#), "icons keep their own paths");
        assert!(svg.contains(r##"stroke="#808080" stroke-opacity="0.60""##), "lines keep their opacity");
    }

    #[test]
    fn a_view_has_the_view_icon_and_a_dashed_border() {
        let mut view = ErTable::new("active_users".into(), vec![column("id", true, "")]);
        view.view = true;
        let tables = vec![view];
        let layout = arrange(&tables, false);
        let gray = hsla(0., 0., 0.5, 1.);
        let palette = Palette {
            background: gray,
            header: gray,
            border: gray,
            text: gray,
            muted: gray,
            key: gray,
            link: gray,
            edge: gray,
        };
        let icon = r#"<svg viewBox="0 0 24 24"><path d="M1 1"/></svg>"#;
        let measure = |text: &str, size: f32, _: bool| text.chars().count() as f32 * size * 0.6;
        let look = Look { palette, icons: [icon; 4], measure: &measure };
        let svg = render(&tables, &layout, true, None, &look, |_| None);
        assert_eq!(svg.matches(r##"href="#view""##).count(), 1);
        assert_eq!(svg.matches(r#"stroke-dasharray="4 3""#).count(), 1);
    }

    #[test]
    fn names_are_escaped() {
        assert_eq!(escape(r#"a<b>&"c""#), "a&lt;b&gt;&amp;&quot;c&quot;");
    }
}
