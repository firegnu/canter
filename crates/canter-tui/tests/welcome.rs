//! The welcome header at the top of the conversation: a pixel horseshoe on
//! the left (14 × 12 pixels, two to a cell, so 6 rows), three columns, then
//! four rows of text beside its middle four: `canter` and the version line,
//! the session's directory, and two rows of keys. It scrolls with the
//! conversation, is drawn again after a rewind, copies without the
//! horseshoe and is searched without it. Narrow windows show the text
//! alone, with fewer keys.

use std::sync::mpsc;
use std::time::Duration;

use canter_protocol::{Event, SessionSnapshot};
use canter_tui::theme::{self, Background, Depth, Theme};
use canter_tui::{App, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

const SESSION: &str = "s1";
const NOW: i64 = 1_000_000;
const WIDTH: u16 = 100;
const HEIGHT: u16 = 20;
/// A fixed version line, in place of this build's commit.
const VERSION: &str = "0.1.0 · 37489fe";
const HOME: &str = "/home/dev";
const CWD: &str = "/home/dev/projects/canter";
/// Where the text starts: the horseshoe's 14 columns and 3 more.
const TEXT: usize = 17;
/// The horseshoe's rows; the text is on the middle four.
const ROWS: usize = 6;
const WAIT: Duration = Duration::from_secs(5);

/// The horseshoe, from the task: `.` empty, `h` highlight, `b` body, `s`
/// shadow, `n` nail hole.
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

const KEYS: [&str; 2] = [
    "? keys · /help commands · @ files · Ctrl+F find · Ctrl+O more",
    "Shift+Tab permissions · Esc interrupt · Ctrl+C quit",
];

/// The colour a pixel is drawn in, for `depth` on `background`; `None` for
/// an empty one. The dark set when the background is unknown.
fn paint(pixel: u8, depth: Depth, background: Background) -> Option<Color> {
    if pixel == b'.' {
        return None;
    }
    let light = background == Background::Light;
    let (rgb, index) = match (pixel, light) {
        (b'h', false) => ((0xee, 0xf1, 0xf4), 255),
        (b'b', false) => ((0xa9, 0xb2, 0xbc), 249),
        (b's', false) => ((0x5f, 0x68, 0x72), 242),
        (b'n', false) => ((0x1f, 0x23, 0x29), 235),
        (b'h', true) => ((0x8d, 0x97, 0xa2), 246),
        (b'b', true) => ((0x5b, 0x65, 0x70), 241),
        (b's', true) => ((0x2c, 0x33, 0x3b), 236),
        (b'n', true) => ((0xf2, 0xf4, 0xf6), 255),
        _ => panic!("unknown pixel {}", pixel as char),
    };
    match depth {
        Depth::TrueColor => Some(Color::Rgb(rgb.0, rgb.1, rgb.2)),
        Depth::Ansi256 => Some(Color::Indexed(index)),
        _ if pixel == b'n' => None,
        Depth::Ansi16 | Depth::None => Some(Color::Reset),
    }
}

/// What the cell at column `x` of horseshoe row `y` holds: its symbol, text
/// colour and background. A cell is two pixels: the upper one in the text
/// colour (`▀`), the lower one in the background when they differ.
fn expected_cell(
    x: usize,
    y: usize,
    depth: Depth,
    background: Background,
) -> (&'static str, Color, Color) {
    let top = paint(PIXELS[2 * y].as_bytes()[x], depth, background);
    let bottom = paint(PIXELS[2 * y + 1].as_bytes()[x], depth, background);
    match (top, bottom) {
        (None, None) => (" ", Color::Reset, Color::Reset),
        (Some(top), None) => ("▀", top, Color::Reset),
        (None, Some(bottom)) => ("▄", bottom, Color::Reset),
        (Some(top), Some(bottom)) if top == bottom => ("█", top, Color::Reset),
        (Some(top), Some(bottom)) => ("▀", top, bottom),
    }
}

struct Screen {
    ui: Ui<TestBackend>,
    seq: u64,
    copied: mpsc::Receiver<String>,
}

impl Screen {
    fn new() -> Self {
        Self::with(WIDTH, HEIGHT, VERSION, CWD)
    }

    fn with(width: u16, height: u16, version: &str, cwd: &str) -> Self {
        let (sender, copied) = mpsc::channel();
        let app = App::new(SessionSnapshot::empty(SESSION), Some(HOME.into()), NOW)
            .with_welcome(version)
            .with_clipboard_writer(move |text: &str| {
                let _ = sender.send(text.to_owned());
                Ok(())
            });
        let ui = Ui::new(TestBackend::new(width, height), app).unwrap();
        let mut screen = Self { ui, seq: 0, copied };
        screen.event(json!({
            "type": "session.updated",
            "settings": {
                "cwd": cwd, "name": null, "model": "test-model",
                "approvalPolicy": "alwaysAsk",
            },
        }));
        screen.draw();
        screen
    }

    fn event(&mut self, payload: Value) {
        self.seq += 1;
        let mut event = json!({ "seq": self.seq, "sessionId": SESSION, "timestamp": NOW });
        event
            .as_object_mut()
            .unwrap()
            .extend(payload.as_object().unwrap().clone());
        let event: Event = serde_json::from_value(event).unwrap();
        self.ui.app_mut().apply_event(&event, NOW);
    }

    /// A finished turn: the prompt, then an answer of `lines` lines.
    fn turn(&mut self, id: &str, prompt: &str, lines: usize) {
        self.event(json!({ "type": "turn.started", "turn": turn_json(id, prompt, "inProgress") }));
        let text: Vec<String> = (1..=lines).map(|n| format!("{id} line {n}")).collect();
        let message =
            json!({ "type": "agentMessage", "id": format!("{id}-m"), "text": text.join("\n") });
        self.event(json!({ "type": "item.started", "turnId": id, "item": message }));
        self.event(json!({ "type": "item.completed", "turnId": id, "item": message }));
        self.event(json!({ "type": "turn.completed", "turn": turn_json(id, prompt, "completed") }));
        self.event(json!({ "type": "session.status", "status": "idle" }));
    }

    fn draw(&mut self) {
        self.ui.draw(NOW).unwrap();
    }

    fn buffer(&self) -> &Buffer {
        self.ui.backend().buffer()
    }

    fn lines(&self) -> Vec<String> {
        (0..self.buffer().area.height)
            .map(|y| row(self.buffer(), y).trim_end().to_owned())
            .collect()
    }

    fn text(&self) -> String {
        self.lines().join("\n")
    }

    /// Row `y` from column `x` on, trailing spaces trimmed.
    fn from(&self, x: usize, y: u16) -> String {
        row(self.buffer(), y)
            .chars()
            .skip(x)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.ui
            .app_mut()
            .handle_key(KeyEvent::new(code, modifiers), NOW);
    }

    fn mouse(&mut self, kind: MouseEventKind, (column, row): (u16, u16)) {
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        self.ui.app_mut().handle_mouse_at(event, NOW);
    }

    /// The status line: the row above the input box.
    fn status(&self) -> String {
        let height = self.buffer().area.height;
        row(self.buffer(), height - 6).trim().to_owned()
    }
}

fn turn_json(id: &str, text: &str, status: &str) -> Value {
    json!({
        "id": id, "items": [], "status": status, "error": null,
        "input": [{ "type": "text", "text": text }],
        "clientName": "canter-tui", "usage": null,
    })
}

/// A buffer row; cells hidden under a wide character are skipped.
fn row(buffer: &Buffer, y: u16) -> String {
    let mut row = String::new();
    let mut x = 0;
    while x < buffer.area.width {
        let symbol = buffer[(x, y)].symbol();
        row.push_str(symbol);
        x += symbol.width().max(1) as u16;
    }
    row
}

/// The four rows of text right of the horseshoe on a wide screen, on its
/// rows 1 to 4.
fn expected_text() -> [String; 4] {
    [
        format!("canter {VERSION}"),
        "~/projects/canter".to_owned(),
        KEYS[0].to_owned(),
        KEYS[1].to_owned(),
    ]
}

#[test]
fn a_new_session_opens_with_the_horseshoe_and_four_rows_of_text() {
    let depths = [Depth::TrueColor, Depth::Ansi256, Depth::Ansi16, Depth::None];
    let backgrounds = [Background::Dark, Background::Light, Background::Unknown];
    for depth in depths {
        for background in backgrounds {
            theme::set(Theme { depth, background });
            let screen = Screen::new();
            let buffer = screen.buffer();
            let at = format!("{depth:?} on {background:?}:\n{}", screen.text());
            for y in 0..ROWS {
                for x in 0..14 {
                    let cell = &buffer[(x as u16, y as u16)];
                    assert_eq!(
                        (cell.symbol(), cell.fg, cell.bg),
                        expected_cell(x, y, depth, background),
                        "cell ({x}, {y}), {at}"
                    );
                }
                for x in 14..TEXT {
                    assert_eq!(buffer[(x as u16, y as u16)].symbol(), " ", "{at}");
                }
                let text = match y {
                    1..=4 => expected_text()[y - 1].clone(),
                    _ => String::new(),
                };
                assert_eq!(screen.from(TEXT, y as u16), text, "row {y}, {at}");
            }
            // The title: `canter` bold, the version plain; the rest dim.
            let title = &buffer[(TEXT as u16, 1)];
            assert!(title.modifier.contains(Modifier::BOLD), "{at}");
            assert!(!title.modifier.contains(Modifier::DIM), "{at}");
            let version = &buffer[(TEXT as u16 + 7, 1)];
            assert!(!version.modifier.contains(Modifier::BOLD), "{at}");
            assert!(!version.modifier.contains(Modifier::DIM), "{at}");
            for y in 2..5 {
                let cell = &buffer[(TEXT as u16, y)];
                assert!(cell.modifier.contains(Modifier::DIM), "row {y}, {at}");
            }
            // Nothing else in the conversation yet.
            assert_eq!(screen.lines()[ROWS], "", "{at}");
        }
    }
    theme::set(Theme::default());
}

#[test]
fn in_one_colour_the_horseshoe_reads_as_the_sketch() {
    for depth in [Depth::Ansi16, Depth::None] {
        theme::set(Theme {
            depth,
            background: Background::Dark,
        });
        let screen = Screen::new();
        let horseshoe: Vec<String> = (0..ROWS as u16)
            .map(|y| row(screen.buffer(), y).chars().take(14).collect())
            .collect();
        // The nail holes are holes: `▀` or `▄` where they meet the body.
        assert_eq!(
            horseshoe,
            [
                "   ▄▄▄███████▄",
                " ▄█▀█▄██▄██▄▀▀",
                "███▀          ",
                "███▄          ",
                " ██▄█▀▄▄ ▄█▀██",
                "  ▀███████▀▀▀ ",
            ],
            "{depth:?}"
        );
    }
    theme::set(Theme::default());
}

#[test]
fn in_true_colour_the_horseshoe_is_steel_on_a_dark_or_light_terminal() {
    let rgb = |hex: u32| Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
    // (background, highlight, body, shadow, nail hole)
    let sets = [
        (Background::Dark, 0xeef1f4, 0xa9b2bc, 0x5f6872, 0x1f2329),
        (Background::Light, 0x8d97a2, 0x5b6570, 0x2c333b, 0xf2f4f6),
        (Background::Unknown, 0xeef1f4, 0xa9b2bc, 0x5f6872, 0x1f2329),
    ];
    for (background, highlight, body, shadow, nail) in sets {
        theme::set(Theme {
            depth: Depth::TrueColor,
            background,
        });
        let screen = Screen::new();
        let cell = |x: u16, y: u16| {
            let cell = &screen.buffer()[(x, y)];
            (cell.symbol(), cell.fg, cell.bg)
        };
        // Row 0, column 6: highlight above body.
        assert_eq!(
            cell(6, 0),
            ("▀", rgb(highlight), rgb(body)),
            "{background:?}"
        );
        // Row 1, column 3: body above a nail hole.
        assert_eq!(cell(3, 1), ("▀", rgb(body), rgb(nail)), "{background:?}");
        // Row 2, column 0: highlight above highlight.
        assert_eq!(
            cell(0, 2),
            ("█", rgb(highlight), Color::Reset),
            "{background:?}"
        );
        // Row 5, column 5: body above shadow.
        assert_eq!(cell(5, 5), ("▀", rgb(body), rgb(shadow)), "{background:?}");
    }
    theme::set(Theme::default());
}

#[test]
fn with_256_colours_the_four_greys_stand_apart_on_any_background() {
    for (background, greys) in [
        (Background::Dark, [255, 249, 242, 235]),
        (Background::Light, [246, 241, 236, 255]),
    ] {
        theme::set(Theme {
            depth: Depth::Ansi256,
            background,
        });
        let screen = Screen::new();
        let buffer = screen.buffer();
        // Highlight (row 2, column 0), body (row 1, column 3, upper),
        // shadow (row 5, column 5, lower), nail hole (row 1, column 3, lower).
        let drawn = [
            buffer[(0, 2)].fg,
            buffer[(3, 1)].fg,
            buffer[(5, 5)].bg,
            buffer[(3, 1)].bg,
        ];
        assert_eq!(drawn, greys.map(Color::Indexed), "{background:?}");
        for (i, a) in greys.iter().enumerate() {
            assert!(greys[i + 1..].iter().all(|b| a != b), "{background:?}");
        }
    }
    theme::set(Theme::default());
}

#[test]
fn without_a_commit_the_title_has_the_version_only() {
    let screen = Screen::with(WIDTH, HEIGHT, "0.1.0", CWD);
    assert_eq!(screen.from(TEXT, 1), "canter 0.1.0");
}

#[test]
fn a_narrow_window_shows_the_text_alone_with_fewer_keys() {
    // The horseshoe and the title need 17 + 22 columns.
    let screen = Screen::with(38, HEIGHT, VERSION, CWD);
    let lines = screen.lines();
    assert_eq!(lines[0], format!("canter {VERSION}"), "{}", screen.text());
    assert_eq!(lines[1], "~/projects/canter");
    assert_eq!(lines[2], "? keys · /help commands · @ files");
    assert_eq!(lines[3], "Shift+Tab permissions · Esc interrupt");
    assert_eq!(lines[4], "");
    assert!(!screen.text().contains('▀') && !screen.text().contains('█'));

    // Just wide enough for the horseshoe: the keys that fit beside it.
    let screen = Screen::with(39, HEIGHT, VERSION, CWD);
    assert_eq!(screen.from(TEXT, 1), format!("canter {VERSION}"));
    assert_eq!(screen.from(TEXT, 3), "? keys");
    assert_eq!(screen.from(TEXT, 4), "Shift+Tab permissions");
    assert_eq!(screen.lines()[ROWS], "");
}

#[test]
fn a_long_directory_loses_whole_directories_from_the_middle() {
    let cwd = "/home/dev/work/a/very/long/path/to/some/deeply/nested/project";
    let screen = Screen::with(60, HEIGHT, VERSION, cwd);
    let path = screen.from(TEXT, 2);
    assert_eq!(
        path,
        "~/…/long/path/to/some/deeply/nested/project",
        "{}",
        screen.text()
    );
    assert_eq!(screen.lines()[ROWS], "", "one row, not wrapped");
}

#[test]
fn a_resumed_session_has_the_header_at_the_top_of_the_conversation() {
    let mut screen = Screen::new();
    for turn in 1..=3 {
        screen.turn(&format!("t{turn}"), &format!("question {turn}"), 10);
    }
    screen.draw();
    assert!(
        !screen.text().contains("Shift+Tab permissions"),
        "following the latest output:\n{}",
        screen.text()
    );
    for _ in 0..10 {
        screen.key(KeyCode::PageUp, KeyModifiers::NONE);
    }
    screen.draw();
    for (y, text) in expected_text().iter().enumerate() {
        assert_eq!(&screen.from(TEXT, y as u16 + 1), text, "{}", screen.text());
    }
    // A blank row, then the first prompt.
    assert_eq!(screen.lines()[ROWS], "");
    assert_eq!(screen.lines()[ROWS + 1], "› question 1");
}

#[test]
fn a_rewind_keeps_the_header_at_the_top() {
    let mut screen = Screen::new();
    screen.turn("t1", "kept", 1);
    screen.turn("t2", "removed", 1);
    let mut record = turn_json("rewind", "", "completed");
    record["input"] = json!([]);
    screen.event(json!({
        "type": "session.rewound", "beforeTurnId": "t2",
        "rewindConversation": true, "record": record,
    }));
    screen.draw();
    assert!(!screen.text().contains("removed"), "{}", screen.text());
    assert_eq!(screen.from(TEXT, 1), format!("canter {VERSION}"));
    assert_eq!(screen.lines()[ROWS + 1], "› kept");
}

#[test]
fn dragging_over_the_header_copies_its_text_without_the_horseshoe() {
    let mut screen = Screen::new();
    screen.mouse(MouseEventKind::Down(MouseButton::Left), (0, 0));
    screen.mouse(MouseEventKind::Drag(MouseButton::Left), (90, 5));
    screen.mouse(MouseEventKind::Up(MouseButton::Left), (90, 5));
    let copied = screen.copied.recv_timeout(WAIT).expect("a copy");
    assert_eq!(copied, expected_text().join("\n"));
}

#[test]
fn searching_finds_the_text_of_the_header_but_not_the_horseshoe() {
    let mut screen = Screen::new();
    screen.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    for horseshoe in ["█", "▀", "▄"] {
        for c in horseshoe.chars() {
            screen.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        screen.draw();
        assert!(
            screen.status().contains("No matches"),
            "{horseshoe}: {}",
            screen.status()
        );
        screen.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    }
    for c in "ctrl+f find".chars() {
        screen.key(KeyCode::Char(c), KeyModifiers::NONE);
    }
    screen.draw();
    assert!(
        screen.status().starts_with("Find · 1/1"),
        "{}",
        screen.status()
    );
    let found = &screen.buffer()[(TEXT as u16 + 36, 3)];
    assert_eq!(found.symbol(), "C");
    assert!(found.modifier.contains(Modifier::REVERSED));
}
