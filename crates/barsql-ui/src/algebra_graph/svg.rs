// The graph as a standalone SVG, from the canvas' layout.

use std::fmt::Write as _;

use gpui_kit::Hsla;

use super::{
    AND_W, BODY_PAD, Body, Flat, HEADER_H, INNER_W, LINE_GAP, LINE_H, Layout, NODE_W, PILL_GAP, PILL_H, is_count,
    join_parts, line_count,
};
use crate::er_diagram::ALIAS_W;
use crate::er_diagram::svg::{FONT, MARGIN, REM, escape, fit, hex, inner, paint};

// The canvas' spacing and type sizes in px at 100%.
const PAD: f32 = 0.615 * REM;
const GAP: f32 = 0.462 * REM;
const ICON: f32 = 0.923 * REM;
const TITLE: f32 = 12.;
const SMALL: f32 = 11.;
const TINY: f32 = 10.;

pub struct Look<'a> {
    pub background: Hsla,
    pub header: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub edge: Hsla,
    // Each node's symbol colour, in the layout's order.
    pub tones: Vec<Hsla>,
    pub table_icon: &'a str,
    pub mono: &'a str,
    // A text's width in px at a size, semibold or not, and in the code font.
    pub measure: &'a dyn Fn(&str, f32, bool) -> f32,
    pub measure_code: &'a dyn Fn(&str, f32) -> f32,
}

pub fn render(layout: &Layout, titles: &[String], rows: &[Option<String>], look: &Look) -> String {
    let (width, height) = (layout.width * REM + MARGIN * 2., layout.height * REM + MARGIN * 2.);
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width:.0}" height="{height:.0}" viewBox="0 0 {width:.0} {height:.0}" font-family="{FONT}">"#
    );
    let _ = write!(
        out,
        r#"<defs><symbol id="table" viewBox="0 0 24 24"><g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{}</g></symbol></defs>"#,
        inner(look.table_icon)
    );
    let _ = write!(out, r#"<rect width="100%" height="100%" {}/>"#, paint("fill", look.background));
    let _ = write!(out, r#"<g transform="translate({MARGIN} {MARGIN})">"#);
    edges(&mut out, layout, look.edge);
    for (ix, flat) in layout.flat.iter().enumerate() {
        let tone = look.tones.get(ix).copied().unwrap_or(look.muted);
        let title = titles.get(ix).map_or("", String::as_str);
        let rows = rows.get(ix).and_then(Option::as_deref);
        node(&mut out, ix, flat, layout.boxes[ix], (title, rows), tone, look);
    }
    out.push_str("</g></svg>\n");
    out
}

fn edges(out: &mut String, layout: &Layout, color: Hsla) {
    let px = |(x, y): (f32, f32)| (x * REM, y * REM);
    for &(parent, child) in &layout.edges {
        let edge = layout.edge_path(parent, child);
        let [(x1, y1), (cx1, cy1), (cx2, cy2), (x2, y2)] = edge.points.map(px);
        let [(lx, ly), (rx, ry)] = edge.head.map(px);
        let stroke = paint("stroke", color);
        let _ = write!(
            out,
            r#"<path d="M{x1} {y1} C{cx1} {cy1} {cx2} {cy2} {x2} {y2}" fill="none" stroke-width="1.5" {stroke}/>"#
        );
        let _ = write!(out, r#"<path d="M{x2} {y2} L{lx} {ly} L{rx} {ry} Z" {}/>"#, paint("fill", color));
    }
}

// `says` is the header's title and, for a table, its row estimate.
fn node(
    out: &mut String,
    ix: usize,
    flat: &Flat,
    at: (f32, f32, f32),
    says: (&str, Option<&str>),
    tone: Hsla,
    look: &Look,
) {
    let (title, rows) = says;
    let (x, y, w, h) = (at.0 * REM, at.1 * REM, NODE_W * REM, at.2 * REM);
    let header = HEADER_H * REM;
    let node = &flat.node;
    // Clipped like the canvas' box, so the header's corners round with it.
    let _ = write!(
        out,
        r#"<clipPath id="node{ix}"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="6"/></clipPath><g clip-path="url(#node{ix})">"#
    );
    let _ = write!(out, r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" {}/>"#, paint("fill", look.background));
    let _ = write!(out, r#"<rect x="{x}" y="{y}" width="{w}" height="{header}" {}/>"#, paint("fill", look.header));
    if !matches!(flat.body, Body::None) {
        let _ = write!(
            out,
            r#"<line x1="{x}" y1="{}" x2="{}" y2="{}" {}/>"#,
            y + header,
            x + w,
            y + header,
            paint("stroke", look.border)
        );
    }
    let middle = y + header / 2.;
    let mut left = x + PAD;
    if node.symbol.is_empty() {
        let _ = write!(
            out,
            r##"<use href="#table" x="{left}" y="{}" width="{ICON}" height="{ICON}" color="{}"/>"##,
            middle - ICON / 2.,
            hex(look.muted)
        );
        left += ICON + GAP;
    } else {
        text(out, left, middle + TITLE * 0.35, TITLE, tone, r#" font-weight="600""#, node.symbol);
        left += (look.measure)(node.symbol, TITLE, true).max(ICON) + GAP;
    }
    let mut right = x + w - PAD;
    if let Some(tag) = (node.symbol == "⋈").then(|| join_parts(&node.detail).0).flatten() {
        let (tag_w, tag_h) = ((look.measure)(tag, TINY, false) + 2. * GAP, TINY + 6.);
        let _ = write!(
            out,
            r#"<rect x="{}" y="{}" width="{tag_w}" height="{tag_h}" rx="{}" {} {}/>"#,
            right - tag_w,
            middle - tag_h / 2.,
            tag_h / 2.,
            paint("fill", look.background),
            paint("stroke", look.border)
        );
        text(out, right - tag_w / 2., middle + TINY * 0.35, TINY, look.muted, r#" text-anchor="middle""#, tag);
        right -= tag_w + GAP;
    }
    if let Some(rows) = rows {
        text(out, right, middle + SMALL * 0.35, SMALL, look.muted, r#" text-anchor="end""#, rows);
        right -= (look.measure)(rows, SMALL, false) + GAP;
    }
    let alias = node.alias.as_deref().map(|alias| fit(alias, ALIAS_W * REM, SMALL, false, look.measure));
    let alias_w = alias.as_deref().map_or(0., |alias| (look.measure)(alias, SMALL, false) + GAP);
    let shown = fit(title, right - left - alias_w, TITLE, true, look.measure);
    text(out, left, middle + TITLE * 0.35, TITLE, look.text, r#" font-weight="600""#, &shown);
    if let Some(alias) = alias {
        let after = left + (look.measure)(&shown, TITLE, true) + GAP;
        text(out, after, middle + SMALL * 0.35, SMALL, look.muted, "", &alias);
    }
    body(out, &flat.body, x, y + header + BODY_PAD * REM, look);
    out.push_str("</g>");
    // GPUI draws a box's border inside it, over what it holds.
    let _ = write!(
        out,
        r#"<rect x="{}" y="{}" width="{}" height="{}" rx="5.5" fill="none" {}/>"#,
        x + 0.5,
        y + 0.5,
        w - 1.,
        h - 1.,
        paint("stroke", look.border)
    );
}

// What a node holds under its header, from `top`.
fn body(out: &mut String, body: &Body, x: f32, top: f32, look: &Look) {
    let room = INNER_W * REM;
    let mono = format!(r#" font-family="{}""#, escape(&format!("'{}', monospace", look.mono)));
    let code_width = |body: &str, size: f32, _: bool| (look.measure_code)(body, size);
    let line_step = (LINE_H + LINE_GAP) * REM;
    let base_of = |line_top: f32| line_top + LINE_H * REM / 2. + SMALL * 0.35;
    match body {
        Body::None => {}
        Body::Pills(rows) => {
            let (pill_h, pill_pad) = (PILL_H * REM, 0.538 * REM);
            for (row, labels) in rows.iter().enumerate() {
                let row_top = top + row as f32 * (pill_h + PILL_GAP * REM);
                let mut left = x + PAD;
                for label in labels {
                    let more = is_count(label);
                    let wide = (look.measure)(label, SMALL, false) + 2. * pill_pad;
                    let pill_w = wide.min(room);
                    let _ = write!(
                        out,
                        r#"<rect x="{left}" y="{row_top}" width="{pill_w}" height="{pill_h}" rx="{}" {} {}/>"#,
                        pill_h / 2.,
                        paint("fill", if more { look.background } else { look.header }),
                        paint("stroke", look.border)
                    );
                    let shown = match wide > room {
                        true => fit(label, room - 2. * pill_pad, SMALL, false, look.measure),
                        false => label.clone(),
                    };
                    let color = if more { look.muted } else { look.text };
                    text(out, left + pill_pad, row_top + pill_h / 2. + SMALL * 0.35, SMALL, color, "", &shown);
                    left += pill_w + PILL_GAP * REM;
                }
            }
        }
        Body::Lines(texts) => {
            let mut line_top = top;
            for lines in texts {
                for line in wrap(lines, room, line_count(lines), &|part| (look.measure_code)(part, SMALL)) {
                    let shown = fit(&line, room, SMALL, false, &code_width);
                    text(out, x + PAD, base_of(line_top), SMALL, look.text, &mono, &shown);
                    line_top += line_step;
                }
            }
        }
        Body::Conditions(list) => {
            let and_w = AND_W * REM + 0.385 * REM;
            for (row, condition) in list.iter().enumerate() {
                let base = base_of(top + row as f32 * line_step);
                if row > 0 {
                    text(out, x + PAD, base, TINY, look.muted, &mono, "AND");
                }
                let shown = fit(condition, room - and_w, SMALL, false, &code_width);
                text(out, x + PAD + and_w, base, SMALL, look.text, &mono, &shown);
            }
        }
    }
}

fn text(out: &mut String, x: f32, base: f32, size: f32, color: Hsla, extra: &str, body: &str) {
    let _ = write!(
        out,
        r#"<text x="{x}" y="{base}" font-size="{size}"{extra} {}>{}</text>"#,
        paint("fill", color),
        escape(body)
    );
}

// Up to `lines` lines of `room` px, broken at spaces; the last keeps the rest.
fn wrap(text: &str, room: f32, lines: usize, measure: &dyn Fn(&str) -> f32) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut line = String::new();
    for word in text.split(' ') {
        let longer = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
        if line.is_empty() || measure(&longer) <= room {
            line = longer;
        } else {
            out.push(std::mem::replace(&mut line, word.to_string()));
        }
    }
    out.push(line);
    if out.len() > lines {
        let rest = out.split_off(lines.saturating_sub(1)).join(" ");
        out.push(rest);
    }
    out
}

#[cfg(test)]
mod tests {
    use barsql_core::SqlDialect;
    use barsql_sql::algebra;
    use gpui_kit::hsla;

    use super::*;
    use crate::algebra_graph::{arrange, leaf_name};

    #[test]
    fn the_svg_draws_each_operator_what_it_holds_and_its_lines() {
        let sql = "SELECT u.name, count(*) AS n FROM users u LEFT JOIN orders o ON o.user_id = u.id \
                   WHERE u.active AND o.total > 100 GROUP BY u.name";
        let layout = arrange(algebra(sql, SqlDialect::Postgres).unwrap());
        let titles: Vec<String> = layout
            .flat
            .iter()
            .map(|flat| match flat.node.symbol.is_empty() {
                true => leaf_name(&flat.node).to_string(),
                false => format!("op {}", flat.node.symbol),
            })
            .collect();
        let gray = hsla(0., 0., 0.5, 1.);
        let measure = |text: &str, size: f32, _: bool| text.chars().count() as f32 * size * 0.6;
        let measure_code = |text: &str, size: f32| text.chars().count() as f32 * size * 0.6;
        let icon = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M2 2"/></svg>"#;
        let look = Look {
            background: gray,
            header: gray,
            border: gray,
            text: gray,
            muted: gray,
            edge: gray.opacity(0.6),
            tones: vec![],
            table_icon: icon,
            mono: "Fira Code",
            measure: &measure,
            measure_code: &measure_code,
        };
        let rows: Vec<Option<String>> =
            layout.flat.iter().map(|flat| (flat.node.detail == "users u").then(|| "1.2k".to_string())).collect();
        let svg = render(&layout, &titles, &rows, &look);
        assert!(svg.starts_with("<svg") && svg.ends_with("</svg>\n"));
        for text in [
            ">users<",
            ">u<",
            ">orders<",
            ">o<",
            ">LEFT<",
            ">o.user_id = u.id<",
            ">AND<",
            ">o.total &gt; 100<",
            ">n<",
            ">u.name<",
            ">1.2k<",
        ] {
            assert!(svg.contains(text), "{text}");
        }
        assert_eq!(svg.matches(r##"href="#table""##).count(), 2, "an icon for each table");
        assert_eq!(svg.matches(r#"stroke-width="1.5""#).count(), layout.edges.len(), "a line for each edge");
        assert_eq!(svg.matches(r#" Z""#).count(), layout.edges.len(), "an arrowhead for each edge");
        assert!(svg.contains(r#"<path d="M2 2"/>"#), "the icon keeps its own path");
        assert!(svg.contains("font-family=\"'Fira Code', monospace\""), "code in the code font");
    }

    #[test]
    fn code_wraps_onto_its_lines_and_the_last_takes_the_rest() {
        let width = |text: &str| text.chars().count() as f32;
        assert_eq!(wrap("aa bb cc", 5., 2, &width), ["aa bb", "cc"]);
        assert_eq!(wrap("aa bb cc dd ee", 5., 2, &width), ["aa bb", "cc dd ee"]);
        assert_eq!(wrap("aa bb", 10., 2, &width), ["aa bb"]);
        assert_eq!(wrap("aaaaaaaaaa", 5., 1, &width), ["aaaaaaaaaa"]);
    }
}
