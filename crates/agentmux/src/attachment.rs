//! The images a caller attaches to a question.
//!
//! They are read once, before the store is touched, and a copy is kept in the turn's directory
//! beside the question.
//! Whatever launches or drives the delegate takes them from there, so the caller's file may change
//! or go as soon as the request returns.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::run::layout::TurnDir;

/// The most the images of one question may hold together, in bytes.
///
/// Room for several screenshots.
/// A CLI that echoes its input writes them into the turn's capture, which every reading of a
/// running turn reads again.
const MOST_BYTES: u64 = 10 * 1024 * 1024;

/// An image a question carried, as the transcript names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The name of the caller's file, without its directory.
    pub name: String,
    /// What the file holds, read from its content rather than its name.
    pub media_type: ImageType,
    /// How large it is.
    pub bytes: u64,
}

/// The image formats every CLI that takes images accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageType {
    /// PNG.
    #[serde(rename = "image/png")]
    Png,
    /// JPEG.
    #[serde(rename = "image/jpeg")]
    Jpeg,
}

impl ImageType {
    /// The media type, as every CLI names it.
    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    fn of(content: &[u8]) -> Option<Self> {
        if content.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if content.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else {
            None
        }
    }
}

/// Why a file cannot be attached.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    /// The file could not be read.
    #[error("cannot read the attachment {path}: {source}")]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// The path names no file, such as a directory.
    #[error("the attachment {0} is not a file")]
    NotAFile(PathBuf),
    /// The file holds no image a delegate takes.
    #[error(
        "the attachment {0} is neither a PNG nor a JPEG image. Only images can be attached: put \
         text in the question, or name a file the delegate can read"
    )]
    NotAnImage(PathBuf),
    /// The question's images are too large together.
    #[error(
        "the attachments hold more than {limit} MiB together, which {path} goes past. Attach fewer \
         or smaller images",
        limit = MOST_BYTES / (1024 * 1024)
    )]
    TooLarge {
        /// The file that went past the limit.
        path: PathBuf,
    },
}

/// An image read from the caller's file, not yet kept.
#[derive(Debug)]
pub(crate) struct Image {
    attachment: Attachment,
    content: Vec<u8>,
}

/// Read the images at `paths`, in their order.
pub(crate) fn read(paths: &[PathBuf]) -> Result<Vec<Image>, AttachmentError> {
    let mut left = MOST_BYTES;
    paths
        .iter()
        .map(|path| {
            let image = read_one(path, left)?;
            left = left.saturating_sub(image.attachment.bytes);
            Ok(image)
        })
        .collect()
}

fn read_one(path: &Path, most: u64) -> Result<Image, AttachmentError> {
    let unreadable = |source| AttachmentError::Unreadable {
        path: path.to_path_buf(),
        source,
    };
    // Asked before it is opened, since opening a named pipe waits for a writer.
    if !std::fs::metadata(path).map_err(unreadable)?.is_file() {
        return Err(AttachmentError::NotAFile(path.to_path_buf()));
    }
    let mut content = Vec::new();
    File::open(path)
        .and_then(|file| file.take(most.saturating_add(1)).read_to_end(&mut content))
        .map_err(unreadable)?;
    let bytes = u64::try_from(content.len()).unwrap_or(u64::MAX);
    if bytes > most {
        return Err(AttachmentError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    let media_type =
        ImageType::of(&content).ok_or_else(|| AttachmentError::NotAnImage(path.to_path_buf()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Image {
        attachment: Attachment {
            name,
            media_type,
            bytes,
        },
        content,
    })
}

/// Keep `images` in `turn`'s directory, where [`kept`] finds them too.
pub(crate) fn keep(turn: &TurnDir, images: &[Image]) -> std::io::Result<Vec<KeptImage>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    std::fs::create_dir(turn.attachments())?;
    let kept: Vec<KeptImage> = placed(turn, images.iter().map(|image| image.attachment.clone()));
    for (image, kept) in images.iter().zip(&kept) {
        std::fs::write(&kept.path, &image.content)?;
    }
    let record: Vec<&Attachment> = images.iter().map(|image| &image.attachment).collect();
    std::fs::write(
        turn.attachments_record(),
        serde_json::to_vec_pretty(&record)?,
    )?;
    Ok(kept)
}

/// An image a turn's directory keeps.
#[derive(Debug, Clone)]
pub(crate) struct KeptImage {
    pub(crate) attachment: Attachment,
    pub(crate) path: PathBuf,
}

impl KeptImage {
    /// The image as the CLIs that take it inside a message want it.
    pub(crate) fn base64(&self) -> std::io::Result<String> {
        std::fs::read(&self.path).map(|content| STANDARD.encode(content))
    }
}

/// The images kept with `turn`'s question, in the caller's order; none for most turns.
pub(crate) fn kept(turn: &TurnDir) -> std::io::Result<Vec<KeptImage>> {
    let record = match std::fs::read(turn.attachments_record()) {
        Ok(record) => record,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(placed(
        turn,
        serde_json::from_slice::<Vec<Attachment>>(&record)?,
    ))
}

/// Where `turn`'s directory keeps each of `attachments`: under its number, since the name of the
/// caller's file could be anything.
fn placed(turn: &TurnDir, attachments: impl IntoIterator<Item = Attachment>) -> Vec<KeptImage> {
    attachments
        .into_iter()
        .zip(1..)
        .map(|(attachment, number): (Attachment, u32)| KeptImage {
            path: turn
                .attachments()
                .join(format!("{number}.{}", attachment.media_type.extension())),
            attachment,
        })
        .collect()
}
