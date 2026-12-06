//! Per-slot custom notification/call sound storage, folder bulk import,
//! and zero-idle-RAM toggling backed by 48 kHz stereo PCM files on disk.

use std::{
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use slint::{ModelRc, VecModel};
use yapfast_core::sounds::{
    self, CUSTOM_SOUND_RATE as RATE, MAX_CUSTOM_EVENT_SECONDS, MAX_CUSTOM_RING_SECONDS,
    MAX_CUSTOM_SOUND_BYTES, Sound,
};

use super::i18n::tr;

/// Every sound slot configurable in Settings -> Sounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CustomSoundSlot {
    Join,
    Leave,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    Message,
    Mention,
    ViewerJoin,
    ViewerLeave,
    StreamStart,
    StreamStop,
    Ring,
    Ringback,
}

impl CustomSoundSlot {
    pub const ALL: [Self; 14] = [
        Self::Join,
        Self::Leave,
        Self::Mute,
        Self::Unmute,
        Self::Deafen,
        Self::Undeafen,
        Self::Message,
        Self::Mention,
        Self::ViewerJoin,
        Self::ViewerLeave,
        Self::StreamStart,
        Self::StreamStop,
        Self::Ring,
        Self::Ringback,
    ];

    pub const fn from_event(sound: Sound) -> Option<Self> {
        match sound {
            Sound::Join => Some(Self::Join),
            Sound::Leave => Some(Self::Leave),
            Sound::Mute => Some(Self::Mute),
            Sound::Unmute => Some(Self::Unmute),
            Sound::Deafen => Some(Self::Deafen),
            Sound::Undeafen => Some(Self::Undeafen),
            Sound::Message => Some(Self::Message),
            Sound::Mention => Some(Self::Mention),
            Sound::ViewerJoin => Some(Self::ViewerJoin),
            Sound::ViewerLeave => Some(Self::ViewerLeave),
            Sound::StreamStart => Some(Self::StreamStart),
            Sound::StreamStop => Some(Self::StreamStop),
            Sound::PttOn | Sound::PttOff => None,
        }
    }

    pub const fn as_event(self) -> Option<Sound> {
        match self {
            Self::Join => Some(Sound::Join),
            Self::Leave => Some(Sound::Leave),
            Self::Mute => Some(Sound::Mute),
            Self::Unmute => Some(Sound::Unmute),
            Self::Deafen => Some(Sound::Deafen),
            Self::Undeafen => Some(Sound::Undeafen),
            Self::Message => Some(Sound::Message),
            Self::Mention => Some(Sound::Mention),
            Self::ViewerJoin => Some(Sound::ViewerJoin),
            Self::ViewerLeave => Some(Sound::ViewerLeave),
            Self::StreamStart => Some(Sound::StreamStart),
            Self::StreamStop => Some(Sound::StreamStop),
            Self::Ring | Self::Ringback => None,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Join => "join",
            Self::Leave => "leave",
            Self::Mute => "mute",
            Self::Unmute => "unmute",
            Self::Deafen => "deafen",
            Self::Undeafen => "undeafen",
            Self::Message => "message",
            Self::Mention => "mention",
            Self::ViewerJoin => "viewer_join",
            Self::ViewerLeave => "viewer_leave",
            Self::StreamStart => "stream_start",
            Self::StreamStop => "stream_stop",
            Self::Ring => "ring",
            Self::Ringback => "ringback",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Join => tr("Someone joins the call", "Кто-то входит в звонок"),
            Self::Leave => tr("Someone leaves the call", "Кто-то выходит из звонка"),
            Self::Mute => tr("Muting", "Выключение микрофона"),
            Self::Unmute => tr("Unmuting", "Включение микрофона"),
            Self::Deafen => tr("Deafening", "Выключение звука"),
            Self::Undeafen => tr("Undeafening", "Включение звука"),
            Self::Message => tr("A message", "Новое сообщение"),
            Self::Mention => tr("A mention", "Упоминание"),
            Self::ViewerJoin => tr(
                "Someone starts watching a stream",
                "Кто-то начал смотреть стрим",
            ),
            Self::ViewerLeave => tr(
                "Someone stops watching a stream",
                "Кто-то перестал смотреть стрим",
            ),
            Self::StreamStart => tr("Someone starts streaming", "Кто-то запустил стрим"),
            Self::StreamStop => tr("Someone stops streaming", "Кто-то остановил стрим"),
            Self::Ring => tr("Incoming call ring", "Рингтон входящего звонка"),
            Self::Ringback => tr("Outgoing call ringback", "Гудок исходящего звонка"),
        }
    }

    pub const fn max_seconds(self) -> f32 {
        match self {
            Self::Ring | Self::Ringback => MAX_CUSTOM_RING_SECONDS,
            _ => MAX_CUSTOM_EVENT_SECONDS,
        }
    }

    const fn max_pcm_bytes(self) -> usize {
        (self.max_seconds() as usize + 1) * RATE as usize * 2 * std::mem::size_of::<i16>()
    }

    /// Maps a filename stem case-insensitively (plus common Discord pack aliases)
    /// to a [`CustomSoundSlot`].
    pub fn from_stem(stem: &str) -> Option<Self> {
        let normalized = stem.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "join" | "user_join" | "call_join" => Some(Self::Join),
            "leave" | "user_leave" | "call_leave" => Some(Self::Leave),
            "mute" | "ptt_mute" | "mic_mute" => Some(Self::Mute),
            "unmute" | "ptt_unmute" | "mic_unmute" => Some(Self::Unmute),
            "deafen" => Some(Self::Deafen),
            "undeafen" => Some(Self::Undeafen),
            "message" | "dm" | "new_message" => Some(Self::Message),
            "mention" | "ping" => Some(Self::Mention),
            "viewer_join" | "stream_watch" => Some(Self::ViewerJoin),
            "viewer_leave" => Some(Self::ViewerLeave),
            "stream_start" | "go_live" => Some(Self::StreamStart),
            "stream_stop" => Some(Self::StreamStop),
            "ring" | "call_ring" | "incoming" | "ringtone" => Some(Self::Ring),
            "ringback" | "call_ringback" | "outgoing" | "ringing" => Some(Self::Ringback),
            _ => None,
        }
    }
}

fn dir(root: &Path) -> PathBuf {
    root.join("custom-sounds")
}

fn slot_path(root: &Path, slot: CustomSoundSlot) -> PathBuf {
    dir(root).join(format!("{}.pcm", slot.key()))
}

fn read_capped(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|_| {
        tr(
            "Could not open the selected sound file.",
            "Не удалось открыть выбранный звуковой файл.",
        )
        .to_owned()
    })?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            tr(
                "Could not read the selected sound file.",
                "Не удалось прочитать выбранный звуковой файл.",
            )
            .to_owned()
        })?;
    if bytes.len() > limit {
        return Err(tr(
            "Sound file exceeds the 1 MiB limit.",
            "Звуковой файл превышает лимит 1 МБ.",
        )
        .to_owned());
    }
    Ok(bytes)
}

fn write_pcm_atomic(root: &Path, slot: CustomSoundSlot, pcm: &[i16]) -> Result<(), String> {
    let folder = dir(root);
    std::fs::create_dir_all(&folder).map_err(|_| {
        tr(
            "Could not create custom-sounds folder.",
            "Не удалось создать папку custom-sounds.",
        )
        .to_owned()
    })?;
    let path = slot_path(root, slot);
    let tmp = folder.join(format!(".{}.pcm.tmp", slot.key()));
    let mut raw = Vec::with_capacity(pcm.len() * 2);
    for sample in pcm {
        raw.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(&tmp, &raw).map_err(|_| {
        tr(
            "Could not save decoded custom sound.",
            "Не удалось сохранить декодированный звук.",
        )
        .to_owned()
    })?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        if path.exists() {
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, &raw).map_err(|_| {
                format!(
                    "{}: {err}",
                    tr(
                        "Could not overwrite custom sound",
                        "Не удалось перезаписать файл звука",
                    )
                )
            })?;
        } else {
            return Err(format!(
                "{}: {err}",
                tr(
                    "Could not save custom sound",
                    "Не удалось сохранить файл звука"
                )
            ));
        }
    }
    Ok(())
}

fn read_pcm_file(path: &Path, max_bytes: usize) -> Option<Arc<[i16]>> {
    let meta = std::fs::metadata(path).ok()?;
    let len = usize::try_from(meta.len()).ok()?;
    if len < 4 || len > max_bytes || !len.is_multiple_of(4) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() != len {
        return None;
    }
    let samples: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    Some(Arc::from(samples))
}

/// In-memory cache of active custom sound slots. Kept completely empty when
/// `custom_sound_set` is off to keep idle memory footprint at zero.
#[derive(Default)]
pub struct CustomSoundStore {
    slots: HashMap<CustomSoundSlot, Arc<[i16]>>,
}

impl CustomSoundStore {
    pub fn load_theme(root: &Path, files: &BTreeMap<String, String>) -> Self {
        let slots = CustomSoundSlot::ALL
            .into_iter()
            .filter_map(|slot| {
                let file = files.get(slot.key())?;
                let path = theme_audio_root(root, file)?;
                let pcm = read_pcm_file(&slot_path(&path, slot), slot.max_pcm_bytes())?;
                Some((slot, pcm))
            })
            .collect();
        Self { slots }
    }

    pub fn get(&self, slot: CustomSoundSlot) -> Option<Arc<[i16]>> {
        self.slots.get(&slot).cloned()
    }

    pub fn theme_rows(&self) -> ModelRc<yapfast_ui::CustomSoundRow> {
        let rows = CustomSoundSlot::ALL
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let configured = self.slots.contains_key(slot);
                let detail = if configured {
                    tr("Theme sound", "Звук темы")
                } else {
                    tr("Inherited", "Наследуется")
                };
                yapfast_ui::CustomSoundRow {
                    index: index as i32,
                    name: slot.label().into(),
                    detail: detail.into(),
                    configured,
                }
            })
            .collect::<Vec<_>>();
        ModelRc::new(VecModel::from(rows))
    }

    /// Loads all configured `.pcm` custom sounds from disk into memory.
    pub fn load_all(root: &Path) -> Self {
        let mut slots = HashMap::new();
        for slot in CustomSoundSlot::ALL {
            if let Some(pcm) = read_pcm_file(&slot_path(root, slot), slot.max_pcm_bytes()) {
                slots.insert(slot, pcm);
            }
        }
        Self { slots }
    }

    /// Releases all loaded PCM buffers from RAM.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.slots.shrink_to_fit();
    }

    #[cfg(test)]
    pub fn loaded_count(&self) -> usize {
        self.slots.len()
    }

    pub fn get_event(&self, sound: Sound) -> Option<Arc<[i16]>> {
        CustomSoundSlot::from_event(sound).and_then(|slot| self.slots.get(&slot).cloned())
    }

    #[cfg(feature = "discord")]
    pub fn get_ring(&self, tone: yapfast_core::ring::Tone) -> Option<Arc<[i16]>> {
        let slot = match tone {
            yapfast_core::ring::Tone::Incoming => CustomSoundSlot::Ring,
            yapfast_core::ring::Tone::Outgoing => CustomSoundSlot::Ringback,
        };
        self.slots.get(&slot).cloned()
    }

    /// Synchronizes global incoming/outgoing ringtone overrides when custom
    /// sounds are enabled or disabled.
    pub fn sync_ringtones(&self, fallback: &Self) {
        #[cfg(feature = "discord")]
        {
            use yapfast_core::ring::{Tone, set_custom_tone};
            for tone in [Tone::Incoming, Tone::Outgoing] {
                set_custom_tone(
                    tone,
                    self.get_ring(tone).or_else(|| fallback.get_ring(tone)),
                );
            }
        }
        #[cfg(not(feature = "discord"))]
        let _ = fallback;
    }

    /// Decodes `src`, saves its `.pcm` slot on disk, and loads it into memory
    /// when `load_into_ram` is true.
    pub fn import_file(
        &mut self,
        root: &Path,
        slot: CustomSoundSlot,
        src: &Path,
        load_into_ram: bool,
    ) -> Result<(), String> {
        let pcm = decode_file(src, slot)?;
        write_pcm_atomic(root, slot, &pcm)?;
        if load_into_ram {
            self.slots.insert(slot, Arc::from(pcm));
        }
        Ok(())
    }
}

fn decode_file(src: &Path, slot: CustomSoundSlot) -> Result<Vec<i16>, String> {
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext.is_empty() {
        return Err(tr(
            "Selected sound file has no extension.",
            "Выбранный звуковой файл не имеет расширения.",
        )
        .to_owned());
    }
    let bytes = read_capped(src, MAX_CUSTOM_SOUND_BYTES)?;
    sounds::decode_custom_sound(&bytes, &ext, slot.max_seconds()).map_err(|err| format!("{err}"))
}

fn theme_audio_root(root: &Path, id: &str) -> Option<PathBuf> {
    (id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| root.join("theme-sounds").join(id))
}

pub fn import_theme_sound(
    root: &Path,
    src: &Path,
    slot: CustomSoundSlot,
) -> Result<String, String> {
    let pcm = decode_file(src, slot)?;
    let mut content = DefaultHasher::new();
    pcm.hash(&mut content);
    let id = format!("{:016x}", content.finish());
    let path = root.join("theme-sounds").join(&id);
    write_pcm_atomic(&path, slot, &pcm)?;
    Ok(id)
}

impl CustomSoundStore {
    /// Imports every matching top-level audio file in `folder` cleanly.
    pub fn import_folder(
        &mut self,
        root: &Path,
        folder: &Path,
        load_into_ram: bool,
    ) -> Result<(usize, Vec<String>), String> {
        let entries = std::fs::read_dir(folder).map_err(|_| {
            tr(
                "Could not open the selected sounds folder.",
                "Не удалось открыть выбранную папку со звуками.",
            )
            .to_owned()
        })?;
        let mut imported = 0usize;
        let mut warnings = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(slot) = CustomSoundSlot::from_stem(stem) else {
                continue;
            };
            match self.import_file(root, slot, &path, load_into_ram) {
                Ok(()) => imported += 1,
                Err(err) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(slot.key());
                    warnings.push(format!("{name}: {err}"));
                }
            }
        }
        Ok((imported, warnings))
    }

    /// Removes one slot from memory and disk.
    pub fn remove_slot(&mut self, root: &Path, slot: CustomSoundSlot) {
        self.slots.remove(&slot);
        let _ = std::fs::remove_file(slot_path(root, slot));
    }

    /// Removes every custom sound from memory and disk.
    pub fn remove_all(&mut self, root: &Path) {
        self.clear();
        for slot in CustomSoundSlot::ALL {
            let _ = std::fs::remove_file(slot_path(root, slot));
        }
    }

    /// Inspects disk metadata without reading PCM samples so disabled mode uses
    /// zero extra RAM.
    pub fn slot_status(root: &Path, slot: CustomSoundSlot) -> (bool, String) {
        let path = slot_path(root, slot);
        let Ok(meta) = std::fs::metadata(&path) else {
            return (
                false,
                tr("Built-in fallback", "Стандартный звук").to_owned(),
            );
        };
        let bytes = meta.len();
        if bytes < 4 || !bytes.is_multiple_of(4) || bytes as usize > slot.max_pcm_bytes() {
            return (
                false,
                tr("Invalid cached sound", "Повреждённый кэш").to_owned(),
            );
        }
        let frames = bytes / 4;
        let ms = (frames * 1000) / u64::from(RATE);
        let detail = if ms >= 1000 {
            format!("{:.1} {}", ms as f32 / 1000.0, tr("s", "с"))
        } else {
            format!("{ms} {}", tr("ms", "мс"))
        };
        (true, detail)
    }

    /// Builds the Slint list model for Settings -> Sounds.
    pub fn rows(&self, root: &Path) -> ModelRc<yapfast_ui::CustomSoundRow> {
        let rows: Vec<_> = CustomSoundSlot::ALL
            .iter()
            .enumerate()
            .map(|(index, &slot)| {
                let (configured, detail) = Self::slot_status(root, slot);
                yapfast_ui::CustomSoundRow {
                    index: index as i32,
                    name: slot.label().into(),
                    configured,
                    detail: detail.into(),
                }
            })
            .collect();
        ModelRc::new(VecModel::from(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wav(frames: usize, amp: i16) -> Vec<u8> {
        let sample_rate = 48_000u32;
        let channels = 1u16;
        let block_align = 2u16;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_bytes = (frames * 2) as u32;
        let riff_size = 36 + data_bytes;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = if i % 2 == 0 { amp } else { -amp };
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn custom_sound_store_import_folder_reload_and_clear() {
        let unique = format!(
            "yapfast-cs-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&unique);
        let pack = root.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let wav = test_wav(2400, 12000);
        std::fs::write(pack.join("join.wav"), &wav).unwrap();
        std::fs::write(pack.join("call_ring.wav"), &wav).unwrap();
        std::fs::write(pack.join("ignored.txt"), b"hello").unwrap();

        let mut store = CustomSoundStore::default();
        let (imported, warnings) = store.import_folder(&root, &pack, true).unwrap();
        assert_eq!(imported, 2);
        assert!(warnings.is_empty());
        assert!(store.get_event(Sound::Join).is_some());
        assert_eq!(store.loaded_count(), 2);

        // Clearing releases RAM while preserving on-disk metadata.
        store.clear();
        assert_eq!(store.loaded_count(), 0);
        assert!(CustomSoundStore::slot_status(&root, CustomSoundSlot::Join).0);
        assert!(CustomSoundStore::slot_status(&root, CustomSoundSlot::Ring).0);

        // Reload picks both back up cleanly.
        let reloaded = CustomSoundStore::load_all(&root);
        assert_eq!(reloaded.loaded_count(), 2);

        // Remove single & remove all clean disk files.
        let mut cleaned = reloaded;
        cleaned.remove_slot(&root, CustomSoundSlot::Join);
        assert!(!CustomSoundStore::slot_status(&root, CustomSoundSlot::Join).0);
        cleaned.remove_all(&root);
        assert_eq!(cleaned.loaded_count(), 0);
        assert!(!CustomSoundStore::slot_status(&root, CustomSoundSlot::Ring).0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
