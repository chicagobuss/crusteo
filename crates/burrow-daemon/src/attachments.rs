//! Images, kept so every client can show them: those sent with a prompt, and
//! those an agent's reply names ([`crate::reply_images`]).
//!
//! Paseo records only a prompt's text: its images go to the provider and
//! no client but the sender ever sees them. Burrow keeps each image as a
//! file in `<home>/attachments` (a temporary directory without a home),
//! named by a hash of its bytes, lists them in the `user_message` as
//! `images: [{path, mimeType}]`, and serves them back through
//! `file_explorer_request`, as Paseo serves the image files its agents save.
//! Nothing else is served from there.

use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use burrow_provider::Image;
use fleet::images::MAX_IMAGE_BYTES;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::warn;

/// What a file outside the attachments is refused with: Paseo's words for
/// a path outside the workspace.
const OUTSIDE: &str = "Access outside of workspace is not allowed";

pub struct Attachments {
    dir: PathBuf,
    /// Where a client's uploaded files are (Paseo's `<home>/uploads`).
    uploads: PathBuf,
}

/// The largest uploaded image a prompt takes (`MAX_UPLOADED_IMAGE_BYTES`,
/// `file-upload/index.ts:11` at v0.19.1).
const MAX_UPLOADED_IMAGE_BYTES: u64 = 50 * 1024 * 1024;

impl Attachments {
    pub fn new(home: Option<&Path>, server_id: &str) -> Self {
        let (dir, uploads) = match home {
            Some(home) => (home.join("attachments"), home.join("uploads")),
            None => {
                let temp = std::env::temp_dir();
                let dir = temp.join(format!("burrow-attachments-{server_id}"));
                (dir, temp.join(format!("burrow-uploads-{server_id}")))
            }
        };
        Self { dir, uploads }
    }

    /// Keeps a prompt's images and returns the `user_message`'s `images`.
    /// One that cannot be decoded or written is left out, not the prompt.
    pub fn keep(&self, images: &[Image]) -> Vec<Value> {
        images
            .iter()
            .filter_map(|image| match self.keep_one(image) {
                Ok(path) => Some(json!({
                    "path": path.to_string_lossy(), "mimeType": image.mime_type,
                })),
                Err(error) => {
                    warn!(%error, "a prompt image was not kept");
                    None
                }
            })
            .collect()
    }

    /// [`keep`](Self::keep), for a prompt that is saved naming its images:
    /// one that cannot be written fails it, as Paseo's write of a queued
    /// message's image does (`queuedAttachments`, `session.ts:10144-10158`;
    /// Codex's M7 review 25). One that is not an image is left out.
    pub fn keep_all(&self, images: &[Image]) -> Result<Vec<Value>, String> {
        let mut kept = Vec::new();
        for image in images {
            if extension(&image.mime_type).is_none() || STANDARD.decode(image.data.trim()).is_err()
            {
                continue;
            }
            let path = self.keep_one(image)?;
            kept.push(json!({"path": path.to_string_lossy(), "mimeType": image.mime_type}));
        }
        Ok(kept)
    }

    /// The image an `uploaded_file` attachment with the role `image` names,
    /// read as Paseo reads one (`readUploadedImageFile`, `file-upload/
    /// index.ts:25-76` at v0.19.1): a regular file inside the uploads, of
    /// at most 50 MB, in Paseo's words when it is not.
    pub fn uploaded(&self, attachment: &Value) -> Result<Image, String> {
        const OUTSIDE_UPLOADS: &str = "Uploaded image path is outside the uploads directory.";
        let root = self.uploads.canonicalize().map_err(|_| OUTSIDE_UPLOADS)?;
        let path = attachment["path"].as_str().unwrap_or_default().trim();
        if path.is_empty() {
            return Err(OUTSIDE_UPLOADS.into());
        }
        let name = attachment["fileName"].as_str().unwrap_or_default();
        let missing = |error: std::io::Error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("Uploaded image not found: {name}"),
            _ => error.to_string(),
        };
        let file = Path::new(path).canonicalize().map_err(missing)?;
        if file == root || !file.starts_with(&root) {
            return Err(OUTSIDE_UPLOADS.into());
        }
        let metadata = std::fs::metadata(&file).map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("Uploaded image path is not a regular file.".into());
        }
        if metadata.len() > MAX_UPLOADED_IMAGE_BYTES {
            return Err(format!(
                "Uploaded image exceeds the {MAX_UPLOADED_IMAGE_BYTES} byte limit ({} bytes).",
                metadata.len()
            ));
        }
        let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
        let named = attachment["mimeType"].as_str().unwrap_or_default();
        let mime_type = sniff(&bytes).unwrap_or(named).to_string();
        Ok(Image {
            data: STANDARD.encode(bytes),
            mime_type,
        })
    }

    /// The images `kept` names (`[{path, mimeType}]`, as [`keep`](Self::keep)
    /// returns them), read back: for a saved message restored after a
    /// restart. One that is gone, or not in the attachments, is left out.
    pub fn images(&self, kept: &[Value]) -> Vec<Image> {
        let dir = self.dir.canonicalize().ok();
        kept.iter()
            .filter_map(|image| {
                let path = image["path"].as_str()?;
                let mime_type = image["mimeType"].as_str()?.to_string();
                let file = Path::new(path).canonicalize().ok()?;
                if file.parent() != dir.as_deref() {
                    warn!(path, "a saved message's image is not among the attachments");
                    return None;
                }
                match std::fs::read(&file) {
                    Ok(bytes) => Some(Image {
                        data: STANDARD.encode(bytes),
                        mime_type,
                    }),
                    Err(error) => {
                        warn!(path, %error, "a saved message's image is gone");
                        None
                    }
                }
            })
            .collect()
    }

    /// Keeps a copy of the image file at `path`, when it is one a client can
    /// show and is inside one of `folders`, links followed.
    pub fn keep_file(&self, path: &Path, folders: &[PathBuf]) -> Result<PathBuf, String> {
        use std::io::Read;
        let file = path.canonicalize().map_err(|e| e.to_string())?;
        let inside =
            |folder: &PathBuf| (folder.canonicalize()).is_ok_and(|folder| file.starts_with(folder));
        if !folders.iter().any(inside) {
            return Err(OUTSIDE.into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Opening a pipe would otherwise wait for a writer.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let opened = options.open(&file).map_err(|e| e.to_string())?;
        if !opened.metadata().is_ok_and(|m| m.is_file()) {
            return Err("not a regular file".into());
        }
        let mut bytes = Vec::new();
        (opened.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!("over {MAX_IMAGE_BYTES} bytes"));
        }
        let mime_type = sniff(&bytes).ok_or("not an image")?;
        self.keep_bytes(&bytes, extension(mime_type).ok_or("not an image type")?)
    }

    fn keep_one(&self, image: &Image) -> Result<PathBuf, String> {
        let extension = extension(&image.mime_type).ok_or("not an image type")?;
        let bytes = STANDARD
            .decode(image.data.trim())
            .map_err(|e| e.to_string())?;
        self.keep_bytes(&bytes, extension)
    }

    fn keep_bytes(&self, bytes: &[u8], extension: &str) -> Result<PathBuf, String> {
        let hash: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        burrow_provider::owner_only::folder(&self.dir).map_err(|e| e.to_string())?;
        let path = self.dir.join(format!("{hash}.{extension}"));
        if !path.is_file() {
            // Write then rename, so a reader never sees half an image; under
            // a name of its own, so two sends of the same image do not trip
            // over each other's (Codex's M7b review 24). The file there,
            // whoever wrote it, is the image.
            let unique = uuid::Uuid::new_v4();
            let temp = self.dir.join(format!("{hash}.{extension}.{unique}.tmp"));
            std::fs::write(&temp, bytes).map_err(|e| e.to_string())?;
            if let Err(error) = std::fs::rename(&temp, &path) {
                let _ = std::fs::remove_file(&temp);
                if !path.is_file() {
                    return Err(error.to_string());
                }
            }
        }
        Ok(path)
    }

    /// `file_explorer_request` for a kept image: `path`, or `path` within
    /// `cwd`. Returns the reply's `file`, or its `error`.
    pub fn read(&self, cwd: &str, path: &str, max_bytes: Option<u64>) -> Result<Value, String> {
        let requested = Path::new(cwd).join(path);
        let file = requested
            .canonicalize()
            .map_err(|_| "File not found".to_string())?;
        let dir = self.dir.canonicalize().map_err(|_| OUTSIDE.to_string())?;
        let name = (file.parent() == Some(dir.as_path()))
            .then(|| file.file_name().and_then(|name| name.to_str()))
            .flatten()
            .filter(|name| kept_name(name))
            .ok_or(OUTSIDE)?;
        let mime = name
            .rsplit_once('.')
            .and_then(|(_, ext)| mime_type(ext))
            .ok_or(OUTSIDE)?;
        let metadata = std::fs::metadata(&file).map_err(|e| e.to_string())?;
        if max_bytes.is_some_and(|max| metadata.len() > max) {
            return Err("File is too large to display".into());
        }
        let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
        let modified = metadata
            .modified()
            .map(|at| crate::clock::iso(at.into()))
            .unwrap_or_else(|_| crate::clock::now_iso());
        Ok(json!({
            "path": path,
            "kind": "image",
            "encoding": "base64",
            "content": STANDARD.encode(&bytes),
            "mimeType": mime,
            "size": bytes.len(),
            "modifiedAt": modified,
        }))
    }
}

/// `<sha256 hex>.<extension>`, as [`Attachments::keep`] names a file.
fn kept_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(hash, extension)| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && mime_type(extension).is_some()
    })
}

const TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("bmp", "image/bmp"),
    ("tiff", "image/tiff"),
    ("avif", "image/avif"),
    ("svg", "image/svg+xml"),
];

fn extension(mime_type: &str) -> Option<&'static str> {
    let mime_type = match mime_type {
        "image/jpg" => "image/jpeg",
        other => other,
    };
    TYPES.iter().find(|(_, m)| *m == mime_type).map(|(e, _)| *e)
}

fn mime_type(extension: &str) -> Option<&'static str> {
    TYPES.iter().find(|(e, _)| *e == extension).map(|(_, m)| *m)
}

/// The raster type `bytes` are, by their first bytes (`sniffRasterMimeType`,
/// `image-dimensions.ts:179-187` at v0.19.1).
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (Attachments, PathBuf) {
        let home = std::env::temp_dir().join(format!("burrow-att-{}", crate::ids::agent_id()));
        (Attachments::new(Some(&home), "srv_test"), home)
    }

    fn image(data: &[u8], mime: &str) -> Image {
        Image {
            data: STANDARD.encode(data),
            mime_type: mime.into(),
        }
    }

    #[test]
    fn a_file_is_kept_only_from_its_folders_and_only_if_it_is_an_image() {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
        let (attachments, home) = scratch();
        let (work, other) = (home.join("work"), home.join("other"));
        for dir in [&work, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let put = |path: PathBuf, bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let folders = [work.clone(), home.join("missing")];
        let keep = |path: &Path| attachments.keep_file(path, &folders);

        let shot = put(work.join("shot.txt"), PNG);
        let kept = keep(&shot).unwrap();
        assert_eq!(kept.extension().unwrap(), "png", "by what it is");
        std::fs::remove_file(&shot).unwrap();
        let read = attachments.read("", &kept.to_string_lossy(), None).unwrap();
        assert_eq!(read["content"], STANDARD.encode(PNG));

        let secret = put(other.join("secret.png"), PNG);
        assert_eq!(keep(&secret), Err(OUTSIDE.into()));
        assert_eq!(keep(&work.join("../other/secret.png")), Err(OUTSIDE.into()));
        assert!(keep(&work).is_err(), "a folder");
        assert!(keep(&work.join("gone.png")).is_err());
        assert!(keep(&put(work.join("notes.png"), b"password=1")).is_err());
        let mut big = PNG.to_vec();
        big.resize(MAX_IMAGE_BYTES as usize + 1, 0);
        assert!(keep(&put(work.join("big.png"), &big)).is_err());
        #[cfg(unix)]
        {
            let link = work.join("link.png");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert_eq!(keep(&link), Err(OUTSIDE.into()));
            let pipe = work.join("pipe.png");
            let made = std::process::Command::new("mkfifo").arg(&pipe).status();
            if made.is_ok_and(|status| status.success()) {
                assert!(keep(&pipe).is_err(), "and it does not wait");
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn kept_images_are_listed_and_read_back() {
        let (attachments, home) = scratch();
        let listed = attachments.keep(&[
            image(b"one", "image/png"),
            image(b"one", "image/png"),
            image(b"two", "image/jpg"),
            image(b"x", "text/plain"),
            Image {
                data: "not base64!".into(),
                mime_type: "image/png".into(),
            },
        ]);
        assert_eq!(listed.len(), 3, "{listed:?}");
        // The same bytes are one file.
        assert_eq!(listed[0], listed[1]);
        assert_eq!(listed[2]["mimeType"], "image/jpg");
        let path = listed[2]["path"].as_str().unwrap();
        assert!(path.ends_with(".jpg"), "{path}");
        let root = if cfg!(windows) { &path[..3] } else { "/" };
        let file = attachments.read(root, path, None).unwrap();
        assert_eq!(file["kind"], "image");
        assert_eq!(file["encoding"], "base64");
        assert_eq!(file["mimeType"], "image/jpeg");
        assert_eq!(
            STANDARD.decode(file["content"].as_str().unwrap()).unwrap(),
            b"two"
        );
        assert_eq!(
            attachments.read(root, path, Some(2)),
            Err("File is too large to display".into())
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Codex's M7b review 24: sends of the same new image at once all keep
    /// it.
    #[test]
    fn the_same_image_kept_at_once_is_kept_by_each() {
        let (attachments, home) = scratch();
        let attachments = std::sync::Arc::new(attachments);
        for round in 0..20u8 {
            let bytes = [b'r', round];
            let start = std::sync::Arc::new(std::sync::Barrier::new(4));
            let keepers: Vec<_> = (0..4)
                .map(|_| {
                    let (attachments, start) = (attachments.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        attachments.keep_all(&[image(&bytes, "image/png")])
                    })
                })
                .collect();
            for keeper in keepers {
                let kept = keeper.join().unwrap();
                assert_eq!(kept.map(|k| k.len()), Ok(1), "round {round}");
            }
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn nothing_else_is_served() {
        let (attachments, home) = scratch();
        let listed = attachments.keep(&[image(b"one", "image/png")]);
        let kept = PathBuf::from(listed[0]["path"].as_str().unwrap());
        let dir = kept.parent().unwrap();
        // Beside the images, under another name, or outside the directory.
        std::fs::write(dir.join("notes.png"), b"x").unwrap();
        std::fs::write(home.join("server-id"), b"srv").unwrap();
        for path in [
            dir.join("notes.png"),
            home.join("server-id"),
            dir.join("..").join("server-id"),
            dir.join("missing.png"),
        ] {
            let read = attachments.read("", &path.to_string_lossy(), None);
            assert!(read.is_err(), "{path:?} was served");
        }
        // A relative path is taken within `cwd`.
        let name = kept.file_name().unwrap().to_str().unwrap();
        assert!(attachments.read(&dir.to_string_lossy(), name, None).is_ok());
        std::fs::remove_dir_all(home).unwrap();
    }
}
