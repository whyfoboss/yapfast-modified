//! What Copy Image puts on the clipboard: a picture's first frame, which
//! arboard offers as a PNG.
//!
//! On Linux the clipboard holds a picture only while the app that copied it
//! answers for it, so a thread does that until something else is copied.

use std::borrow::Cow;

/// Puts `file`, a picture as it was downloaded, on the clipboard.
/// Invokes `on_error` if spawning the worker, decoding, or writing to the clipboard fails.
pub fn picture(file: Vec<u8>, on_error: impl FnOnce(String) + Send + 'static) {
    let on_error = std::sync::Arc::new(std::sync::Mutex::new(Some(on_error)));
    let report = std::sync::Arc::clone(&on_error);
    let copying = std::thread::Builder::new()
        .name("copy-picture".into())
        .spawn(move || {
            if let Err(error) = copy(&file) {
                tracing::warn!(%error, "could not copy a picture");
                if let Some(callback) = report
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    callback(error.to_string());
                }
            }
        });
    if let Err(error) = copying {
        tracing::error!(%error, "could not start copying a picture");
        if let Some(callback) = on_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            callback(error.to_string());
        }
    }
}

fn copy(file: &[u8]) -> anyhow::Result<()> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(file)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode()?.into_rgba8();
    let image = arboard::ImageData {
        width: picture.width() as usize,
        height: picture.height() as usize,
        bytes: Cow::Owned(picture.into_raw()),
    };
    let mut clipboard = arboard::Clipboard::new()?;
    let set = clipboard.set();
    #[cfg(target_os = "linux")]
    let set = {
        use arboard::SetExtLinux;
        // Answers for the picture until another copy takes its place.
        set.wait()
    };
    set.image(image)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Copies a picture to the desktop's clipboard, for checking by hand:
    /// paste it elsewhere while the test waits.
    #[test]
    #[ignore = "writes the desktop clipboard"]
    fn copies_a_picture_to_the_desktop_clipboard() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(64, 48, image::Rgba([255, 128, 0, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        super::copy(&png.into_inner()).unwrap();
    }

    #[test]
    fn picture_reports_decode_errors_to_callback() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        super::picture(b"not a valid image".to_vec(), move |err| {
            let _ = tx.send(err);
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("error callback must fire");
        assert!(!err.is_empty());
    }
}
