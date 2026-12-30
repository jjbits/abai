//! Pictures the program gives the agent (contract section 5): a value
//! marked `picture` is the absolute path of a file, and this reads the
//! file into what the model's provider takes.
//!
//! A picture that cannot be shown is not an error of the act it came
//! with: the agent is told why in a line, and keeps the path.

use std::io::Read;
use std::path::Path;

use base64::Engine;
use serde_json::Value;

use crate::model::Picture;

/// The largest file shown. In base64 it is 5 MB, the smallest per-image
/// limit among the platforms that serve the Messages API (the Claude API
/// itself takes 10 MB).
pub const MAX_FILE_BYTES: u64 = 3_750_000;
/// The most pixels on a side; a provider refuses the whole request over it.
pub const MAX_EDGE: u32 = 8000;
/// The most pictures shown at once: with one round of tool calls, or with
/// one wake.
pub const MAX_AT_ONCE: usize = 4;
/// The most pictures the conversation holds: every request sends them all
/// again. No less than `MAX_AT_ONCE`, so what was just shown is kept.
pub const MAX_KEPT: usize = 4;

/// A marked value that named a file: the picture, or why it is not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where the path came from: `capability capture, field shot`.
    pub label: String,
    pub path: String,
    pub outcome: Result<Picture, String>,
}

impl Found {
    /// The line the agent reads about this picture, after the text the
    /// path came in.
    pub fn line(&self) -> String {
        match &self.outcome {
            Ok(_) => format!("[picture shown: {} ({})]", self.path, self.label),
            Err(why) => format!("[picture not shown: {} ({}): {why}]", self.path, self.label),
        }
    }
}

/// What the marked values of one act came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pictures {
    pub found: Vec<Found>,
    /// How many files may be looked at: one that cannot be shown counts
    /// too, so an act with many marked values reads a few files at most.
    room: usize,
    /// How many were.
    looked: usize,
    /// Why no file is read at all, when none is.
    closed: Option<&'static str>,
}

impl Default for Pictures {
    fn default() -> Self {
        Self::with_room(MAX_AT_ONCE)
    }
}

impl Pictures {
    /// For an act that may look at `room` files at most: what is left of
    /// `MAX_AT_ONCE` after the acts it shares a round with.
    pub fn with_room(room: usize) -> Self {
        Self {
            found: Vec::new(),
            room,
            looked: 0,
            closed: None,
        }
    }

    /// For an act whose pictures are not shown, for a reason the agent
    /// is given with each path. No file is read.
    pub fn closed(why: &'static str) -> Self {
        Self {
            found: Vec::new(),
            room: 0,
            looked: 0,
            closed: Some(why),
        }
    }

    /// How many files were looked at, shown or not.
    pub fn looked(&self) -> usize {
        self.looked
    }

    /// How many pictures were read.
    pub fn shown(&self) -> usize {
        self.found
            .iter()
            .filter(|found| found.outcome.is_ok())
            .count()
    }

    /// Look at one marked value. A string that is not empty names a
    /// file; anything else means there is no picture, and nothing is
    /// said. Once the room is used up no more files are opened.
    pub fn look(&mut self, label: String, value: Option<&Value>) {
        let Some(path) = value
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        else {
            return;
        };
        let outcome = if let Some(why) = self.closed {
            Err(why.to_string())
        } else if self.looked >= self.room {
            Err(too_many())
        } else {
            self.looked += 1;
            read_file(path, &label)
        };
        self.found.push(Found {
            label,
            path: path.to_string(),
            outcome,
        });
    }

    /// Note a marked value that is one too many for this act: no file is
    /// read, and the agent is told so with the path.
    pub fn pass(&mut self, label: String, value: Option<&Value>) {
        let why = self.closed.map_or_else(too_many, |why| why.to_string());
        self.skip(label, value, &why);
    }

    /// Note a marked value whose picture is not read here, with the reason.
    pub fn skip(&mut self, label: String, value: Option<&Value>, why: &str) {
        let Some(path) = value
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        else {
            return;
        };
        self.found.push(Found {
            label,
            path: path.to_string(),
            outcome: Err(why.to_string()),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.found.is_empty()
    }

    /// The lines for the agent, one per marked value that named a file,
    /// each on a line of its own after `text`.
    pub fn lines(&self) -> String {
        self.found
            .iter()
            .map(|found| format!("\n{}", found.line()))
            .collect()
    }

    /// The pictures that were read, in the order their values came.
    pub fn into_shown(self) -> Vec<Picture> {
        self.found
            .into_iter()
            .filter_map(|found| found.outcome.ok())
            .collect()
    }
}

/// Read the file at `path` as a picture. The error says, for the agent,
/// why it is not shown.
pub fn read_file(path: &str, label: &str) -> Result<Picture, String> {
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err("the path is not absolute".to_string());
    }
    // one open, and the look is at what was opened: the path may be
    // made to name something else between two lookups. The open does not
    // wait, so a pipe with no writer is refused below and not waited on.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let cannot = |error: std::io::Error| format!("the file cannot be read: {error}");
    let open = options.open(file).map_err(cannot)?;
    let meta = open.metadata().map_err(cannot)?;
    if !meta.is_file() {
        return Err("it is not a file".to_string());
    }
    let too_large = |bytes: u64| {
        format!("the file is {bytes} bytes, over the {MAX_FILE_BYTES} this harness shows")
    };
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_large(meta.len()));
    }
    // the file may grow between the look and the read: no more than the
    // cap and one byte is taken
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    open.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(cannot)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    let Some((media_type, size)) = kind(&bytes) else {
        return Err("the file is not a PNG, JPEG, GIF or WebP picture".to_string());
    };
    let Some((width, height)) = size else {
        return Err(
            "the picture's size in pixels could not be read; the file may be cut short".to_string(),
        );
    };
    if width == 0 || height == 0 {
        return Err("the picture has no pixels".to_string());
    }
    if !whole(media_type, &bytes) {
        return Err(
            "the picture's file has no end as its format has one; it may still be being written"
                .to_string(),
        );
    }
    if width > MAX_EDGE || height > MAX_EDGE {
        return Err(format!(
            "the picture is {width}x{height} pixels, over {MAX_EDGE} on a side"
        ));
    }
    Ok(Picture {
        path: path.to_string(),
        media_type,
        data: base64::engine::general_purpose::STANDARD
            .encode(&bytes)
            .into(),
        label: label.to_string(),
    })
}

fn too_many() -> String {
    format!("at most {MAX_AT_ONCE} pictures are shown at once")
}

/// Whether the file has its format's end. A file that is still being
/// written, or was cut short, has a sound header and would be refused by
/// the provider along with the whole request; this catches most of them
/// here. It is not a decoding: a file damaged in the middle passes, and
/// so does a JPEG cut after the end of a thumbnail inside it. Bytes
/// after the end are let be, since cameras and some writers add them.
fn whole(media_type: &str, bytes: &[u8]) -> bool {
    let has = |end: &[u8]| bytes.windows(end.len()).rev().any(|window| window == end);
    match media_type {
        // the IEND chunk: no data, its name, its checksum
        "image/png" => has(b"\0\0\0\0IEND\xAE\x42\x60\x82"),
        // the end-of-image marker
        "image/jpeg" => has(&[0xFF, 0xD9]),
        // the trailer, as the last byte that is not padding
        "image/gif" => bytes
            .iter()
            .rev()
            .find(|byte| !matches!(byte, 0 | b'\n' | b'\r' | b' '))
            .is_some_and(|byte| *byte == b';'),
        // the container says how long it is
        "image/webp" => bytes
            .get(4..8)
            .map(|four| u32::from_le_bytes([four[0], four[1], four[2], four[3]]) as u64)
            .is_some_and(|length| length + 8 <= bytes.len() as u64),
        _ => false,
    }
}

fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at + 2)?;
    Some(u32::from(u16::from_be_bytes([pair[0], pair[1]])))
}

fn le16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at + 2)?;
    Some(u32::from(u16::from_le_bytes([pair[0], pair[1]])))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([four[0], four[1], four[2], four[3]]))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let three = bytes.get(at..at + 3)?;
    Some(u32::from_le_bytes([three[0], three[1], three[2], 0]))
}

/// The format of a file, by its first bytes, and its width and height
/// when the header gives them. None when it is none of the four formats.
fn kind(bytes: &[u8]) -> Option<(&'static str, Option<(u32, u32)>)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let size = (bytes.get(12..16) == Some(b"IHDR".as_slice()))
            .then(|| Some((be32(bytes, 16)?, be32(bytes, 20)?)))
            .flatten();
        return Some(("image/png", size));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let size = le16(bytes, 6).zip(le16(bytes, 8));
        return Some(("image/gif", size));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", jpeg_size(bytes)));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        return Some(("image/webp", webp_size(bytes)));
    }
    None
}

/// A JPEG's size: the height and width in its frame header, the first
/// segment whose marker is a start of frame.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        // a segment starts with FF, any number of them, then its marker
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        while *bytes.get(at)? == 0xFF {
            at += 1;
        }
        let marker = bytes[at];
        at += 1;
        match marker {
            // no length follows these: a restart marker, the start, TEM
            0xD0..=0xD8 | 0x01 => continue,
            // the end of the picture, or its data: no frame header came
            0xD9 | 0xDA => return None,
            // a start of frame; C4, C8 and CC are tables, not frames
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let height = be16(bytes, at + 3)?;
                let width = be16(bytes, at + 5)?;
                return Some((width, height));
            }
            _ => {
                let length = be16(bytes, at)? as usize;
                if length < 2 {
                    return None;
                }
                at += length;
            }
        }
    }
}

/// A WebP's size, from whichever of its three first chunks it has.
fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        // lossy: a key frame's start code, then 14 bits each
        b"VP8 " => {
            if bytes.get(23..26)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            Some((le16(bytes, 26)? & 0x3FFF, le16(bytes, 28)? & 0x3FFF))
        }
        // lossless: a signature byte, then 14 bits each, less one
        b"VP8L" => {
            if *bytes.get(20)? != 0x2F {
                return None;
            }
            let four = bytes.get(21..25)?;
            let bits = u32::from_le_bytes([four[0], four[1], four[2], four[3]]);
            Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
        }
        // extended: the canvas, 24 bits each, less one
        b"VP8X" => Some((le24(bytes, 24)? + 1, le24(bytes, 27)? + 1)),
        _ => None,
    }
}

/// Small pictures of each format, for tests here and of the doors.
#[cfg(test)]
pub(crate) mod samples {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use base64::Engine;

    /// Each is 3 pixels wide and 2 high.
    pub const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAFElEQVR4nGM8ISfHAAZMEIqBgQEAEy4BCM4gtFgAAAAASUVORK5CYII=";
    pub const GIF: &str = "R0lGODdhAwACAIEAAMgeHgAAAAAAAAAAACwAAAAAAwACAAAIBgABCBwYEAA7";
    pub const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABsSFBcUERsXFhceHBsgKEIrKCUlKFE6PTBCYFVlZF9VXVtqeJmBanGQc1tdhbWGkJ6jq62rZ4C8ybqmx5moq6T/2wBDARweHigjKE4rK06kbl1upKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKT/wAARCAACAAMDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwCjRRRXOewf/9k=";
    /// Progressive: its frame header is a different marker.
    pub const JPEG_PROGRESSIVE: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABsSFBcUERsXFhceHBsgKEIrKCUlKFE6PTBCYFVlZF9VXVtqeJmBanGQc1tdhbWGkJ6jq62rZ4C8ybqmx5moq6T/2wBDARweHigjKE4rK06kbl1upKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKSkpKT/wgARCAACAAMDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAP/xAAVAQEBAAAAAAAAAAAAAAAAAAADBP/aAAwDAQACEAMQAAABgDs//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABBQJ//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAwEBPwF//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAgEBPwF//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQAGPwJ//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPyF//9oADAMBAAIAAwAAABAD/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAwEBPxB//8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAgEBPxB//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxB//9k=";
    pub const WEBP_LOSSY: &str =
        "UklGRjIAAABXRUJQVlA4ICYAAABwAQCdASoDAAIAB0CWJaACdAFAAAD+5AFjCaSdH8zfhR8nUAAAAA==";
    pub const WEBP_LOSSLESS: &str = "UklGRh4AAABXRUJQVlA4TBEAAAAvAkAAAAdQjyLXo/+BiOh/AAA=";
    pub const WEBP_EXTENDED: &str = "UklGRlQAAABXRUJQVlA4WAoAAAAQAAAAAgAAAQAAQUxQSAcAAAAAgICAgICAAFZQOCAmAAAAcAEAnQEqAwACAAdAliWgAnQBQAAA/uQBYwmknR/M34UfJ1AAAAA=";

    pub fn bytes(sample: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(sample)
            .expect("a sample is base64")
    }

    /// A directory of a test's own, removed when the test is done.
    pub struct Dir(PathBuf);

    impl std::ops::Deref for Dir {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A directory under the system's temporary one.
    pub fn dir(name: &str) -> Dir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "abai-picture-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("a temporary directory");
        // the path as the system resolves it, so it compares equal later
        Dir(dir.canonicalize().expect("the directory exists"))
    }

    /// Write a file into `dir` and give its path as text.
    pub fn write(dir: &std::path::Path, name: &str, content: &[u8]) -> String {
        let path = dir.join(name);
        std::fs::write(&path, content).expect("the file is written");
        path.to_str().expect("a UTF-8 path").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::samples::{self, bytes, dir, write};
    use super::*;
    use serde_json::json;

    #[test]
    fn each_format_is_read_by_its_bytes_and_not_its_name() {
        let dir = dir("formats");
        for (sample, media_type) in [
            (samples::PNG, "image/png"),
            (samples::GIF, "image/gif"),
            (samples::JPEG, "image/jpeg"),
            (samples::JPEG_PROGRESSIVE, "image/jpeg"),
            (samples::WEBP_LOSSY, "image/webp"),
            (samples::WEBP_LOSSLESS, "image/webp"),
            (samples::WEBP_EXTENDED, "image/webp"),
        ] {
            let content = bytes(sample);
            assert_eq!(
                kind(&content),
                Some((media_type, Some((3, 2)))),
                "{media_type}"
            );
            // the name says nothing: every file is called .txt
            let path = write(&dir, "shot.txt", &content);
            let picture = read_file(&path, "cell frame").unwrap();
            assert_eq!(picture.media_type, media_type);
            assert_eq!(&*picture.data, sample);
            assert_eq!(
                (picture.path, picture.label),
                (path, "cell frame".to_string())
            );
        }
    }

    #[test]
    fn what_cannot_be_shown_says_why() {
        let dir = dir("refusals");
        let refused = |path: &str| read_file(path, "x").unwrap_err();
        assert_eq!(refused("shot.png"), "the path is not absolute");
        assert_eq!(refused("./shot.png"), "the path is not absolute");
        let missing = dir.join("none.png");
        assert!(
            refused(missing.to_str().unwrap()).starts_with("the file cannot be read: "),
            "{}",
            refused(missing.to_str().unwrap())
        );
        assert_eq!(refused(dir.to_str().unwrap()), "it is not a file");
        let text = write(&dir, "notes.png", b"these are notes, not pixels");
        assert_eq!(
            refused(&text),
            "the file is not a PNG, JPEG, GIF or WebP picture"
        );
        let empty = write(&dir, "empty.png", b"");
        assert_eq!(
            refused(&empty),
            "the file is not a PNG, JPEG, GIF or WebP picture"
        );

        // a file cut short inside its header
        let png = bytes(samples::PNG);
        let cut = write(&dir, "cut.png", &png[..20]);
        assert_eq!(
            refused(&cut),
            "the picture's size in pixels could not be read; the file may be cut short"
        );
        let jpeg = bytes(samples::JPEG);
        let cut = write(&dir, "cut.jpg", &jpeg[..100]);
        assert_eq!(
            refused(&cut),
            "the picture's size in pixels could not be read; the file may be cut short"
        );

        // a file cut short after its header: each format, less its end
        let not_whole =
            "the picture's file has no end as its format has one; it may still be being written";
        for (name, sample) in [
            ("short.png", samples::PNG),
            ("short.jpg", samples::JPEG),
            ("short.gif", samples::GIF),
            ("short.webp", samples::WEBP_LOSSY),
            ("short-l.webp", samples::WEBP_LOSSLESS),
            ("short-x.webp", samples::WEBP_EXTENDED),
        ] {
            let content = bytes(sample);
            let short = write(&dir, name, &content[..content.len() - 1]);
            assert_eq!(refused(&short), not_whole, "{name}");
        }
        // bytes after the end are let be: a camera's trailer, padding
        for (name, sample, extra) in [
            ("trailer.jpg", samples::JPEG, b"SEFT".as_slice()),
            ("trailer.png", samples::PNG, b"\n".as_slice()),
            ("padded.gif", samples::GIF, b"\0\0\n".as_slice()),
            ("padded.webp", samples::WEBP_LOSSY, b"\0".as_slice()),
        ] {
            let mut content = bytes(sample);
            content.extend_from_slice(extra);
            let path = write(&dir, name, &content);
            assert!(read_file(&path, "x").is_ok(), "{name}");
        }
        // the later GIF version is a GIF too
        let mut gif = bytes(samples::GIF);
        gif[..6].copy_from_slice(b"GIF89a");
        let gif = write(&dir, "later.gif", &gif);
        assert_eq!(read_file(&gif, "x").unwrap().media_type, "image/gif");

        // too many pixels: the PNG with its width rewritten
        let mut wide = png.clone();
        wide[16..20].copy_from_slice(&8001u32.to_be_bytes());
        let wide = write(&dir, "wide.png", &wide);
        assert_eq!(
            refused(&wide),
            "the picture is 8001x2 pixels, over 8000 on a side"
        );
        let mut flat = png.clone();
        flat[20..24].copy_from_slice(&0u32.to_be_bytes());
        let flat = write(&dir, "flat.png", &flat);
        assert_eq!(refused(&flat), "the picture has no pixels");
        let mut tall = png.clone();
        tall[20..24].copy_from_slice(&8001u32.to_be_bytes());
        let tall = write(&dir, "tall.png", &tall);
        assert_eq!(
            refused(&tall),
            "the picture is 3x8001 pixels, over 8000 on a side"
        );
        let mut edge = png.clone();
        edge[16..20].copy_from_slice(&8000u32.to_be_bytes());
        let edge = write(&dir, "edge.png", &edge);
        assert!(read_file(&edge, "x").is_ok());

        // too many bytes: a real header and a real end, padded between
        // them past the cap
        let padded = |length: usize| {
            let (head, end) = png.split_at(png.len() - 12);
            let mut file = head.to_vec();
            file.resize(length - 12, 0);
            file.extend_from_slice(end);
            file
        };
        let large = padded(MAX_FILE_BYTES as usize + 1);
        let large_path = write(&dir, "large.png", &large);
        assert_eq!(
            refused(&large_path),
            format!(
                "the file is {} bytes, over the {MAX_FILE_BYTES} this harness shows",
                MAX_FILE_BYTES + 1
            )
        );
        let fits = write(&dir, "fits.png", &padded(MAX_FILE_BYTES as usize));
        let picture = read_file(&fits, "x").unwrap();
        // in base64 the largest file is the provider's 5 MB
        assert_eq!(picture.data.len(), 5_000_000);
    }

    #[test]
    fn a_marked_value_names_a_file_or_nothing() {
        let dir = dir("values");
        let shot = write(&dir, "a.png", &bytes(samples::PNG));
        let mut pictures = Pictures::default();
        // no picture: nothing is said
        pictures.look("cell a".to_string(), None);
        pictures.look("cell a".to_string(), Some(&json!(null)));
        pictures.look("cell a".to_string(), Some(&json!("")));
        pictures.look("cell a".to_string(), Some(&json!(7)));
        assert!(pictures.is_empty());
        assert_eq!(pictures.lines(), "");

        pictures.look("cell a".to_string(), Some(&json!(shot)));
        pictures.look("cell b".to_string(), Some(&json!("relative.png")));
        pictures.skip(
            "cell c".to_string(),
            Some(&json!(shot)),
            "name the cell to see it",
        );
        pictures.skip(
            "cell d".to_string(),
            Some(&json!("")),
            "name the cell to see it",
        );
        assert_eq!(
            pictures.lines(),
            format!(
                "\n[picture shown: {shot} (cell a)]\
                 \n[picture not shown: relative.png (cell b): the path is not absolute]\
                 \n[picture not shown: {shot} (cell c): name the cell to see it]"
            )
        );
        let shown = pictures.clone().into_shown();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].caption(), format!("Picture from cell a: {shot}"));
    }

    #[test]
    fn one_act_shows_a_few_pictures_at_most() {
        let dir = dir("many");
        let mut pictures = Pictures::default();
        // a file that is not a picture is opened and read, and counts
        let notes = write(&dir, "notes.png", b"not pixels");
        pictures.look("field bad".to_string(), Some(&json!(notes)));
        for index in 0..MAX_AT_ONCE + 1 {
            let path = write(&dir, &format!("{index}.png"), &bytes(samples::PNG));
            pictures.look(format!("field f{index}"), Some(&json!(path)));
        }
        let lines = pictures.lines();
        assert_eq!(pictures.looked(), MAX_AT_ONCE);
        assert_eq!(pictures.found.len(), MAX_AT_ONCE + 2);
        assert_eq!(lines.matches("[picture shown: ").count(), MAX_AT_ONCE - 1);
        assert_eq!(
            lines
                .matches("at most 4 pictures are shown at once")
                .count(),
            2
        );
        assert_eq!(pictures.shown(), MAX_AT_ONCE - 1);
        assert_eq!(pictures.into_shown().len(), MAX_AT_ONCE - 1);

        // an act that shares its round with others has what they left
        let path = write(&dir, "last.png", &bytes(samples::PNG));
        let mut pictures = Pictures::with_room(1);
        pictures.look("field a".to_string(), Some(&json!(path)));
        pictures.look("field b".to_string(), Some(&json!(path)));
        assert_eq!(pictures.shown(), 1);
        let mut closed = Pictures::closed("no pictures today");
        closed.look("field a".to_string(), Some(&json!(path)));
        closed.look("field b".to_string(), Some(&json!("")));
        assert_eq!(
            closed.lines(),
            format!("\n[picture not shown: {path} (field a): no pictures today]")
        );
        let mut none = Pictures::with_room(0);
        none.look("field a".to_string(), Some(&json!(path)));
        assert_eq!(
            none.lines(),
            format!(
                "\n[picture not shown: {path} (field a): at most 4 pictures are shown at once]"
            )
        );
    }
}
