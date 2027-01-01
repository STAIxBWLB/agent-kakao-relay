//! The verified English Mac export has one unquoted date and two quoted
//! fields per record. Parse the entire file before opening the message store.
use crate::import_export::{ExportRecord, Kind, Precision};
use jiff::{civil::DateTime, tz::TimeZone, Timestamp};
use std::{
    fs::File,
    io::{self, Read},
    os::fd::AsFd,
    path::Path,
};
use unicode_normalization::is_nfc;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 200_000;
const MAX_LINE: usize = 32 * 1024;
const MAX_USER: usize = 1024;
const MAX_MESSAGE: usize = 3999;
const HEADER: &str = "﻿Date,User,Message\n";
const DELETED: &str = "The message has been deleted.";

// Pin every parent while opening its child. O_NOFOLLOW on the final
// component alone would still accept a symlink to a directory.
fn open_input(path: &Path) -> io::Result<File> {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut parent = None;
    let mut components = path.components().peekable();
    while let Some(part) = components.next() {
        let dir = parent.as_ref().map_or(CWD, AsFd::as_fd);
        if components.peek().is_none() {
            let file = File::from(openat(dir, part.as_os_str(), flags, Mode::empty())?);
            if file.metadata()?.is_file() {
                return Ok(file);
            }
            break;
        }
        parent = Some(openat(
            dir,
            part.as_os_str(),
            flags | OFlags::DIRECTORY,
            Mode::empty(),
        )?);
    }
    Err(io::Error::other("expected a regular file"))
}

#[derive(Clone, Copy)]
pub enum EnglishEvidence {
    UnnamedDeletion,
    Confirmed,
    DriverLabels,
}

pub struct Export {
    pub records: Vec<ExportRecord>,
    pub english: EnglishEvidence,
}

pub fn read(path: &Path, zone: &TimeZone, english_confirmed: bool) -> Result<Export, String> {
    let unreadable =
        "Cannot read the export. Use a readable regular file with no symlinks in its path.";
    let file = open_input(path).map_err(|_| unreadable)?;
    let records = read_file(&file, zone)?;
    let english = if records.iter().any(|r| r.sent_at.is_none()) {
        EnglishEvidence::UnnamedDeletion
    } else if english_confirmed {
        EnglishEvidence::Confirmed
    } else {
        return Err("Cannot verify the export language. If the Mac app used English, pass --english on both the preview and apply.".into());
    };
    Ok(Export { records, english })
}

/// Driver exports have already been opened and checked against the receipt.
/// Parse that handle so a path replacement cannot supply a different CSV.
pub(crate) fn read_driver_export(
    saved: &crate::native::Saved,
    zone: &TimeZone,
) -> Result<Export, String> {
    let records = read_file(&saved.file, zone)?;
    saved.verify()?;
    Ok(Export {
        records,
        english: EnglishEvidence::DriverLabels,
    })
}

// Both paths reject every undated record except the English deletion.
fn read_file(file: &File, zone: &TimeZone) -> Result<Vec<ExportRecord>, String> {
    let unreadable = "Cannot read the export. Check access to the saved file.";
    let too_large = "The export exceeds 64 MiB.";
    if file.metadata().map_err(|_| unreadable)?.len() > MAX_BYTES {
        return Err(too_large.into());
    }
    // A concurrent append must not defeat the metadata check.
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large.into());
    }
    parse(&bytes, zone)
}

fn invalid(line: usize, reason: &str) -> String {
    format!("Invalid export at line {line}. {reason}")
}

fn parse(input: &[u8], zone: &TimeZone) -> Result<Vec<ExportRecord>, String> {
    let text = std::str::from_utf8(input).map_err(|err| {
        let line = 1 + input[..err.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        invalid(line, "Expected UTF-8.")
    })?;
    let rest = text
        .strip_prefix(HEADER)
        .ok_or_else(|| invalid(1, "Expected a UTF-8 BOM and the English Mac CSV header."))?;
    for (i, line) in rest.split('\n').enumerate() {
        if line.len() > MAX_LINE {
            return Err(invalid(i + 2, "Physical line exceeds 32 KiB."));
        }
    }
    let mut csv = Csv { rest, line: 2 };
    let mut records = Vec::new();
    let mut previous = None;
    while !csv.rest.is_empty() {
        let line = csv.line;
        if records.len() == MAX_RECORDS {
            return Err(invalid(line, "Export exceeds 200,000 records."));
        }
        let sent_at = csv.date(zone)?;
        if let Some(sent) = sent_at {
            if previous.is_some_and(|prev| prev > sent) {
                return Err(invalid(line, "Dates must be in ascending order."));
            }
            previous = Some(sent);
        }
        let user = csv.quoted(',')?;
        let text = csv.quoted('\n')?;
        if sent_at.is_none() && (!user.is_empty() || text != DELETED) {
            return Err(invalid(
                line,
                "Expected an unnamed deletion for an empty date.",
            ));
        }
        records.push(ExportRecord {
            sender: (!user.is_empty()).then_some(user),
            sent_at,
            precision: Precision::Second,
            kind: record_kind(&text),
            may_be_cut: text.chars().count() == MAX_MESSAGE,
            text,
        });
    }
    Ok(records)
}

struct Csv<'a> {
    rest: &'a str,
    line: usize,
}

impl Csv<'_> {
    fn date(&mut self, zone: &TimeZone) -> Result<Option<Timestamp>, String> {
        if let Some(rest) = self.rest.strip_prefix(',') {
            self.rest = rest;
            return Ok(None);
        }
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S";
        let bad = || {
            invalid(
                self.line,
                "Expected a valid local date and time in YYYY-MM-DD HH:MM:SS.",
            )
        };
        let (date, rest) = self.rest.split_once(',').ok_or_else(bad)?;
        if date.len() != 19 || !date.is_ascii() {
            return Err(bad());
        }
        let wall = DateTime::strptime(FORMAT, date).map_err(|_| bad())?;
        if wall.year() < 1 || wall.strftime(FORMAT).to_string() != date {
            return Err(bad());
        }
        let sent = zone
            .to_ambiguous_timestamp(wall)
            .unambiguous()
            .map_err(|_| bad())?;
        self.rest = rest;
        Ok(Some(sent))
    }

    // Inside a message, even a line that looks like a record is text.
    // Only a closing quote followed by the exact separator ends a field.
    fn quoted(&mut self, end: char) -> Result<String, String> {
        let start = self.line;
        let message = end == '\n';
        let mut input = self
            .rest
            .strip_prefix('"')
            .ok_or_else(|| invalid(start, "Expected a quoted field."))?
            .chars();
        let mut value = String::new();
        let mut length = 0;
        while let Some(ch) = input.next() {
            if ch == '"' {
                match input.next() {
                    Some(next) if next == end => {
                        if !is_nfc(&value) {
                            return Err(invalid(start, "Expected NFC text."));
                        }
                        self.rest = input.as_str();
                        if message {
                            self.line += 1;
                        }
                        return Ok(value);
                    }
                    Some('"') => {}
                    _ => return Err(invalid(self.line, "Invalid closing quote or separator.")),
                }
            }
            if !message && matches!(ch, '\n' | '\r') {
                return Err(invalid(start, "Unexpected line break in the user field."));
            }
            value.push(ch);
            length += 1;
            if message && length > MAX_MESSAGE {
                return Err(invalid(start, "Message exceeds 3,999 code points."));
            }
            if !message && value.len() > MAX_USER {
                return Err(invalid(start, "User field exceeds 1,024 bytes."));
            }
            if ch == '\n' {
                self.line += 1;
            }
        }
        Err(invalid(start, "Unterminated quoted field."))
    }
}

fn record_kind(text: &str) -> Kind {
    match text {
        "Photo" => Kind::PhotoPlaceholder,
        "Video" | "Emoticon" => Kind::Unknown,
        DELETED => Kind::Notice,
        _ if text.starts_with("File: ") => Kind::FilePlaceholder,
        _ if text.ends_with(" left this chatroom.")
            || (text.ends_with(" chatbot.") && text.contains(" removed the "))
            || (text.ends_with('.') && text.contains(" invited ")) =>
        {
            Kind::Notice
        }
        _ => {
            if let Some(count) = text
                .strip_suffix(" photos")
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                return match count.parse::<u32>() {
                    Ok(n @ 2..=30) => Kind::GroupedPhotos(n),
                    _ => Kind::Unknown,
                };
            }
            Kind::Text
        }
    }
}
