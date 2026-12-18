//! Images pasted or dropped into a message, and the composer thumbnail strip.
use std::{
    collections::VecDeque,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use fleet::prompt::ImageAttachment;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::gpui::{
    AnyElement, App, ClipboardEntry, ClipboardItem, Context, ExternalPaths, Image, ImageFormat,
    InteractiveElement, IntoElement, ParentElement, SharedString, Styled, WeakEntity, Window, div,
    img, px,
};
use image::ImageDecoder as _;

use crate::theme::{palette, size};

const MAX_BYTES: usize = 20 * 1024 * 1024;
const MAX_IMAGES: usize = 8;
const TOO_LARGE: &str = "This image is too large (20 MB limit).";
const OVER_LIMIT: &str = "Attach up to 8 images, totaling at most 20 MB.";

/// Where files can be dropped, by name, so the message box inside can light up
/// while they are held anywhere over it.
pub const DROP_AREA: &str = "image-drop-area";

#[derive(Clone)]
pub struct Attachment {
    pub wire: ImageAttachment,
    pub image: Arc<Image>,
}

#[derive(Default)]
pub struct AttachmentTray {
    pub images: Vec<Attachment>,
    pub error: Option<String>,
    /// Images still being read and scaled, so the limits count them too.
    preparing: usize,
    /// Each paste or drop still being read, oldest first, with what it came
    /// to once it is ready: they are added in the order they were made.
    batches: VecDeque<Option<Result<Vec<Attachment>, String>>>,
    /// How many batches were added, so a finished one finds its place.
    added: usize,
}
impl AttachmentTray {
    pub fn pending(&self) -> bool {
        self.preparing > 0
    }
    pub fn remove(&mut self, index: usize) {
        if index < self.images.len() {
            self.images.remove(index);
        }
        self.error = None;
    }
    pub fn restore(&mut self, wires: &[ImageAttachment]) -> bool {
        let images: Option<Vec<_>> = wires.iter().map(from_wire).collect();
        self.error = images
            .ok_or_else(|| "Could not restore these attachments.".into())
            .and_then(|images| append(&mut self.images, images))
            .err();
        self.error.is_none()
    }
}

pub trait HasAttachments: Sized + 'static {
    fn attachments(&mut self) -> &mut AttachmentTray;
    fn attachments_disabled(&self) -> bool {
        false
    }
    fn focus_message(&self, window: &mut Window, cx: &mut App);
}

pub fn paste_handler<T: HasAttachments>(
    this: WeakEntity<T>,
) -> impl Fn(&ClipboardItem, &mut Window, &mut App) -> bool {
    move |clipboard, _, cx| {
        let Some(sources) = pasted(clipboard) else {
            return false;
        };
        let _ = this.update(cx, |this, cx| attach(this, sources, cx));
        true
    }
}

/// Lets image files be dropped anywhere on `area`, into `this`'s message.
pub fn drop_area<E: InteractiveElement, T: HasAttachments>(area: E, this: WeakEntity<T>) -> E {
    area.group(DROP_AREA)
        .on_drop(move |files: &ExternalPaths, window, cx| {
            let sources = files.paths().iter().cloned().map(Source::File).collect();
            let _ = this.update(cx, |this, cx| {
                attach(this, sources, cx);
                this.focus_message(window, cx);
            });
        })
}

fn attach<T: HasAttachments>(this: &mut T, sources: Vec<Source>, cx: &mut Context<T>) {
    if this.attachments_disabled() {
        return;
    }
    let tray = this.attachments();
    cx.notify();
    // Before any is read: a drop can be a whole folder's worth of photos.
    let count = sources.len();
    if tray.images.len() + tray.preparing + count > MAX_IMAGES {
        tray.error = Some(OVER_LIMIT.into());
        return;
    }
    tray.preparing += count;
    tray.error = None;
    let batch = tray.added + tray.batches.len();
    tray.batches.push_back(None);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { load(sources) })
            .await;
        let _ = this.update(cx, |this, cx| {
            let tray = this.attachments();
            tray.preparing -= count;
            tray.batches[batch - tray.added] = Some(result);
            while let Some(Some(_)) = tray.batches.front() {
                let Some(Some(result)) = tray.batches.pop_front() else {
                    unreachable!()
                };
                tray.added += 1;
                // A batch that went in does not clear a later one's error.
                if let Err(error) = result.and_then(|images| append(&mut tray.images, images)) {
                    tray.error = Some(error);
                }
            }
            cx.notify();
        });
    })
    .detach();
}

enum Source {
    Bytes(Vec<u8>),
    File(PathBuf),
}

fn load(sources: Vec<Source>) -> Result<Vec<Attachment>, String> {
    sources
        .iter()
        .map(|source| match source {
            Source::Bytes(bytes) => normalize(bytes),
            Source::File(path) => read_file(path),
        })
        .collect()
}

fn read_file(path: &Path) -> Result<Attachment, String> {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy();
    if !is_image(path) {
        return Err(format!(
            "{name} is not an image. Only images can be attached."
        ));
    }
    let unreadable = |e: std::io::Error| format!("{name}: Could not read this file: {e}");
    let size = std::fs::metadata(path).map_err(unreadable)?.len();
    if size > MAX_BYTES as u64 {
        return Err(format!("{name}: {TOO_LARGE}"));
    }
    let bytes = std::fs::read(path).map_err(unreadable)?;
    normalize(&bytes).map_err(|e| format!("{name}: {e}"))
}

fn is_image(path: &Path) -> bool {
    image::ImageFormat::from_path(path).is_ok_and(|format| format.reading_enabled())
}

impl AttachmentTray {
    pub fn prompt(&self, text: String) -> fleet::prompt::Prompt {
        fleet::prompt::Prompt {
            text,
            images: self.images.iter().map(|image| image.wire.clone()).collect(),
        }
    }
}

fn normalize(bytes: &[u8]) -> Result<Attachment, String> {
    if bytes.len() > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits.clone());
    let unreadable = |e: image::ImageError| format!("Could not read this image: {e}");
    let mut decoder = reader.into_decoder().map_err(unreadable)?;
    // As `ImageReader::decode` does, which the orientation below rules out.
    limits.reserve(decoder.total_bytes()).map_err(unreadable)?;
    decoder.set_limits(limits).map_err(unreadable)?;
    // A phone's portrait photo is stored on its side, with a tag saying so,
    // and the tag is not kept in what is sent.
    let orientation = decoder.orientation().map_err(unreadable)?;
    let decoded = image::DynamicImage::from_decoder(decoder).map_err(unreadable)?;
    let mut decoded = if decoded.width().max(decoded.height()) > MAX_SIDE {
        decoded.thumbnail(MAX_SIDE, MAX_SIDE)
    } else {
        decoded
    };
    decoded.apply_orientation(orientation);
    let (bytes, format) = encode(&decoded)?;
    Ok(Attachment {
        wire: ImageAttachment::new(STANDARD.encode(&bytes), format.mime_type()),
        image: Arc::new(Image::from_bytes(format, bytes)),
    })
}

/// The longest side sent, as Skiff sends: sharp on any screen, and small
/// enough for other clients to read back from the daemon's copy.
const MAX_SIDE: u32 = 2000;

/// A PNG, or a JPEG when the PNG is more than another client may read back
/// (a photo, say): what a daemon keeps is read with a size limit.
fn encode(image: &image::DynamicImage) -> Result<(Vec<u8>, ImageFormat), String> {
    let mut png = Cursor::new(Vec::new());
    (image.write_to(&mut png, image::ImageFormat::Png)).map_err(|e| e.to_string())?;
    let png = png.into_inner();
    if png.len() as u64 <= fleet::images::MAX_IMAGE_BYTES {
        return Ok((png, ImageFormat::Png));
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&image.to_rgb8())
        .map_err(|e| e.to_string())?;
    Ok((jpeg, ImageFormat::Jpeg))
}

/// `None` leaves ordinary text paste to the textarea. Images take precedence
/// over text aliases such as a browser's copied image URL. Copied files are
/// attached only when all are images: for others, their paths are the text.
fn pasted(item: &ClipboardItem) -> Option<Vec<Source>> {
    let images: Vec<_> = (item.entries.iter())
        .filter_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(Source::Bytes(image.bytes.clone())),
            _ => None,
        })
        .collect();
    if !images.is_empty() {
        return Some(images);
    }
    let files: Vec<_> = (item.entries.iter())
        .filter_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(files) => Some(files.paths()),
            _ => None,
        })
        .flatten()
        .collect();
    (!files.is_empty() && files.iter().all(|path| is_image(path)))
        .then(|| files.into_iter().cloned().map(Source::File).collect())
}

fn append(current: &mut Vec<Attachment>, images: Vec<Attachment>) -> Result<(), String> {
    let bytes = current
        .iter()
        .chain(images.iter())
        .map(|image| image.image.bytes.len())
        .sum::<usize>();
    if current.len() + images.len() > MAX_IMAGES || bytes > MAX_BYTES {
        return Err(OVER_LIMIT.into());
    }
    current.extend(images);
    Ok(())
}

pub fn strip<T: HasAttachments>(images: &[Attachment], this: WeakEntity<T>) -> AnyElement {
    let p = palette();
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.))
        .children(images.iter().enumerate().map(|(i, image)| {
            let this = this.clone();
            div()
                .relative()
                .child(
                    super::conversation::fitted(img(image.image.clone()), px(72.), px(64.))
                        .rounded(px(6.)),
                )
                .child(
                    div().absolute().top(px(0.)).right(px(0.)).child(
                        Button::new(SharedString::from(format!("remove-image-{i}")))
                            .icon(Icon::empty().path("icons/x.svg"))
                            .ghost()
                            .xsmall()
                            .tooltip("Remove image")
                            .on_click(move |_, _, cx| {
                                let _ = this.update(cx, |this, cx| {
                                    if !this.attachments_disabled() {
                                        this.attachments().remove(i);
                                        cx.notify();
                                    }
                                });
                            }),
                    ),
                )
        }))
        .text_size(size::sm())
        .text_color(p.muted)
        .into_any_element()
}

pub fn decode(image: &ImageAttachment) -> Option<Arc<Image>> {
    let bytes = STANDARD.decode(image.data.as_bytes()).ok()?;
    let format = ImageFormat::from_mime_type(&image.mime_type)?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}
fn from_wire(wire: &ImageAttachment) -> Option<Attachment> {
    Some(Attachment {
        wire: wire.clone(),
        image: decode(wire)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_restore_keeps_the_existing_tray_when_it_would_exceed_limits() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let attachment = normalize(png.get_ref()).unwrap();
        let mut tray = AttachmentTray {
            images: vec![attachment.clone(); MAX_IMAGES],
            ..AttachmentTray::default()
        };
        assert!(!tray.restore(std::slice::from_ref(&attachment.wire)));
        assert_eq!(tray.images.len(), MAX_IMAGES);
        assert!(tray.error.is_some());
        tray.remove(0);
        assert!(tray.restore(&[attachment.wire]));
        assert_eq!(tray.images.len(), MAX_IMAGES);
        assert!(tray.error.is_none());
    }
    #[test]
    fn clipboard_png_is_preserved_as_sendable_image_and_text_paste_falls_through() {
        assert!(pasted(&ClipboardItem::new_string("hello".into())).is_none());
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let clipboard =
            ClipboardItem::new_image(&Image::from_bytes(ImageFormat::Png, png.into_inner()));
        let attachments = load(pasted(&clipboard).unwrap()).unwrap();
        let bytes = STANDARD
            .decode(attachments[0].wire.data.as_bytes())
            .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2, 3));
        assert_eq!(attachments[0].wire.mime_type, "image/png");
        assert!(normalize(b"broken").is_err());
        let mut full = vec![attachments[0].clone(); MAX_IMAGES];
        assert!(append(&mut full, attachments).is_err());
        assert_eq!(full.len(), MAX_IMAGES);
    }

    #[test]
    fn image_files_attach_and_a_paste_of_any_other_file_stays_text() {
        let dir = std::env::temp_dir().join(format!(
            "crusteo-attachments-{}",
            paseo_client::generate_client_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("Screen Shot.PNG");
        image::DynamicImage::new_rgba8(2, 3)
            .save_with_format(&shot, image::ImageFormat::Png)
            .unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "hello").unwrap();
        let fake = dir.join("fake.png");
        std::fs::write(&fake, "hello").unwrap();
        let copied = |paths: &[&PathBuf]| ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(
                    paths.iter().map(|path| path.to_path_buf()).collect(),
                )),
                ClipboardEntry::from(String::from("the paths")),
            ],
        };

        let images = load(pasted(&copied(&[&shot, &shot])).unwrap()).unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].wire.mime_type, "image/png");
        assert!(pasted(&copied(&[&notes])).is_none());
        assert!(pasted(&copied(&[&shot, &notes])).is_none());

        let refused = |path: &PathBuf| load(vec![Source::File(path.clone())]).err().unwrap();
        assert!(refused(&notes).starts_with("notes.txt is not an image"));
        assert!(refused(&fake).starts_with("fake.png: Could not read"));
        assert!(refused(&dir.join("gone.png")).starts_with("gone.png: Could not read"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_portrait_photo_stored_on_its_side_goes_upright() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image::RgbImage::new(4, 2))
            .unwrap();
        // EXIF orientation 6: turn a quarter clockwise to show it.
        let exif: &[u8] =
            b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut tagged = jpeg[..2].to_vec();
        tagged.extend([0xFF, 0xE1]);
        tagged.extend(((exif.len() + 2) as u16).to_be_bytes());
        tagged.extend(exif);
        tagged.extend(&jpeg[2..]);
        let sent = normalize(&tagged).unwrap().wire;
        let sent =
            image::load_from_memory(&STANDARD.decode(sent.data.as_bytes()).unwrap()).unwrap();
        assert_eq!((sent.width(), sent.height()), (2, 4));
    }

    #[test]
    fn large_pastes_are_scaled_down_and_a_photo_goes_as_jpeg() {
        let sent = |image: image::DynamicImage| {
            let mut png = Cursor::new(Vec::new());
            image.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let wire = normalize(png.get_ref()).unwrap().wire;
            let bytes = STANDARD.decode(wire.data.as_bytes()).unwrap();
            (
                wire.mime_type,
                image::load_from_memory(&bytes).unwrap(),
                bytes.len(),
            )
        };
        // A wide screenshot: flat colour, so still a small PNG.
        let (mime, image, _) = sent(image::DynamicImage::new_rgb8(4000, 1000));
        assert_eq!(mime, "image/png");
        assert_eq!((image.width(), image.height()), (MAX_SIDE, MAX_SIDE / 4));
        // Noise, as a photo is to PNG: too big for other clients as a PNG.
        let mut seed = 1u32;
        let noise = image::RgbImage::from_fn(MAX_SIDE, MAX_SIDE, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb(seed.to_le_bytes()[..3].try_into().unwrap())
        });
        let (mime, image, len) = sent(image::DynamicImage::ImageRgb8(noise));
        assert_eq!(mime, "image/jpeg");
        assert_eq!((image.width(), image.height()), (MAX_SIDE, MAX_SIDE));
        assert!(len as u64 <= fleet::images::MAX_IMAGE_BYTES, "{len}");
    }
}
