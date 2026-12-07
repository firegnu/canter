//! The welcome header at the top of the conversation: a pixel horseshoe,
//! three columns, then four rows of text beside its middle four:
//! `canter` and the version line, the session's directory, and two rows of
//! common keys. Only this terminal draws it: it is not in the session, and
//! the model never sees it. A copy takes the text, not the horseshoe
//! ([`Row::text`]); the search skips the horseshoe too. When the horseshoe
//! and the title do not both fit, the text shows alone.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::approval::shorten_home;
use crate::short_path::fit_path;
use crate::text::{Row, sanitize, spans_width, str_width, truncate};
use crate::theme::{self, Horseshoe};

/// 14 × 12 pixels; a cell shows two, one above the other, so the horseshoe
/// takes 14 columns and 6 rows. `.` is empty; see [`part`] for the letters.
const PIXELS: [&str; 12] = [
    "......hhhhhhh.",
    "...hhhbbbbbbbh",
    "..hbbnbbnbbnbs",
    ".hbnbsssssss..",
    "hbbs..........",
    "hbb...........",
    "hbb...........",
    "hbbh..........",
    ".hbnbh....hhhh",
    ".hbbbnbbnbbnbs",
    "..sbbbbbbbbbs.",
    "...sssssss....",
];
const HORSESHOE_WIDTH: usize = 14;
const HORSESHOE_ROWS: usize = PIXELS.len() / 2;
/// The horseshoe's row beside the first row of text: the text is centred.
const TEXT_ROW: usize = 1;
/// Columns between the horseshoe and the text.
const GAP: usize = 3;
/// The keys on the last two rows; as many as fit, from the first.
const KEYS: [&[&str]; 2] = [
    &[
        "? keys",
        "/help commands",
        "@ files",
        "Ctrl+F find",
        "Ctrl+O more",
    ],
    &["Shift+Tab permissions", "Esc interrupt", "Ctrl+C quit"],
];
const SEPARATOR: &str = " · ";

/// The header's rows for a window `width` wide: `version` after `canter`,
/// then `cwd`, with `home` as `~`.
pub(crate) fn rows(version: &str, cwd: &str, home: Option<&str>, width: u16) -> Vec<Row> {
    let width = usize::from(width);
    let title = vec![
        Span::styled("canter", Style::new().bold()),
        Span::raw(format!(" {}", sanitize(version).replace('\n', " "))),
    ];
    let left = HORSESHOE_WIDTH + GAP;
    let horseshoe = width >= left + spans_width(&title);
    let left = if horseshoe { left } else { 0 };
    let room = width - left;
    let dim = theme::secondary();
    let cwd = shorten_home(&sanitize(cwd).replace('\n', " "), home);
    let mut texts = [
        truncate(title, room),
        vec![Span::styled(fit_path(&cwd, room), dim)],
        keys(KEYS[0], room, dim),
        keys(KEYS[1], room, dim),
    ]
    .into_iter();
    if !horseshoe {
        return texts
            .map(|text| Row::text_from(Line::from(text), 0))
            .collect();
    }
    (0..HORSESHOE_ROWS)
        .map(|y| {
            let mut spans = horseshoe_row(y);
            if y >= TEXT_ROW {
                spans.extend(texts.next().unwrap_or_default());
            }
            Row::text_from(Line::from(spans), left)
        })
        .collect()
}

/// What the letters of [`PIXELS`] are; `None` for `.`.
fn part(pixel: u8) -> Option<Horseshoe> {
    Some(match pixel {
        b'h' => Horseshoe::Highlight,
        b'b' => Horseshoe::Body,
        b's' => Horseshoe::Shadow,
        b'n' => Horseshoe::NailHole,
        _ => return None,
    })
}

/// Row `y` of the horseshoe and the gap after it. A cell's upper pixel is
/// drawn as `▀` in its colour, the lower one as `▄`, both as `█` when they
/// are drawn alike; when they differ, the lower one is the background of `▀`.
fn horseshoe_row(y: usize) -> Vec<Span<'static>> {
    let paint = |row: usize, x: usize| part(PIXELS[row].as_bytes()[x]).and_then(theme::horseshoe);
    let mut spans: Vec<Span<'static>> = Vec::new();
    for x in 0..HORSESHOE_WIDTH {
        let (symbol, style) = match (paint(2 * y, x), paint(2 * y + 1, x)) {
            (None, None) => (" ", Style::new()),
            (Some(top), None) => ("▀", top),
            (None, Some(bottom)) => ("▄", bottom),
            (Some(top), Some(bottom)) if top == bottom => ("█", top),
            (Some(top), Some(bottom)) => ("▀", bottom.fg.map_or(top, |color| top.bg(color))),
        };
        match spans.last_mut() {
            Some(span) if span.style == style => span.content.to_mut().push_str(symbol),
            _ => spans.push(Span::styled(symbol, style)),
        }
    }
    spans.push(Span::raw(" ".repeat(GAP)));
    spans
}

/// `keys` joined by ` · `, as many as fit in `room` from the first; the
/// first cut at the edge when not even it fits.
fn keys(keys: &[&str], room: usize, style: Style) -> Vec<Span<'static>> {
    let mut text = String::new();
    for key in keys {
        let next = if text.is_empty() {
            (*key).to_owned()
        } else {
            format!("{text}{SEPARATOR}{key}")
        };
        if !text.is_empty() && str_width(&next) > room {
            break;
        }
        text = next;
    }
    truncate(vec![Span::styled(text, style)], room)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_do_not_fit_are_left_out_from_the_last() {
        let text = |room| {
            keys(KEYS[0], room, Style::new())
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        assert_eq!(
            text(61),
            "? keys · /help commands · @ files · Ctrl+F find · Ctrl+O more"
        );
        assert_eq!(text(60), "? keys · /help commands · @ files · Ctrl+F find");
        assert_eq!(text(46), "? keys · /help commands · @ files");
        assert_eq!(text(32), "? keys · /help commands");
        assert_eq!(text(22), "? keys");
        assert_eq!(text(5), "? ke…");
    }
}
