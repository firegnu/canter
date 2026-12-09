//! Local file attachments for remote sessions (`sessionFiles`, P2-324):
//! recognizing pasted paths, formatting sizes and assembling the
//! `Attached files:` section in the same shape as rein.

use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use canter_protocol::UserInput;

use crate::client::ClientError;

pub(crate) const HEADING: &str = "Attached files:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PastedEntry {
    Image(PathBuf),
    File { path: PathBuf, size: u64 },
}

/// Shell words as pasted by Finder/terminals for one or several dropped files,
/// in order; `None` unless there are words and every one is an existing regular
/// file on this machine. Images stay images; all other regular files become
/// file attachments. No expansion or execution.
pub(crate) fn pasted_entries(text: &str, cwd: &str) -> Option<Vec<PastedEntry>> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return None;
    }
    let raw = Path::new(cwd).join(text);
    if let Some(entry) = classify_regular_file(raw) {
        return Some(vec![entry]);
    }
    let mut words = Vec::new();
    // `Some` once the word has started, so `''` is an (empty) word.
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => word.get_or_insert_default().push(chars.next()?),
            (None, c) if c.is_ascii_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    words.extend(word);
    if words.is_empty() {
        return None;
    }
    words
        .into_iter()
        .map(|word| match word.is_empty() {
            true => None,
            false => classify_regular_file(Path::new(cwd).join(word)),
        })
        .collect()
}

fn classify_regular_file(path: PathBuf) -> Option<PastedEntry> {
    let mut header = [0; 12];
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let count = file.read(&mut header).ok()?;
    if canter_protocol::image_mime_type(&header[..count]).is_some() {
        Some(PastedEntry::Image(path))
    } else {
        Some(PastedEntry::File {
            path,
            size: metadata.len(),
        })
    }
}

/// Formats byte counts in steps of 1024 (`84 KB`, `2.3 MB`, `100 MB`),
/// matching rein's file size labels.
pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return if bytes == 1 {
            "1 byte".into()
        } else {
            format!("{bytes} bytes")
        };
    }
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut unit_size = 1024.0_f64;
    let mut index = 0;
    while index < UNITS.len() - 1 && (bytes as f64) >= unit_size * 1024.0 {
        unit_size *= 1024.0;
        index += 1;
    }
    let value = (bytes as f64) / unit_size;
    let tenths = (value * 10.0).round() / 10.0;
    let number = if tenths < 10.0 && tenths != tenths.round() {
        format!("{tenths:.1}")
    } else {
        format!("{}", value.round() as u64)
    };
    format!("{number} {}", UNITS[index])
}

/// Appends the `Attached files:` section with each uploaded server path on its
/// own line to `input`, matching rein's `AttachedFilesText.message` format.
pub(crate) fn append_attached_files(input: &mut Vec<UserInput>, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let section = format!("{HEADING}\n{}", paths.join("\n"));
    if let Some(UserInput::Text { text }) = input.last_mut() {
        let words = text.trim();
        *text = if words.is_empty() {
            section
        } else {
            format!("{words}\n\n{section}")
        };
    } else {
        input.push(UserInput::Text { text: section });
    }
}

pub(crate) fn upload_error_reason(error: &ClientError) -> String {
    match error {
        ClientError::Server { message, .. } => message.clone(),
        ClientError::Protocol(message) => message.clone(),
        ClientError::Http(error) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn formats_sizes_matching_examples() {
        assert_eq!(format_bytes(0), "0 bytes");
        assert_eq!(format_bytes(1), "1 byte");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(84 * 1024), "84 KB");
        assert_eq!(format_bytes(2_411_724), "2.3 MB");
        assert_eq!(format_bytes(3_250_586), "3.1 MB");
        assert_eq!(format_bytes(12 * 1024 * 1024), "12 MB");
        assert_eq!(format_bytes(100 * 1024 * 1024), "100 MB");
        assert_eq!(format_bytes(120 * 1024 * 1024), "120 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1 GB");
    }

    #[test]
    fn pasted_entries_recognizes_regular_files_and_rejects_mixed_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("my report.pdf");
        let empty = dir.path().join("empty.txt");
        let png = dir.path().join("shot.png");
        let folder = dir.path().join("sub");
        fs::write(&pdf, b"%PDF-1.4\nhello").unwrap();
        fs::write(&empty, b"").unwrap();
        fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
        fs::create_dir(&folder).unwrap();
        let cwd = dir.path().to_str().unwrap();

        // Single unescaped path with space.
        assert_eq!(
            pasted_entries(pdf.to_str().unwrap(), cwd),
            Some(vec![PastedEntry::File {
                path: pdf.clone(),
                size: 14,
            }])
        );

        // Shell-escaped path with trailing whitespace (Finder drag-and-drop).
        let escaped = format!("{} ", pdf.to_str().unwrap().replace(' ', "\\ "));
        assert_eq!(
            pasted_entries(&escaped, cwd),
            Some(vec![PastedEntry::File {
                path: pdf.clone(),
                size: 14,
            }])
        );

        // Quoted path + image + empty file in one drop.
        let batch = format!("'{}' {} {}", pdf.display(), png.display(), empty.display());
        assert_eq!(
            pasted_entries(&batch, cwd),
            Some(vec![
                PastedEntry::File {
                    path: pdf.clone(),
                    size: 14,
                },
                PastedEntry::Image(png.clone()),
                PastedEntry::File {
                    path: empty.clone(),
                    size: 0,
                },
            ])
        );

        // Rejects folders, missing paths, extra text, and unclosed quotes.
        assert_eq!(pasted_entries(folder.to_str().unwrap(), cwd), None);
        assert_eq!(
            pasted_entries(&format!("{} {}", empty.display(), folder.display()), cwd),
            None
        );
        assert_eq!(
            pasted_entries(&format!("{} /no/such/file.pdf", empty.display()), cwd),
            None
        );
        assert_eq!(
            pasted_entries(&format!("please read {}", empty.display()), cwd),
            None
        );
        assert_eq!(pasted_entries(&format!("'{}", empty.display()), cwd), None);
    }

    #[test]
    fn append_attached_files_matches_rein_format() {
        // Files only.
        let mut input = Vec::new();
        append_attached_files(&mut input, &["/srv/a.pdf".into(), "/srv/b.csv".into()]);
        assert_eq!(
            input,
            vec![UserInput::Text {
                text: "Attached files:\n/srv/a.pdf\n/srv/b.csv".into()
            }]
        );

        // Whitespace-only text (e.g. space between two markers) collapses to files-only.
        let mut input = vec![UserInput::Text { text: "  ".into() }];
        append_attached_files(&mut input, &["/srv/a.pdf".into()]);
        assert_eq!(
            input,
            vec![UserInput::Text {
                text: "Attached files:\n/srv/a.pdf".into()
            }]
        );

        // Words + files.
        let mut input = vec![UserInput::Text {
            text: "Summarize this ".into(),
        }];
        append_attached_files(&mut input, &["/srv/a.pdf".into()]);
        assert_eq!(
            input,
            vec![UserInput::Text {
                text: "Summarize this\n\nAttached files:\n/srv/a.pdf".into()
            }]
        );

        // Skill + words + files.
        let mut input = vec![
            UserInput::Skill {
                name: "xlsx".into(),
            },
            UserInput::Text {
                text: "汇总".into(),
            },
        ];
        append_attached_files(&mut input, &["/srv/budget.xlsx".into()]);
        assert_eq!(
            input,
            vec![
                UserInput::Skill {
                    name: "xlsx".into(),
                },
                UserInput::Text {
                    text: "汇总\n\nAttached files:\n/srv/budget.xlsx".into()
                }
            ]
        );

        // Skill + files only.
        let mut input = vec![UserInput::Skill {
            name: "xlsx".into(),
        }];
        append_attached_files(&mut input, &["/srv/budget.xlsx".into()]);
        assert_eq!(
            input,
            vec![
                UserInput::Skill {
                    name: "xlsx".into(),
                },
                UserInput::Text {
                    text: "Attached files:\n/srv/budget.xlsx".into()
                }
            ]
        );
    }
}
