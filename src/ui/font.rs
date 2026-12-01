//! Custom UI font validation, registration via Slint's fontique collection,
//! and lazy family enumeration without disrupting bundled emoji fallbacks.

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use slint::fontique_012::{fontique, shared_collection};

use super::i18n::tr;

/// Maximum accepted custom UI font file size (16 MiB).
pub const MAX_FONT_BYTES: usize = 16 * 1024 * 1024;
const MAX_LISTED_FAMILIES: usize = 300;
const EMOJI_FONT_NAME: &str = "Yapfast Twemoji";

static REGISTERED_HASHES: OnceLock<Mutex<HashMap<u64, String>>> = OnceLock::new();

fn registered_cache() -> &'static Mutex<HashMap<u64, String>> {
    REGISTERED_HASHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Validates container headers for `.ttf`, `.otf`, and `.ttc`, rejecting
/// unsupported web containers (`.woff`/`.woff2`) with localized errors.
pub fn validate_font_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err(tr("Font file is empty.", "Файл шрифта пуст.").to_owned());
    }
    if bytes.len() > MAX_FONT_BYTES {
        return Err(tr(
            "Font file exceeds the 16 MiB limit.",
            "Файл шрифта превышает лимит 16 МБ.",
        )
        .to_owned());
    }
    if bytes.len() < 12 {
        return Err(tr(
            "File is too small to be a valid font.",
            "Файл слишком мал и не является корректным шрифтом.",
        )
        .to_owned());
    }
    let header = &bytes[..4];
    if header == b"wOF2" || header == b"wOFF" {
        return Err(tr(
            "WOFF/WOFF2 web fonts are not supported; choose a .ttf, .otf, or .ttc file.",
            "Веб-шрифты WOFF/WOFF2 не поддерживаются; выберите файл .ttf, .otf или .ttc.",
        )
        .to_owned());
    }
    if matches!(
        header,
        [0x00, 0x01, 0x00, 0x00] | b"true" | b"OTTO" | b"ttcf"
    ) {
        Ok(())
    } else {
        Err(tr(
            "Unsupported font container; choose a .ttf, .otf, or .ttc file.",
            "Неподдерживаемый формат шрифта; выберите файл .ttf, .otf или .ttc.",
        )
        .to_owned())
    }
}

/// Ensures `filename` resolves strictly to `<root>/fonts/<filename>` with a
/// single normal path component (prevents directory traversal).
pub fn safe_font_path(root: &Path, filename: &str) -> Option<PathBuf> {
    if filename.is_empty() {
        return None;
    }
    let mut components = Path::new(filename).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => Some(root.join("fonts").join(name)),
        _ => None,
    }
}

/// Registers validated font bytes in `fontique` without touching generic
/// `SansSerif`/`SystemUi` fallbacks, deduplicated by content hash.
pub fn register_font_bytes(bytes: &[u8]) -> Result<String, String> {
    validate_font_bytes(bytes)?;
    let key = hash_bytes(bytes);
    if let Some(existing) = registered_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(existing);
    }

    let blob = fontique::Blob::new(Arc::new(bytes.to_vec()));
    let mut collection = shared_collection();
    let registered = collection.register_fonts(blob, None);
    let Some(&(family_id, _)) = registered.first() else {
        return Err(tr(
            "Could not register this font file.",
            "Не удалось зарегистрировать файл шрифта.",
        )
        .to_owned());
    };
    let family = collection
        .family_name(family_id)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            tr(
                "Font file does not advertise a family name.",
                "Файл шрифта не содержит имени семейства.",
            )
            .to_owned()
        })?;
    drop(collection);

    registered_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, family.clone());
    Ok(family)
}

/// Reads and validates `src`, copies it into `<root>/fonts/ui-<hash8>.<ext>`,
/// cleans up previous `ui-*` font files, registers it, and returns
/// `(stored_filename, registered_family_name)`.
pub fn import_custom_font(root: &Path, src: &Path) -> Result<(String, String), String> {
    let saved = import_font(root, src, "ui")?;
    if let Ok(entries) = std::fs::read_dir(root.join("fonts")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("ui-") && name != saved.0 {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(saved)
}

pub fn import_theme_font(root: &Path, src: &Path) -> Result<(String, String), String> {
    import_font(root, src, "theme")
}

fn import_font(root: &Path, src: &Path, prefix: &str) -> Result<(String, String), String> {
    let meta = std::fs::metadata(src).map_err(|_| {
        tr(
            "Could not read selected font file.",
            "Не удалось прочитать выбранный файл шрифта.",
        )
        .to_owned()
    })?;
    if meta.len() > MAX_FONT_BYTES as u64 {
        return Err(tr(
            "Font file exceeds the 16 MiB limit.",
            "Файл шрифта превышает лимит 16 МБ.",
        )
        .to_owned());
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "ttf" | "otf" | "ttc"))
        .ok_or_else(|| {
            tr(
                "Choose a .ttf, .otf, or .ttc font file.",
                "Выберите файл шрифта .ttf, .otf или .ttc.",
            )
            .to_owned()
        })?;

    let bytes = std::fs::read(src).map_err(|_| {
        tr(
            "Failed reading selected font file.",
            "Ошибка чтения выбранного файла шрифта.",
        )
        .to_owned()
    })?;
    let family = register_font_bytes(&bytes)?;

    let hash = hash_bytes(&bytes);
    let stored_name = format!("{prefix}-{hash:016x}.{ext}");
    let dir = root.join("fonts");
    std::fs::create_dir_all(&dir).map_err(|_| {
        tr(
            "Could not create fonts directory.",
            "Не удалось создать папку для шрифтов.",
        )
        .to_owned()
    })?;
    let target = dir.join(&stored_name);
    if std::fs::read(&target).is_ok_and(|saved| saved == bytes) {
        return Ok((stored_name, family));
    }
    let tmp = dir.join(format!(".{stored_name}.tmp"));
    std::fs::write(&tmp, &bytes).map_err(|_| {
        tr(
            "Could not save custom font file.",
            "Не удалось сохранить файл шрифта.",
        )
        .to_owned()
    })?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        if target.exists() {
            let _ = std::fs::remove_file(&target);
            std::fs::write(&target, &bytes).map_err(|_| {
                format!(
                    "{}: {err}",
                    tr(
                        "Could not replace saved font file",
                        "Не удалось заменить файл шрифта",
                    )
                )
            })?;
        } else {
            return Err(format!(
                "{}: {err}",
                tr(
                    "Could not save custom font file",
                    "Не удалось сохранить файл шрифта"
                )
            ));
        }
    }

    Ok((stored_name, family))
}

pub fn load_theme_font(root: &Path, filename: &str) -> Option<String> {
    let (hash, extension) = filename.strip_prefix("theme-")?.split_once('.')?;
    if hash.len() != 16
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(extension, "ttf" | "otf" | "ttc")
    {
        return None;
    }
    load_saved_custom_font(root, filename)
}

/// Loads and registers a previously saved `<root>/fonts/<filename>` on startup.
pub fn load_saved_custom_font(root: &Path, filename: &str) -> Option<String> {
    let path = safe_font_path(root, filename)?;
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > MAX_FONT_BYTES as u64 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    register_font_bytes(&bytes).ok()
}

/// Deletes stored `ui-*` font files when resetting back to system/theme defaults.
pub fn clear_custom_font_files(root: &Path) {
    let dir = root.join("fonts");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("ui-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Lazily enumerates registered font families from Slint's shared collection.
/// Call only when Appearance opens, never during startup.
pub fn list_available_families() -> Vec<String> {
    let mut collection = shared_collection();
    let mut seen = HashSet::new();
    let mut names: Vec<String> = collection
        .family_names()
        .filter_map(|name| {
            let clean = name.trim();
            if clean.is_empty() || clean == EMOJI_FONT_NAME || clean.chars().any(char::is_control) {
                return None;
            }
            let key = clean.to_ascii_lowercase();
            seen.insert(key).then(|| clean.to_owned())
        })
        .collect();
    names.sort_by_cached_key(|name| name.to_ascii_lowercase());
    names.truncate(MAX_LISTED_FAMILIES);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_font_containers_and_rejects_woff() {
        let mut ttf = vec![0x00, 0x01, 0x00, 0x00];
        ttf.resize(32, 0);
        assert!(validate_font_bytes(&ttf).is_ok());

        let mut otf = b"OTTO".to_vec();
        otf.resize(32, 0);
        assert!(validate_font_bytes(&otf).is_ok());

        let mut ttc = b"ttcf".to_vec();
        ttc.resize(32, 0);
        assert!(validate_font_bytes(&ttc).is_ok());

        let mut woff2 = b"wOF2".to_vec();
        woff2.resize(32, 0);
        assert!(validate_font_bytes(&woff2).is_err());

        let mut woff = b"wOFF".to_vec();
        woff.resize(32, 0);
        assert!(validate_font_bytes(&woff).is_err());

        assert!(validate_font_bytes(&[]).is_err());
        assert!(validate_font_bytes(b"short").is_err());
        let bad = vec![0x11; 64];
        assert!(validate_font_bytes(&bad).is_err());
    }

    #[test]
    fn safe_font_path_rejects_traversal() {
        let root = Path::new("/tmp/yapfast-test-root");
        assert!(safe_font_path(root, "ui-1234.ttf").is_some());
        assert!(safe_font_path(root, "../evil.ttf").is_none());
        assert!(safe_font_path(root, "sub/evil.ttf").is_none());
        assert!(safe_font_path(root, "/abs/evil.ttf").is_none());
        assert!(safe_font_path(root, "").is_none());
    }
}
