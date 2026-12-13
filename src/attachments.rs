//! Images in threads, on the app side: taking an image in (a file, a paste, an agent's tool
//! result) off the main thread, and turning a stored one back into a texture for the view.
//!
//! The bytes live in `agent_kit::attachments::BlobStore` (content addressed, `0600`). Everything
//! else carries an [`AttachmentRef`]. Decoding untrusted bytes is bounded there
//! (`normalise`), and only its re-encoded output is ever shown.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use agent_core::attachment::{AttachmentRef, Origin, ToolImageSource};
use agent_kit::attachments::BlobStore;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gdk, gio, glib};
use tokio::sync::oneshot;

use crate::chat::PromptImage;

/// Where the app keeps images, or `None` when no data folder can be named.
pub fn blob_store() -> Option<BlobStore> {
    BlobStore::default_location().map(BlobStore::new)
}

/// An image taken in for a message, ready to send: built on a worker (so `Send`), turned into a
/// [`PromptImage`] on the main thread.
pub struct Staged {
    pub meta: AttachmentRef,
    pub path: String,
    pub data_base64: String,
}

impl Staged {
    pub fn into_prompt_image(self) -> PromptImage {
        PromptImage {
            meta: self.meta,
            path: self.path,
            data_base64: self.data_base64.into(),
        }
    }
}

/// What the user gave the composer.
pub enum Source {
    /// A file they picked or dropped.
    File(PathBuf),
    /// A pasted or dropped image, encoded on the worker (never on the main thread).
    Texture(gdk::Texture),
}

/// Takes `source` in on a worker: normalised (bounded decode, resized, metadata dropped), stored,
/// and encoded for sending. The error is a sentence the user can read.
pub async fn stage(source: Source) -> Result<Staged, String> {
    gio::spawn_blocking(move || stage_blocking(source))
        .await
        .unwrap_or_else(|_| Err("Couldn't read the image.".to_owned()))
}

fn stage_blocking(source: Source) -> Result<Staged, String> {
    let store =
        blob_store().ok_or_else(|| "There is no data folder to keep images in.".to_owned())?;
    let normalised = match source {
        Source::File(path) => store.ingest_path(&path, Origin::User),
        // Its pixels as they are, never through an encoded file whose size would be capped.
        Source::Texture(texture) => {
            let (width, height, rgba) = texture_rgba(&texture);
            store.ingest_rgba(width, height, rgba, None, Origin::User)
        }
    }
    .map_err(|e| e.to_string())?;
    let path = store
        .path_of(&normalised.meta)
        .ok_or_else(|| "The image could not be stored.".to_owned())?;
    Ok(Staged {
        data_base64: agent_kit::attachments::to_base64(&normalised.bytes),
        meta: normalised.meta,
        path: path.to_string_lossy().into_owned(),
    })
}

/// `texture`'s pixels as straight RGBA, rows packed: its width, height and bytes.
fn texture_rgba(texture: &gdk::Texture) -> (u32, u32, Vec<u8>) {
    let width = u32::try_from(texture.width()).unwrap_or(0);
    let height = u32::try_from(texture.height()).unwrap_or(0);
    let mut downloader = gdk::TextureDownloader::new(texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let row = width as usize * 4;
    let rgba = if stride == row {
        bytes.to_vec()
    } else {
        bytes
            .chunks(stride.max(1))
            .take(height as usize)
            .flat_map(|line| line.get(..row).unwrap_or(line).iter().copied())
            .collect()
    };
    (width, height, rgba)
}

/// Stores an image an agent's tool handed back ([`agent_core::event::Event::ToolImage`]) and
/// returns its ref. Blocking: call it on a worker. A file (Codex `imageView`) is one the agent
/// has already read and handed its model, so showing it discloses nothing new: it is read
/// wherever it is (a relative path against the thread's folder `cwd`), as a file the user picks
/// is (`BlobStore::ingest_path`: opened without blocking, regular only, under the size cap), and
/// its bytes, like any, are decoded under the same bounds as the user's.
pub fn ingest_tool_image(
    image: ToolImageSource,
    origin: Origin,
    cwd: &str,
) -> Result<AttachmentRef, String> {
    let store = blob_store().ok_or_else(|| "no data folder for images".to_owned())?;
    let normalised = match image {
        ToolImageSource::Inline { data_base64, .. } => {
            let bytes = agent_kit::attachments::from_base64(&data_base64)
                .map_err(|e| format!("the image was not valid base64: {e}"))?;
            store.ingest_bytes(&bytes, None, origin)
        }
        ToolImageSource::File { path } => {
            let named = std::path::Path::new(&path);
            let full = if named.is_absolute() {
                named.to_path_buf()
            } else if cwd.is_empty() {
                return Err(format!("{path} is relative and the thread has no folder"));
            } else {
                std::path::Path::new(cwd).join(named)
            };
            store.ingest_path(&full, origin)
        }
    }
    .map_err(|e| e.to_string())?;
    Ok(normalised.meta)
}

/// Stored images kept decoded, newest last, within a budget of bytes of pixels.
#[derive(Default)]
struct TextureCache {
    textures: HashMap<String, gdk::Texture>,
    order: VecDeque<String>,
    pixels: usize,
}

/// What decoded images may hold in memory at once (RGBA): a long thread's images are decoded
/// again when scrolled back to rather than all kept.
const CACHE_BUDGET: usize = 64 * 1024 * 1024;
/// The same for the tiles' small copies.
const THUMB_BUDGET: usize = 48 * 1024 * 1024;

fn pixel_bytes(texture: &gdk::Texture) -> usize {
    let w = usize::try_from(texture.width()).unwrap_or(0);
    let h = usize::try_from(texture.height()).unwrap_or(0);
    w.saturating_mul(h).saturating_mul(4)
}

impl TextureCache {
    fn get(&mut self, id: &str) -> Option<gdk::Texture> {
        let texture = self.textures.get(id)?.clone();
        self.order.retain(|k| k != id);
        self.order.push_back(id.to_owned());
        Some(texture)
    }

    /// Keeps `texture`, letting the oldest go past `budget` bytes of pixels.
    fn put(&mut self, id: &str, texture: gdk::Texture, budget: usize) {
        if self.textures.contains_key(id) {
            return;
        }
        self.pixels = self.pixels.saturating_add(pixel_bytes(&texture));
        self.textures.insert(id.to_owned(), texture);
        self.order.push_back(id.to_owned());
        while self.pixels > budget && self.order.len() > 1 {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(t) = self.textures.remove(&old) {
                self.pixels = self.pixels.saturating_sub(pixel_bytes(&t));
            }
        }
    }
}

thread_local! {
    static CACHE: RefCell<TextureCache> = RefCell::default();
    static THUMBS: RefCell<TextureCache> = RefCell::default();
}

/// The stored bytes of `r`, checked against its content address; the error is a sentence.
fn stored_bytes(r: &AttachmentRef) -> Result<Vec<u8>, String> {
    let store = blob_store().ok_or_else(|| "No data folder".to_owned())?;
    store.read(r).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "The image file was removed.".to_owned(),
        _ => format!("The image couldn't be read: {e}"),
    })
}

/// What a load answers: the texture, or a sentence saying why there is none.
type Loaded = Result<gdk::Texture, String>;

thread_local! {
    /// The loads being decoded now, by key, with everyone waiting for each.
    static LOADING: RefCell<HashMap<String, Vec<oneshot::Sender<Loaded>>>> = RefCell::default();
}

/// One decode for everyone asking for `key` while it runs: `decode` is run on a worker for the
/// first of them, and `keep` sees what it made. Its task is its own, so a caller that goes
/// takes nothing from the others, and a failure is kept by none.
async fn shared_load(
    key: String,
    decode: impl FnOnce() -> Loaded + Send + 'static,
    keep: impl FnOnce(&gdk::Texture) + 'static,
) -> Loaded {
    let unread = || "The image couldn't be read.".to_owned();
    let (send, answer) = oneshot::channel();
    let first = LOADING.with(|loading| {
        let mut loading = loading.borrow_mut();
        let waiting = loading.entry(key.clone()).or_default();
        waiting.push(send);
        waiting.len() == 1
    });
    if first {
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(decode)
                .await
                .unwrap_or_else(|_| Err("The image couldn't be read.".to_owned()));
            if let Ok(texture) = &loaded {
                keep(texture);
            }
            let waiting = LOADING.with(|loading| loading.borrow_mut().remove(&key));
            for one in waiting.into_iter().flatten() {
                // Gone meanwhile: nothing to tell.
                let _ = one.send(loaded.clone());
            }
        });
    }
    answer.await.unwrap_or_else(|_| Err(unread()))
}

/// A small copy of the stored image of `r`, its short side at most `edge` pixels, to draw as a
/// tile: [`texture`] would hold each at full size. Decoded on a worker, a few at a time.
pub async fn thumbnail(r: &AttachmentRef, edge: u32) -> Result<gdk::Texture, String> {
    let key = format!("{}@{edge}", r.id);
    if let Some(t) = THUMBS.with(|c| c.borrow_mut().get(&key)) {
        return Ok(t);
    }
    let (wanted, kept) = (r.clone(), key.clone());
    shared_load(
        key,
        move || {
            let bytes = stored_bytes(&wanted)?;
            let (width, height, rgba) =
                agent_kit::attachments::thumbnail(&bytes, edge).map_err(|e| e.to_string())?;
            // Held by its edge, so it always fits; a wrong size is said, never a panic.
            let side = |v: u32| i32::try_from(v).map_err(|_| "The image is too large.".to_owned());
            let (w, h) = (side(width)?, side(height)?);
            Ok(gdk::MemoryTexture::new(
                w,
                h,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(rgba),
                width as usize * 4,
            )
            .upcast())
        },
        move |t| THUMBS.with(|c| c.borrow_mut().put(&kept, t.clone(), THUMB_BUDGET)),
    )
    .await
}

/// The stored image of `r` as a texture, whole: from the cache, or read (checked against its
/// content address) and decoded on a worker. The error says why it is unavailable.
pub async fn texture(r: &AttachmentRef) -> Result<gdk::Texture, String> {
    if let Some(t) = CACHE.with(|c| c.borrow_mut().get(&r.id)) {
        return Ok(t);
    }
    let (wanted, id) = (r.clone(), r.id.clone());
    shared_load(
        r.id.clone(),
        move || {
            let bytes = stored_bytes(&wanted)?;
            gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes))
                .map_err(|e| format!("The image couldn't be decoded: {e}"))
        },
        move |t| CACHE.with(|c| c.borrow_mut().put(&id, t.clone(), CACHE_BUDGET)),
    )
    .await
}

/// The stored image of `r` as `mime`: its own bytes, or PNG made from them. Blocking.
fn image_as(r: &AttachmentRef, mime: &str) -> Result<Vec<u8>, String> {
    let bytes = stored_bytes(r)?;
    if mime == r.mime {
        return Ok(bytes);
    }
    let texture = gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes))
        .map_err(|e| format!("The image couldn't be decoded: {e}"))?;
    Ok(texture.save_to_png_bytes().to_vec())
}

/// What a tile's image drags out as: read from the store only once a drop asks for it, so no
/// tile holds the image for the drag it may never see.
pub fn drag_content(r: &AttachmentRef) -> gdk::ContentProvider {
    let content: StoredImageContent = glib::Object::new();
    content.imp().image.replace(Some(r.clone()));
    content.upcast()
}

mod content {
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::Pin;

    use agent_core::attachment::AttachmentRef;
    use gtk4::gdk::subclass::prelude::*;
    use gtk4::prelude::*;
    use gtk4::{gdk, gio, glib};

    #[derive(Default)]
    pub struct StoredImageContent {
        pub image: RefCell<Option<AttachmentRef>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for StoredImageContent {
        const NAME: &'static str = "AgentTerminalStoredImageContent";
        type Type = super::StoredImageContent;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for StoredImageContent {}

    impl ContentProviderImpl for StoredImageContent {
        fn formats(&self) -> gdk::ContentFormats {
            let mut mimes = vec!["image/png"];
            let image = self.image.borrow();
            if let Some(own) = image.as_ref().map(|r| r.mime.as_str()) {
                if own != "image/png" {
                    // First, as the one that costs nothing to give.
                    mimes.insert(0, own);
                }
            }
            gdk::ContentFormats::new(&mimes)
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            io_priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let (image, mime, stream) = (
                self.image.borrow().clone(),
                mime_type.to_owned(),
                stream.clone(),
            );
            Box::pin(async move {
                let failed = |why: &str| glib::Error::new(gio::IOErrorEnum::Failed, why);
                let Some(image) = image else {
                    return Err(failed("No image"));
                };
                let bytes = gio::spawn_blocking(move || super::image_as(&image, &mime))
                    .await
                    .unwrap_or_else(|_| Err("The image couldn't be read.".to_owned()))
                    .map_err(|why| failed(&why))?;
                match stream.write_all_future(bytes, io_priority).await {
                    Ok((_, _, None)) => Ok(()),
                    Ok((_, _, Some(e))) | Err((_, e)) => Err(e),
                }
            })
        }
    }
}

glib::wrapper! {
    pub struct StoredImageContent(ObjectSubclass<content::StoredImageContent>)
        @extends gdk::ContentProvider;
}

/// A private copy of `r` for another app to open (`$XDG_RUNTIME_DIR/agent-terminal/open/`), so an
/// external editor can never change or delete the stored one. Blocking: call it on a worker.
pub fn private_copy(r: &AttachmentRef) -> Result<PathBuf, String> {
    let store = blob_store().ok_or_else(|| "No data folder".to_owned())?;
    let bytes = store.read(r).map_err(|e| e.to_string())?;
    let dir = glib::user_runtime_dir().join("agent-terminal").join("open");
    agent_kit::attachments::write_private_copy(&dir, r, &bytes).map_err(|e| e.to_string())
}

/// Removes the private copies [`private_copy`] made (at quit).
pub fn remove_private_copies() {
    let dir = glib::user_runtime_dir().join("agent-terminal").join("open");
    agent_kit::attachments::remove_private_copies(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file an agent's tool names (Codex `imageView`) is shown wherever it is: inside the
    /// thread's folder, outside it (a temp folder), relative to the folder, or through a link.
    /// What is not an image file is refused and says why: a folder, a file that does not
    /// decode, a missing one, and a relative path with no folder. Inline bytes need no folder.
    #[test]
    fn a_viewed_file_is_shown_wherever_it_is() {
        use std::os::unix::fs::symlink;
        let png = agent_kit::attachments::from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .expect("png");
        let root = tempfile::tempdir().expect("dir");
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::write(work.join("chart.png"), &png).expect("chart");
        std::fs::write(root.path().join("away.png"), &png).expect("away");
        std::fs::write(root.path().join("notes.png"), b"not an image").expect("notes");
        symlink(root.path().join("away.png"), work.join("link.png")).expect("link");
        let cwd = work.to_string_lossy().into_owned();
        let file = |path: &str| ToolImageSource::File {
            path: path.to_owned(),
        };
        for (path, name) in [
            (
                work.join("chart.png").to_string_lossy().into_owned(),
                "chart.png",
            ),
            (
                root.path().join("away.png").to_string_lossy().into_owned(),
                "away.png",
            ),
            ("chart.png".to_owned(), "chart.png"),
            ("link.png".to_owned(), "link.png"),
        ] {
            let shown = ingest_tool_image(file(&path), Origin::ToolResult, &cwd)
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(shown.origin, Origin::ToolResult);
            assert_eq!(shown.name.as_deref(), Some(name));
        }
        for refused in [
            root.path().to_string_lossy().into_owned(),
            root.path().join("notes.png").to_string_lossy().into_owned(),
            root.path().join("gone.png").to_string_lossy().into_owned(),
        ] {
            let out = ingest_tool_image(file(&refused), Origin::ToolResult, &cwd);
            assert!(out.is_err(), "{refused}: {out:?}");
        }
        assert!(ingest_tool_image(file("chart.png"), Origin::ToolResult, "").is_err());
        let inline = ToolImageSource::Inline {
            mime: "image/png".into(),
            data_base64: agent_kit::attachments::to_base64(&png),
        };
        assert!(ingest_tool_image(inline, Origin::ToolResult, "").is_ok());
    }

    /// Loads of one key asked for together are one decode; one that goes leaves the others
    /// theirs, and a failure is asked for again.
    #[test]
    fn simultaneous_loads_of_one_image_decode_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let decodes = Arc::new(AtomicUsize::new(0));
                let load = |fail: bool| {
                    let decodes = decodes.clone();
                    shared_load(
                        "one".into(),
                        move || {
                            decodes.fetch_add(1, Ordering::SeqCst);
                            if fail {
                                return Err("no".into());
                            }
                            Ok(gdk::MemoryTexture::new(
                                1,
                                1,
                                gdk::MemoryFormat::R8g8b8a8,
                                &glib::Bytes::from_static(&[0; 4]),
                                4,
                            )
                            .upcast())
                        },
                        |_| {},
                    )
                };
                context.block_on(async {
                    let first = glib::spawn_future_local(load(false));
                    let second = glib::spawn_future_local(load(false));
                    let (first, second) = (first.await.unwrap(), second.await.unwrap());
                    assert_eq!(first.expect("first"), second.expect("second"));
                    assert_eq!(decodes.load(Ordering::SeqCst), 1);

                    // The caller that started the decode goes before it answers.
                    let gone = glib::spawn_future_local(load(false));
                    let stays = glib::spawn_future_local(load(false));
                    glib::timeout_future(std::time::Duration::ZERO).await;
                    gone.abort();
                    assert!(stays.await.unwrap().is_ok());

                    let before = decodes.load(Ordering::SeqCst);
                    assert!(load(true).await.is_err());
                    assert!(load(false).await.is_ok(), "a failure is not kept");
                    assert_eq!(decodes.load(Ordering::SeqCst), before + 2);
                });
            })
            .expect("context");
    }
}
