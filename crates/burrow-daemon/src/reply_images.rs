//! The images an agent's replies name, kept so clients can show them.
//!
//! A reply shows a picture as Markdown does, `![chart](/tmp/chart.png)`. The
//! file is copied among the [`crate::attachments`] as the reply is recorded,
//! and the reply's link made to point at the copy, as Paseo names the images
//! it saves for an agent. So each reply keeps the picture it was written
//! with, when the next one overwrites the file or it is cleaned up, and
//! clients still may read nothing but what Burrow keeps.
//!
//! A file that cannot be kept leaves the link as the agent wrote it.

use std::path::{Path, PathBuf};

use fleet::images::{ImageFile, images_in};
use serde_json::Value;
use tracing::debug;

use crate::attachments::Attachments;
use crate::daemon::Daemon;

/// Where agents' CLIs put the pictures they make, in the user's home.
const CLI_FOLDERS: [&str; 3] = [".gemini", ".cursor/projects", ".codex/generated_images"];

/// The reply an agent is writing, as it wrote it: a piece of it alone does
/// not say whether it is inside a code block.
#[derive(Debug, Default)]
pub struct Reply {
    turn: Option<String>,
    message: Option<String>,
    text: String,
}

impl Reply {
    /// Takes the next row of `agent_id`'s timeline and, for a piece of a
    /// reply, points the images in it at copies Burrow keeps.
    pub fn row(&mut self, daemon: &Daemon, agent_id: &str, turn: Option<&str>, item: &mut Value) {
        let message = item["messageId"].as_str();
        // As a timeline joins pieces: what follows a tool or a thought is a
        // reply of its own, whatever its id.
        if item["type"] != "assistant_message" {
            *self = Self::default();
            return;
        }
        let same = message.is_none() || self.message.as_deref() == message;
        if self.turn.as_deref() != turn || !same {
            *self = Self {
                turn: turn.map(str::to_string),
                message: message.map(str::to_string),
                text: String::new(),
            };
        }
        let piece = item["text"].as_str().unwrap_or_default();
        let before = self.text.len();
        self.text.push_str(piece);
        if !piece.contains("](") {
            return;
        }
        let (cwd, folders) = folders(daemon, agent_id);
        let keep = || with_kept(&self.text, before, &cwd, &folders, &daemon.attachments);
        if let Some(shown) = off_the_runtime(keep) {
            item["text"] = shown.into();
        }
    }
}

/// Runs `work`, which reads files, without holding up the other tasks of the
/// thread it is on. In order with the rows, so not on a thread of its own.
fn off_the_runtime<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// An agent's folder, and those its replies may show pictures from.
fn folders(daemon: &Daemon, agent_id: &str) -> (String, Vec<PathBuf>) {
    let (cwd, workspace) = daemon.read(|store| {
        let agent = store.agent(agent_id);
        let workspace = agent
            .and_then(|agent| agent.workspace_id.as_deref())
            .and_then(|id| store.workspace(id))
            .map(|workspace| PathBuf::from(&workspace.cwd));
        (agent.map(|a| a.cwd.clone()).unwrap_or_default(), workspace)
    });
    let mut folders = vec![std::env::temp_dir()];
    folders.extend((!cwd.is_empty()).then(|| PathBuf::from(&cwd)));
    folders.extend(workspace);
    #[cfg(unix)]
    folders.extend(["/tmp", "/var/tmp"].map(PathBuf::from));
    if let Some(home) = user_home() {
        folders.extend(CLI_FOLDERS.map(|folder| home.join(folder)));
    }
    (cwd, folders)
}

fn user_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home)).filter(|home| home.is_absolute())
}

/// `text` from `from` on, with the images there pointing at kept copies.
/// `None` when none does.
fn with_kept(
    text: &str,
    from: usize,
    cwd: &str,
    folders: &[PathBuf],
    attachments: &Attachments,
) -> Option<String> {
    let mut shown = String::new();
    let mut done = from;
    for image in images_in(text) {
        let Some(at) = image.at.filter(|at| at.start >= done) else {
            continue;
        };
        if image.maybe_code && !text[at.end..].contains('\n') {
            continue;
        }
        let Some(file) = ImageFile::from_source(&image.destination, Some(cwd)) else {
            continue;
        };
        let kept = match attachments.keep_file(&on_this_host(&file), folders) {
            Ok(kept) => kept,
            Err(error) => {
                debug!(path = file.path, error, "an image in a reply was not kept");
                continue;
            }
        };
        shown.push_str(&text[done..at.start]);
        shown.push_str(&destination(&kept));
        if !image.titled
            && let Some(title) = title(&image.destination)
        {
            shown.push_str(&title);
        }
        done = at.end;
    }
    (done > from).then(|| shown + &text[done..])
}

fn on_this_host(file: &ImageFile) -> PathBuf {
    match (file.cwd.as_str(), user_home()) {
        ("~", Some(home)) => home.join(file.path[1..].trim_start_matches(['/', '\\'])),
        (cwd, _) => Path::new(cwd).join(&file.path),
    }
}

/// `path` as a Markdown destination. Windows takes `/` too, where a `\`
/// before some names would be read as an escape.
fn destination(path: &Path) -> String {
    // Burrow's home may be given relative to where it was started.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let path = match cfg!(windows) {
        true => path.to_string_lossy().replace('\\', "/"),
        false => path.to_string_lossy().into_owned(),
    };
    match path.contains([' ', '(', ')']) {
        true => format!("<{path}>"),
        false => path,
    }
}

/// The image's title: where the agent said the file is, which the link no
/// longer does. None for a path that would need escaping.
fn title(destination: &str) -> Option<String> {
    let plain = !destination.contains(['"', '\\', '(', ')', '<', '>']);
    plain.then(|| format!(" \"{destination}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_block_is_one_across_the_pieces_of_a_reply_and_ends_with_it() {
        let dir = std::env::temp_dir().join(format!("burrow-reply-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"\x89PNG\r\n\x1a\na").unwrap();
        let link = format!(
            "![it]({})",
            dir.join("a.png").to_string_lossy().replace('\\', "/")
        );
        let daemon = Daemon::new(crate::Config::ephemeral());
        let mut reply = Reply::default();
        let mut changes = |kind: &str, id: Option<&str>, text: &str| {
            let mut item = serde_json::json!({"type": kind, "text": text, "messageId": id});
            reply.row(&daemon, "agt", Some("t"), &mut item);
            item["text"] != text
        };
        assert!(!changes("assistant_message", Some("m"), "```\n"));
        assert!(!changes("assistant_message", Some("m"), &link));
        assert!(!changes("assistant_message", None, &link), "the same reply");
        assert!(!changes("tool_call", None, ""));
        assert!(
            changes("assistant_message", Some("m"), &link),
            "after a tool"
        );
        assert!(!changes("assistant_message", Some("m"), "\n```\n"));
        assert!(
            changes("assistant_message", Some("n"), &link),
            "another reply"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_points_at_the_copy_and_still_says_where_the_file_was() {
        let dir = std::env::temp_dir().join(format!("burrow-reply-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"\x89PNG\r\n\x1a\na").unwrap();
        // A home whose path needs care in a link.
        let attachments = Attachments::new(Some(&dir.join("my home (1)")), "srv");
        let cwd = dir.to_string_lossy().into_owned();
        let show = |text: &str, from| {
            with_kept(text, from, &cwd, std::slice::from_ref(&dir), &attachments)
        };

        let shown = show("See ![it](a.png) and ![gone](b.png).", 0).unwrap();
        assert!(shown.starts_with("See ![it](<"), "{shown}");
        assert!(
            shown.ends_with("> \"a.png\") and ![gone](b.png)."),
            "{shown}"
        );
        // A client finds the copy by the same rules.
        let (files, _) = fleet::images::markdown_files(&shown, Some("/elsewhere"));
        assert!(
            attachments
                .read(&files[0].cwd, &files[0].path, None)
                .is_ok()
        );

        // The agent's own title stays, and code is not touched.
        let shown = show("![it](a.png \"Mine\")", 0).unwrap();
        assert!(shown.ends_with("> \"Mine\")"), "{shown}");
        assert_eq!(show("`![it](a.png)`", 0), None);
        let code = "```\n![it](a.png)\n";
        assert_eq!(
            show(code, code.find('!').unwrap()),
            None,
            "begun in an earlier piece"
        );
        assert_eq!(show("![it](https://example.com/a.png)", 0), None);
        assert_eq!(show("like `![it](a.png)", 0), None, "it may be in code");
        assert!(show("like ` ![it](a.png)\n", 0).is_some(), "it is not");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
