//! Images a daemon keeps as files rather than sending inline, and how to
//! read them back.
//!
//! Two kinds reach a conversation this way. Paseo saves an agent's image
//! output to a file and puts a Markdown image naming it in the reply. Burrow
//! keeps a prompt's images as files and lists them in the `user_message` as
//! `images: [{path, mimeType}]`. Paseo's own `user_message` carries no images
//! at all, so a prompt image sent from another client never reaches here.
//! Both kinds are read with `file_explorer_request`, as Paseo's app reads them.

use std::ops::Range;

use serde_json::Value;

use crate::prompt::ImageAttachment;

/// The largest image read. Its base64 must fit in one WebSocket frame, and
/// the daemon refuses anything bigger instead of sending it.
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// A file on a daemon's host, read with `file_explorer_request`: `path`
/// within `cwd`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageFile {
    pub cwd: String,
    pub path: String,
}

impl ImageFile {
    /// A file a `user_message` lists, `{path, mimeType}`; `None` for an
    /// inline image (`{data, mimeType}`) or a path that is not absolute.
    pub fn listed(image: &Value) -> Option<Self> {
        if image.get("data").is_some() {
            return None;
        }
        let path = image["path"].as_str()?.trim();
        Some(Self {
            cwd: filesystem_root(path)?,
            path: path.to_string(),
        })
    }

    /// The file a Markdown image's destination names, resolved as Paseo's
    /// app does: a `file:` URI or an absolute path is read from its
    /// filesystem's root, a home path from `~`, and a relative one from the
    /// agent's `cwd`. `None` for web and `data:` images, which need no daemon.
    pub fn from_source(source: &str, cwd: Option<&str>) -> Option<Self> {
        let source = source.trim();
        let scheme = source.split_once(':').map(|(s, _)| s.to_ascii_lowercase());
        if matches!(
            scheme.as_deref(),
            Some("http" | "https" | "data" | "blob" | "mailto")
        ) {
            return None;
        }
        let path = match source.strip_prefix("file://") {
            Some(rest) => file_uri_path(rest),
            None => source.to_string(),
        };
        if path.is_empty() {
            return None;
        }
        if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
            return Some(Self {
                cwd: "~".into(),
                path,
            });
        }
        if let Some(root) = filesystem_root(&path) {
            return Some(Self { cwd: root, path });
        }
        let cwd = cwd
            .map(str::trim)
            .filter(|cwd| filesystem_root(cwd).is_some())?;
        Some(Self {
            cwd: cwd.to_string(),
            path,
        })
    }

    pub fn request(&self) -> Value {
        crate::requests::read_file(&self.cwd, &self.path, MAX_IMAGE_BYTES)
    }

    /// The file's name, for a saved copy.
    pub fn file_name(&self) -> &str {
        self.path
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("image")
    }
}

/// The image in a `file_explorer_response` payload, or why there is none.
pub fn image_from_reply(payload: &Value) -> Result<ImageAttachment, String> {
    if let Some(error) = payload["error"].as_str() {
        return Err(error.to_string());
    }
    let file = &payload["file"];
    if file.is_null() {
        return Err("File unavailable.".into());
    }
    let mime = file["mimeType"].as_str().unwrap_or_default();
    match (
        file["kind"].as_str(),
        file["encoding"].as_str(),
        file["content"].as_str(),
    ) {
        (Some("image"), Some("base64"), Some(content))
            if mime.starts_with("image/") && !content.is_empty() =>
        {
            Ok(ImageAttachment::new(content, mime))
        }
        _ => Err("Not an image.".into()),
    }
}

/// The files a reply's Markdown images name, each once, and each such
/// image's destination with the index of its file. Web and `data:` images
/// are left out: they need no daemon.
pub fn markdown_files(text: &str, cwd: Option<&str>) -> (Vec<ImageFile>, Vec<(String, usize)>) {
    let mut files: Vec<ImageFile> = Vec::new();
    let mut sources = Vec::new();
    for source in markdown_images(text) {
        let Some(file) = ImageFile::from_source(&source, cwd) else {
            continue;
        };
        let index = match files.iter().position(|known| *known == file) {
            Some(index) => index,
            None => {
                files.push(file);
                files.len() - 1
            }
        };
        if !sources.iter().any(|(known, _)| *known == source) {
            sources.push((source, index));
        }
    }
    (files, sources)
}

/// The destinations of the Markdown images in `text`, `![alt](dest)` and
/// `<img src="dest">`, outside code. Backslash escapes are undone, as a
/// Markdown parser does, so each matches what a renderer is handed.
pub fn markdown_images(text: &str) -> Vec<String> {
    (images_in(text).into_iter())
        .map(|image| image.destination)
        .collect()
}

/// A Markdown image in a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownImage {
    pub destination: String,
    /// Where the destination is written in the text, its `<…>` included.
    /// `None` for an `<img>` tag's.
    pub at: Option<Range<usize>>,
    /// A title follows the destination.
    pub titled: bool,
    /// A backtick before it on its line is not closed yet: in a text with more
    /// to come, it may turn out to be in code.
    pub maybe_code: bool,
}

/// The images [`markdown_images`] finds, and where.
pub fn images_in(text: &str) -> Vec<MarkdownImage> {
    if !text.contains("![") && !text.contains("<img") {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut start = 0;
    for whole in text.split_inclusive('\n') {
        let line = whole.trim_end_matches(['\n', '\r']);
        let line_at = start;
        start += whole.len();
        let trimmed = line.trim_start();
        let run = |mark: char| trimmed.chars().take_while(|c| *c == mark).count();
        if let Some((mark, opened)) = fence {
            // Closed by as many marks and nothing after them, so that a longer
            // fence can show a shorter one.
            let marks = run(mark);
            if marks >= opened && trimmed[marks..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(mark) = ['`', '~'].into_iter().find(|mark| run(*mark) >= 3) {
            let marks = run(mark);
            // Backticks with another after them are a code span.
            if mark == '~' || !trimmed[marks..].contains('`') {
                fence = Some((mark, marks));
                continue;
            }
        }
        line_images(line, line_at, &mut found);
    }
    found
}

/// The longest image link waited for: longer than any path, shorter than a
/// picture written into the text as a `data:` URL.
const UNFINISHED_MAX: usize = 4096;

/// Where an image that the end of `text` is in the middle of writing begins:
/// for a reply that comes in pieces, so one is not shown, or read, by half.
pub fn unfinished_image(text: &str) -> Option<usize> {
    let line_at = text.rfind('\n').map_or(0, |at| at + 1);
    let line = &text[line_at..];
    let bytes = line.as_bytes();
    let mut i = 0;
    let at = loop {
        match bytes.get(i)? {
            b'\\' => i += 2,
            b'`' => match code_span(line, i) {
                Some(end) => i = end,
                // The image may be in code: its closing backtick tells.
                None if line[i..].contains("![") => break i,
                None => i += line[i..].bytes().take_while(|b| *b == b'`').count(),
            },
            b'!' if i + 1 == bytes.len() => break i,
            b'!' if bytes[i + 1] == b'[' => {
                let rest = &line[i + 2..];
                match image_destination(rest) {
                    Some(link) => i += 2 + link.end,
                    None if may_be_image(rest) => break i,
                    None => i += 2,
                }
            }
            _ => i += 1,
        }
    };
    (line.len() - at <= UNFINISHED_MAX).then_some(line_at + at)
}

/// Where the code span that the backticks at `at` open ends; `None` when
/// nothing on the line closes it.
fn code_span(line: &str, at: usize) -> Option<usize> {
    let run = line[at..].bytes().take_while(|b| *b == b'`').count();
    let inside = at + run;
    (line[inside..].find(&line[at..inside])).map(|end| inside + end + run)
}

/// Whether what follows a `![`, not yet an image, can still become one.
fn may_be_image(rest: &str) -> bool {
    match alt_end(rest) {
        None => true,
        Some(close) => {
            let after = &rest[close + 1..];
            after.is_empty() || after.starts_with('(')
        }
    }
}

fn line_images(line: &str, line_at: usize, found: &mut Vec<MarkdownImage>) {
    let bytes = line.as_bytes();
    let mut maybe_code = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                i = code_span(line, i).unwrap_or_else(|| {
                    maybe_code = true;
                    i + bytes[i..].iter().take_while(|&&b| b == b'`').count()
                });
            }
            b'!' if bytes.get(i + 1) == Some(&b'[') => match image_destination(&line[i + 2..]) {
                Some(link) => {
                    let from = line_at + i + 2;
                    found.push(MarkdownImage {
                        destination: link.destination,
                        at: Some(from + link.at.start..from + link.at.end),
                        titled: link.titled,
                        maybe_code,
                    });
                    i += 2 + link.end;
                }
                None => i += 2,
            },
            b'<' if bytes.len() > i + 4 && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"img") => {
                let tag_end = line[i..].find('>').map_or(line.len(), |end| i + end);
                if let Some(src) = html_src(&line[i..tag_end]) {
                    found.push(MarkdownImage {
                        destination: src,
                        at: None,
                        titled: false,
                        maybe_code,
                    });
                }
                i = tag_end + 1;
            }
            _ => i += 1,
        }
    }
}

/// Where the alt text that begins `rest` ends: its `]`.
fn alt_end(rest: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut chars = rest.char_indices();
    loop {
        let (at, c) = chars.next()?;
        match c {
            '\\' => {
                chars.next();
            }
            '[' => depth += 1,
            ']' if depth == 0 => return Some(at),
            ']' => depth -= 1,
            _ => {}
        }
    }
}

struct ImageLink {
    destination: String,
    /// Where the destination is, and where the link ends.
    at: Range<usize>,
    end: usize,
    titled: bool,
}

/// After `![`: the alt text, `](`, and the destination up to its `)` or
/// title.
fn image_destination(rest: &str) -> Option<ImageLink> {
    let close = alt_end(rest)?;
    let after = rest[close + 1..].strip_prefix('(')?;
    let start = close + 2;
    let leading = after.len() - after.trim_start().len();
    let body = &after[leading..];
    if let Some(angled) = body.strip_prefix('<') {
        let end = angled.find('>')?;
        let tail = angled[end + 1..].find(')')?;
        let from = start + leading;
        return Some(ImageLink {
            destination: unescape(&angled[..end]),
            at: from..from + end + 2,
            end: from + 1 + end + 1 + tail + 1,
            titled: !angled[end + 1..end + 1 + tail].trim().is_empty(),
        });
    }
    let mut dest = String::new();
    let link = |destination, at, end, titled| {
        let from = start + leading;
        Some(ImageLink {
            destination,
            at: from..from + at,
            end: from + end,
            titled,
        })
    };
    let mut parens = 0usize;
    let mut chars = body.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => match chars.peek() {
                Some(&(_, next)) if next.is_ascii_punctuation() => {
                    dest.push(next);
                    chars.next();
                }
                _ => dest.push('\\'),
            },
            '(' => {
                parens += 1;
                dest.push(c);
            }
            ')' if parens == 0 => return link(dest, at, at + 1, false),
            ')' => {
                parens -= 1;
                dest.push(c);
            }
            c if c.is_whitespace() => {
                // A title follows; the destination has ended.
                let tail = body[at..].find(')')?;
                let titled = !body[at..at + tail].trim().is_empty();
                return link(dest, at, at + tail + 1, titled);
            }
            c => dest.push(c),
        }
    }
    None
}

fn html_src(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let at = lower.find("src=")? + 4;
    let value = &tag[at..];
    let src = match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split(quote).next()?,
        _ => value
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()?,
    };
    (!src.is_empty()).then(|| src.to_string())
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(next)) if next.is_ascii_punctuation() => {
                out.push(*next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// The path a `file://` URI names, after its `file://`: `/C:/x` becomes
/// `C:/x`, and a host (`file://server/share/x`) a UNC path.
fn file_uri_path(rest: &str) -> String {
    let decoded = percent_decode(rest);
    if !rest.starts_with('/') {
        return format!("\\\\{}", decoded.replace('/', "\\"));
    }
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return decoded[1..].to_string();
    }
    decoded
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            )
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The root of the filesystem an absolute path is on: `/`, `C:/`, or a UNC
/// share. `None` for a relative path.
fn filesystem_root(path: &str) -> Option<String> {
    if path.starts_with("\\\\") || path.starts_with("//") {
        let parts: Vec<&str> = path[2..].split(['/', '\\']).take(2).collect();
        return (parts.len() == 2 && parts.iter().all(|p| !p.is_empty()))
            .then(|| format!("\\\\{}\\{}", parts[0], parts[1]));
    }
    if path.starts_with('/') {
        return Some("/".into());
    }
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
    .then(|| format!("{}/", &path[..2]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(cwd: &str, path: &str) -> Option<ImageFile> {
        Some(ImageFile {
            cwd: cwd.into(),
            path: path.into(),
        })
    }

    #[test]
    fn sources_resolve_as_paseos_app_reads_them() {
        // What Paseo's provider-image-output writes, on Linux and Windows.
        assert_eq!(
            ImageFile::from_source("file:///tmp/paseo-attachments-x1/ab%20c.png", None),
            file("/", "/tmp/paseo-attachments-x1/ab c.png")
        );
        assert_eq!(
            ImageFile::from_source("file:///C:/Users/sam/AppData/Local/Temp/a.png", None),
            file("C:/", "C:/Users/sam/AppData/Local/Temp/a.png")
        );
        assert_eq!(
            ImageFile::from_source("file://server/share/a.png", None),
            file("\\\\server\\share", "\\\\server\\share\\a.png")
        );
        assert_eq!(
            ImageFile::from_source("C:\\Temp\\a.png", None),
            file("C:/", "C:\\Temp\\a.png")
        );
        assert_eq!(
            ImageFile::from_source("~/shots/a.png", None),
            file("~", "~/shots/a.png")
        );
        assert_eq!(
            ImageFile::from_source("docs/a.png", Some("/home/dev/app")),
            file("/home/dev/app", "docs/a.png")
        );
        assert_eq!(ImageFile::from_source("docs/a.png", None), None);
        assert_eq!(ImageFile::from_source("docs/a.png", Some("relative")), None);
        for web in [
            "https://example.com/a.png",
            "HTTP://x/a.png",
            "data:image/png;base64,AA==",
        ] {
            assert_eq!(ImageFile::from_source(web, Some("/w")), None, "{web}");
        }
    }

    #[test]
    fn listed_files_are_absolute_paths_without_inline_data() {
        assert_eq!(
            ImageFile::listed(
                &json!({"path": "/home/dev/.burrow/attachments/ab.png", "mimeType": "image/png"})
            ),
            file("/", "/home/dev/.burrow/attachments/ab.png")
        );
        assert_eq!(
            ImageFile::listed(&json!({"data": "cG5n", "mimeType": "image/png"})),
            None
        );
        assert_eq!(ImageFile::listed(&json!({"path": "ab.png"})), None);
        assert_eq!(ImageFile::listed(&json!({"path": 3})), None);
        let request = ImageFile::listed(&json!({"path": "D:\\c\\attachments\\ab.png"}))
            .unwrap()
            .request();
        assert_eq!(request["type"], "file_explorer_request");
        assert_eq!(request["cwd"], "D:/");
        assert_eq!(request["mode"], "file");
        assert_eq!(request["maxBytes"], MAX_IMAGE_BYTES);
        assert!(request.get("acceptBinary").is_none());
    }

    #[test]
    fn replies_give_an_image_or_why_not() {
        let image = image_from_reply(&json!({"error": null, "file": {
            "kind": "image", "encoding": "base64", "content": "cG5n", "mimeType": "image/png"}}))
        .unwrap();
        assert_eq!(image, ImageAttachment::new("cG5n", "image/png"));
        assert_eq!(
            image_from_reply(&json!({"error": "File is too large to display", "file": null})),
            Err("File is too large to display".into())
        );
        assert!(image_from_reply(&json!({"error": null, "file": null})).is_err());
        assert!(
            image_from_reply(&json!({"file": {"kind": "binary", "encoding": "none",
                "mimeType": "application/octet-stream"}}))
            .is_err()
        );
        assert!(
            image_from_reply(&json!({"file": {"kind": "text", "encoding": "utf-8",
                "content": "hi", "mimeType": "text/plain"}}))
            .is_err()
        );
    }

    #[test]
    fn an_image_says_where_its_destination_is() {
        let text = "One ![a](/tmp/a.png)\r\n```\n![no](x.png)\n```\nthen \
                    ![b [c]](</tmp/b c.png> \"B\") and ![d]( /tmp/d.png ) <img src='e.png'>";
        let found = images_in(text);
        let written: Vec<Option<&str>> = (found.iter())
            .map(|image| image.at.clone().map(|at| &text[at]))
            .collect();
        assert_eq!(
            written,
            [
                Some("/tmp/a.png"),
                Some("</tmp/b c.png>"),
                Some("/tmp/d.png"),
                None
            ]
        );
        let titled: Vec<bool> = found.iter().map(|image| image.titled).collect();
        assert_eq!(titled, [false, true, false, false]);
    }

    #[test]
    fn a_longer_fence_holds_a_shorter_one() {
        let text = "````\n```\n![no](a.png)\n```\n![no](b.png)\n````\n![yes](c.png)";
        assert_eq!(markdown_images(text), ["c.png"]);
        assert_eq!(markdown_images("```` x ` ````\n![yes](a.png)"), ["a.png"]);
    }

    #[test]
    fn an_image_still_being_written_is_seen_at_every_cut() {
        let text = "Look: ![the chart](/tmp/a.png) there";
        let (from, to) = (text.find('!').unwrap(), text.find(") there").unwrap() + 1);
        for cut in 1..text.len() {
            let want = (cut > from && cut < to).then_some(from);
            assert_eq!(unfinished_image(&text[..cut]), want, "{:?}", &text[..cut]);
        }
        // One with another in its alt text, and one that may be in code.
        let nested = "![a ![b](c.png)](d.png)";
        for cut in 1..nested.len() {
            assert_eq!(
                unfinished_image(&nested[..cut]),
                Some(0),
                "{:?}",
                &nested[..cut]
            );
        }
        assert_eq!(unfinished_image("so `![a](b.png)"), Some(3));
        assert_eq!(unfinished_image("so `![a](b.png)`"), None);
        assert_eq!(unfinished_image("so `![a](b.png)\n"), None);
        // Not an image after all, or one too long to wait for.
        for done in ["![allow(x)]\n", "![a] b", "![a][ref]", "![a](b\nc"] {
            assert_eq!(unfinished_image(done), None, "{done:?}");
        }
        let data = format!("![a](data:image/png;base64,{}", "A".repeat(5000));
        assert_eq!(unfinished_image(&data), None);
    }

    #[test]
    fn markdown_images_are_found_outside_code_and_unescaped() {
        // As Paseo renders a materialized image: escaped and on its own.
        let text = "Here it is:\n\n![Image](file:///tmp/paseo-attachments-x/a\\)b.png)\n\nDone.";
        assert_eq!(
            markdown_images(text),
            ["file:///tmp/paseo-attachments-x/a)b.png"]
        );
        let text = "![one](a.png \"title\") and ![two [nested]](<b c.png>) and \
                    <img src=\"d.png\" width=\"8\"> and `![code](no.png)`\n\
                    ```\n![fenced](no.png)\n```\n![last](e(1).png)";
        assert_eq!(
            markdown_images(text),
            ["a.png", "b c.png", "d.png", "e(1).png"]
        );
        assert!(markdown_images("no images [link](x.png) here").is_empty());
        assert!(markdown_images("![broken](").is_empty());
        assert!(markdown_images("ends with ![").is_empty());
    }

    #[test]
    fn a_replys_files_are_listed_once_with_every_destination_naming_them() {
        let text = "![a](file:///tmp/p/a.png) ![again](/tmp/p/a.png) ![web](https://example.com/w.png) \
                    ![rel](shots/b.png) ![a](file:///tmp/p/a.png)";
        let (files, sources) = markdown_files(text, Some("/home/dev/app"));
        assert_eq!(
            files,
            [
                file("/", "/tmp/p/a.png").unwrap(),
                file("/home/dev/app", "shots/b.png").unwrap()
            ]
        );
        assert_eq!(
            sources,
            [
                ("file:///tmp/p/a.png".to_string(), 0),
                ("/tmp/p/a.png".to_string(), 0),
                ("shots/b.png".to_string(), 1)
            ]
        );
        assert_eq!(markdown_files("plain text", None), (Vec::new(), Vec::new()));
    }

    #[test]
    fn file_names_come_from_either_separator() {
        assert_eq!(file("/", "/a/b/c.png").unwrap().file_name(), "c.png");
        assert_eq!(file("C:/", "C:\\a\\d.png").unwrap().file_name(), "d.png");
        assert_eq!(file("/", "/a/").unwrap().file_name(), "image");
    }
}
