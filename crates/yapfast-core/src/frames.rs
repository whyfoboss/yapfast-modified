//! Video frames from the stream worker to the UI, through a memory-mapped
//! file both processes open. Three slots make a triple buffer: the worker
//! fills its back slot and swaps it into the middle; the UI swaps the middle
//! out when it's newer than what it shows. Neither waits for the other, and
//! neither reads a slot the other is writing.
//!
//! The file lives in the runtime directory, which is memory on Linux, and is
//! removed once the worker has it open, so the memory returns when both
//! processes let go. Windows won't remove a mapped file cleanly while handles
//! are open, so there frames live in a named pagefile-backed section
//! (`Local\yapfast-frames-...`), keeping disk writes at zero until both
//! processes close their handles.

use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use memmap2::MmapMut;

use crate::picture::{ColorInfo, I420};

const MAGIC: u32 = u32::from_le_bytes(*b"TKFR");
const HEADER: usize = 128;
const SLOTS: u32 = 3;
/// Set beside the middle slot's index when the worker put a frame there that
/// the UI hasn't taken.
const FRESH: u32 = 4;
const PACKED_I420: u32 = 1;
const PREVIEW_HIDDEN: u32 = 2;
const PREVIEW_REFRESH: u32 = 4;
const PREVIEW_THROTTLED: u32 = 8;
/// Set by the UI when a watched stream currently has no visible consumer
/// (neither grid, PiP, nor popout). Distinct from Discord's remote `StreamPaused`.
const WATCH_HIDDEN: u32 = 16;
/// Set on hidden -> visible transition so the watch worker immediately
/// republishes its latest valid picture without waiting for a new RTP frame.
const WATCH_REFRESH: u32 = 32;
// A hidden worker holds a newer picture than both the front and middle slots.
// Readers must not redisplay the old front or drain a stale FRESH on resume.
const WATCH_DEFERRED: u32 = 64;
/// Sustained smaller frames per slot before discarding oversized tail pages.
const DOWNSCALE_RECLAIM_FRAMES: u32 = 60;
/// Minimum reclaimable tail bytes per slot before invoking OS page discard (avoids thrashing).
const DOWNSCALE_MIN_SAVINGS: usize = 2 * 1024 * 1024;
#[cfg(feature = "discord")]
const BACKGROUND_PREVIEW_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

/// The header at the start of the file; slots follow it.
#[repr(C)]
struct Header {
    magic: u32,
    capacity: u32,
    /// The middle slot's index, with [`FRESH`].
    middle: AtomicU32,
    /// Packed format and the UI's demand for outgoing preview frames. Bit 0
    /// remains the format bit in older frame mappings.
    flags: AtomicU32,
    /// Each slot's frame size, as width and height in pixels.
    sizes: [[AtomicU32; 2]; SLOTS as usize],
    /// When each slot's frame shows in a video file, in milliseconds.
    times: [AtomicU64; SLOTS as usize],
    /// Count of fresh frames consumed by the UI reader.
    taken: AtomicU64,
    /// Count of fresh frames overwritten by the writer before the UI consumed them.
    overwritten: AtomicU64,
    /// Packed [`ColorInfo`] bits for each slot (0 = BT.601 limited default).
    colors: [AtomicU32; SLOTS as usize],
}

const _: () = assert!(size_of::<Header>() <= HEADER);

/// The largest frame `width` by `height` RGBA pixels fit in.
fn capacity(width: u32, height: u32, i420: bool) -> usize {
    if i420 {
        I420::packed_len(width, height)
    } else {
        width as usize * height as usize * 4
    }
}

#[cfg(windows)]
mod win_section {
    use std::ffi::c_void;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use anyhow::{Context, Result, ensure};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_FREE, MEMORY_BASIC_INFORMATION,
        MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, SEC_RESERVE,
        UnmapViewOfFile, VirtualAlloc, VirtualQuery,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SYNCHRONIZATION_ACCESS_RIGHTS,
        SetEvent, WaitForSingleObject,
    };
    use windows::core::HSTRING;

    pub(super) const SECTION_PREFIX: &str = "Local\\yapfast-frames-";
    static CREATED: AtomicUsize = AtomicUsize::new(0);

    pub(super) struct HandleGuard(HANDLE);

    // SAFETY: Win32 kernel event/mapping HANDLEs are process-wide and thread-safe for
    // WaitForSingleObject/SetEvent; CloseHandle runs once on the last Drop.
    unsafe impl Send for HandleGuard {}
    unsafe impl Sync for HandleGuard {}

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            // SAFETY: owned kernel handle closed at most once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub(super) struct SectionMap {
        _handle: HandleGuard,
        ready_event: Option<HandleGuard>,
        watch_wake_event: Option<Arc<HandleGuard>>,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        len: usize,
    }

    // SAFETY: view and kernel section/event handles remain valid until SectionMap
    // drops, and concurrent access uses the triple-buffer atomic header.
    unsafe impl Send for SectionMap {}
    unsafe impl Sync for SectionMap {}

    impl Drop for SectionMap {
        fn drop(&mut self) {
            // SAFETY: view came from MapViewOfFile on _handle.
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }

    fn event_name(section_name: &str) -> HSTRING {
        HSTRING::from(format!("{section_name}-evt"))
    }

    fn watch_wake_event_name(section_name: &str) -> HSTRING {
        HSTRING::from(format!("{section_name}-wake"))
    }

    pub struct WatchWakeGuard {
        stop: Arc<AtomicBool>,
        event: Arc<HandleGuard>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for WatchWakeGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // SAFETY: owned event handle opened with EVENT_MODIFY_STATE.
            unsafe {
                let _ = SetEvent(self.event.0);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl SectionMap {
        pub(super) fn create(total: usize) -> Result<(Self, String)> {
            ensure!(total > 0, "the video frames mapping cannot be empty");
            let size = u64::try_from(total)?;
            let high = (size >> 32) as u32;
            let low = size as u32;
            loop {
                let name = format!(
                    "{SECTION_PREFIX}{}-{}",
                    std::process::id(),
                    CREATED.fetch_add(1, Ordering::Relaxed)
                );
                let wide = HSTRING::from(&name);
                // SAFETY: pagefile-backed named section reserved to `total` bytes;
                // pages commit lazily per active resolution via `commit_range`.
                let handle = unsafe {
                    CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        None,
                        PAGE_READWRITE | SEC_RESERVE,
                        high,
                        low,
                        &wide,
                    )
                }
                .context("could not create the video frames mapping")?;
                // SAFETY: immediate inspection after CreateFileMappingW.
                let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
                let guard = HandleGuard(handle);
                if existed {
                    continue;
                }
                let evt_wide = event_name(&name);
                // SAFETY: auto-reset named event paired with this fresh section.
                let ready_event = unsafe { CreateEventW(None, false, false, &evt_wide) }
                    .ok()
                    .map(HandleGuard);
                let wake_wide = watch_wake_event_name(&name);
                // SAFETY: auto-reset named event for UI -> worker visibility wakeup.
                let watch_wake_event = unsafe { CreateEventW(None, false, false, &wake_wide) }
                    .ok()
                    .map(|h| Arc::new(HandleGuard(h)));
                let map = Self::map_guard(guard, ready_event, watch_wake_event, total)?;
                map.commit_range(0, super::HEADER)?;
                return Ok((map, name));
            }
        }

        pub(super) fn open(name: &str) -> Result<Self> {
            let wide = HSTRING::from(name);
            // SAFETY: opens the existing named section created by Frames.
            let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &wide) }
                .context("could not open the video frames mapping")?;
            let evt_wide = event_name(name);
            // SAFETY: opens the paired auto-reset event for signaling new frames.
            let ready_event = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &evt_wide) }
                .ok()
                .map(HandleGuard);
            let wake_wide = watch_wake_event_name(name);
            // SYNCHRONIZE (0x0010_0000) | EVENT_MODIFY_STATE allows waiting and clean shutdown wake.
            let wake_access = SYNCHRONIZATION_ACCESS_RIGHTS(EVENT_MODIFY_STATE.0 | 0x0010_0000);
            // SAFETY: opens the paired auto-reset visibility wake event created by Frames.
            let watch_wake_event = unsafe { OpenEventW(wake_access, false, &wake_wide) }
                .ok()
                .map(|h| Arc::new(HandleGuard(h)));
            Self::map_guard(HandleGuard(handle), ready_event, watch_wake_event, 0)
        }

        fn map_guard(
            guard: HandleGuard,
            ready_event: Option<HandleGuard>,
            watch_wake_event: Option<Arc<HandleGuard>>,
            requested: usize,
        ) -> Result<Self> {
            // SAFETY: maps the validated section handle into this process.
            let view = unsafe { MapViewOfFile(guard.0, FILE_MAP_ALL_ACCESS, 0, 0, requested) };
            if view.Value.is_null() {
                return Err(std::io::Error::last_os_error())
                    .context("could not map the video frames");
            }
            let len = if requested > 0 {
                requested
            } else {
                // `SEC_RESERVE` views mix `MEM_COMMIT` (header / active slots) and
                // `MEM_RESERVE` sub-regions, so sum every contiguous sub-region
                // sharing this view's `AllocationBase`.
                let mut total_len = 0usize;
                let mut cursor = view.Value as usize;
                loop {
                    let mut info = MEMORY_BASIC_INFORMATION::default();
                    // SAFETY: queries contiguous sub-regions of the mapped view we just created.
                    let queried = unsafe {
                        VirtualQuery(
                            Some(cursor as *const c_void),
                            &mut info,
                            size_of::<MEMORY_BASIC_INFORMATION>(),
                        )
                    };
                    if queried == 0 {
                        if total_len == 0 {
                            let err = std::io::Error::last_os_error();
                            // SAFETY: unmap before returning error.
                            unsafe {
                                let _ = UnmapViewOfFile(view);
                            }
                            return Err(err).context("could not measure the video frames mapping");
                        }
                        break;
                    }
                    if info.AllocationBase != view.Value
                        || info.State == MEM_FREE
                        || info.RegionSize == 0
                    {
                        break;
                    }
                    total_len = total_len.saturating_add(info.RegionSize);
                    match cursor.checked_add(info.RegionSize) {
                        Some(next) => cursor = next,
                        None => break,
                    }
                }
                total_len
            };
            Ok(Self {
                _handle: guard,
                ready_event,
                watch_wake_event,
                view,
                len,
            })
        }

        /// Commits backing pages covering `[offset, offset + len)` in this
        /// `SEC_RESERVE` view, explicitly aligned to 4 KiB page boundaries so
        /// unaligned slot starts and tails never fault.
        pub(super) fn commit_range(&self, offset: usize, len: usize) -> Result<()> {
            if len == 0 {
                return Ok(());
            }
            let end = offset
                .checked_add(len)
                .filter(|&end| end <= self.len)
                .context("video frame commit range exceeds mapping")?;
            const PAGE_SIZE: usize = 4096;
            let base = self.view.Value as usize;
            let start_addr = (base + offset) & !(PAGE_SIZE - 1);
            let end_addr = (base + end)
                .checked_add(PAGE_SIZE - 1)
                .context("video frame commit end overflowed")?
                & !(PAGE_SIZE - 1);
            let commit_size = end_addr.saturating_sub(start_addr);
            // SAFETY: `[start_addr, end_addr)` lies entirely within the page-aligned
            // mapped view owned by `self`.
            let committed = unsafe {
                VirtualAlloc(
                    Some(start_addr as *const c_void),
                    commit_size,
                    MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            if committed.is_null() {
                return Err(std::io::Error::last_os_error())
                    .context("could not commit video frame pages");
            }
            Ok(())
        }

        /// Hints Windows that the committed tail `[offset, offset + len)` past an
        /// active downscaled frame no longer holds useful data so its physical pages
        /// can be reclaimed from the working set without paging to disk.
        pub(super) fn discard_range(&self, offset: usize, len: usize) -> usize {
            if len == 0 {
                return 0;
            }
            let Some(end) = offset.checked_add(len).filter(|&end| end <= self.len) else {
                return 0;
            };
            const PAGE_SIZE: usize = 4096;
            let base = self.view.Value as usize;
            let Some(start_addr) = (base + offset)
                .checked_add(PAGE_SIZE - 1)
                .map(|v| v & !(PAGE_SIZE - 1))
            else {
                return 0;
            };
            let end_addr = (base + end) & !(PAGE_SIZE - 1);
            if end_addr <= start_addr {
                return 0;
            }
            let discard_len = end_addr - start_addr;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn DiscardVirtualMemory(virtual_address: *mut c_void, size: usize) -> u32;
            }
            // SAFETY: `[start_addr, end_addr)` is page-aligned, strictly inside committed
            // tail pages of `self.view`, and owned exclusively by the caller's back slot.
            let status = unsafe { DiscardVirtualMemory(start_addr as *mut c_void, discard_len) };
            if status == 0 { discard_len } else { 0 }
        }

        pub(super) fn committed_bytes(&self) -> usize {
            let mut committed = 0usize;
            let mut cursor = self.view.Value as usize;
            loop {
                let mut info = MEMORY_BASIC_INFORMATION::default();
                // SAFETY: queries sub-regions of this live mapped view.
                let queried = unsafe {
                    VirtualQuery(
                        Some(cursor as *const c_void),
                        &mut info,
                        size_of::<MEMORY_BASIC_INFORMATION>(),
                    )
                };
                if queried == 0
                    || info.AllocationBase != self.view.Value
                    || info.State == MEM_FREE
                    || info.RegionSize == 0
                {
                    break;
                }
                if info.State == MEM_COMMIT {
                    committed = committed.saturating_add(info.RegionSize);
                }
                match cursor.checked_add(info.RegionSize) {
                    Some(next) => cursor = next,
                    None => break,
                }
            }
            committed
        }

        pub(super) fn signal_fresh(&self) {
            if let Some(event) = &self.ready_event {
                // SAFETY: `event.0` is an owned event handle with `EVENT_MODIFY_STATE`.
                unsafe {
                    let _ = SetEvent(event.0);
                }
            }
        }

        pub(super) fn signal_watch_wake(&self) {
            if let Some(event) = &self.watch_wake_event {
                // SAFETY: `event.0` is an owned event handle with `EVENT_MODIFY_STATE`.
                unsafe {
                    let _ = SetEvent(event.0);
                }
            }
        }

        pub(super) fn spawn_watch_waker(
            &self,
            wake: impl Fn() + Send + 'static,
        ) -> Option<WatchWakeGuard> {
            let event = Arc::clone(self.watch_wake_event.as_ref()?);
            let local_stop = Arc::new(AtomicBool::new(false));
            let wait_event = Arc::clone(&event);
            let wait_stop = Arc::clone(&local_stop);
            let thread = std::thread::Builder::new()
                .name("yapfast-watch-wake".into())
                .spawn(move || {
                    loop {
                        // SAFETY: `wait_event.0` is owned by `Arc<HandleGuard>` with SYNCHRONIZE.
                        let res = unsafe { WaitForSingleObject(wait_event.0, INFINITE) };
                        if wait_stop.load(Ordering::Acquire) || res != WAIT_OBJECT_0 {
                            break;
                        }
                        wake();
                    }
                })
                .ok()?;
            Some(WatchWakeGuard {
                stop: local_stop,
                event,
                thread: Some(thread),
            })
        }

        pub(super) fn wait_fresh(&self, timeout: std::time::Duration) -> bool {
            let Some(event) = &self.ready_event else {
                std::thread::sleep(timeout.min(std::time::Duration::from_millis(2)));
                return false;
            };
            let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: `event.0` is an owned event handle created by this process.
            unsafe { WaitForSingleObject(event.0, ms) == WAIT_OBJECT_0 }
        }

        pub(super) fn as_ptr(&self) -> *const u8 {
            self.view.Value.cast()
        }

        pub(super) fn as_mut_ptr(&mut self) -> *mut u8 {
            self.view.Value.cast()
        }

        pub(super) fn len(&self) -> usize {
            self.len
        }
    }
}

enum MapBacking {
    File(MmapMut),
    #[cfg(windows)]
    Section(win_section::SectionMap),
}

impl MapBacking {
    fn as_ptr(&self) -> *const u8 {
        match self {
            Self::File(map) => map.as_ptr(),
            #[cfg(windows)]
            Self::Section(section) => section.as_ptr(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::File(map) => map.len(),
            #[cfg(windows)]
            Self::Section(section) => section.len(),
        }
    }
}

/// A one-shot, pagefile-backed transfer. The parent owns the mapping until the
/// reader acknowledges its immutable view. No sample bytes travel over control IPC.
#[cfg(all(windows, feature = "discord"))]
pub(crate) mod snapshot {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::{Duration, Instant};
    pub fn publish(len: usize, fill: impl FnOnce(&mut [u8]) + Send + 'static) -> Result<String> {
        ensure!(len > 0 && len <= 8_000_000);
        static OUTSTANDING: AtomicU32 = AtomicU32::new(0);
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                OUTSTANDING.fetch_sub(1, Ordering::Release);
            }
        }
        anyhow::ensure!(
            OUTSTANDING
                .fetch_update(Ordering::Acquire, Ordering::Relaxed, |n| (n < 5)
                    .then_some(n + 1))
                .is_ok(),
            "{}",
            crate::clock::tr("Clip export busy", "Сохранение клипов занято")
        );
        let slot = Slot;
        let (mut map, name) = win_section::SectionMap::create(len + 4)?;
        map.commit_range(0, len + 4)?;
        std::thread::Builder::new()
            .name("clip-audio".into())
            .spawn(move || {
                let _slot = slot;
                // SAFETY: Fresh section, page aligned and fully committed. Publication
                // is a release store after the final exclusive write to the payload.
                unsafe {
                    let ptr = map.as_mut_ptr();
                    fill(std::slice::from_raw_parts_mut(ptr.add(4), len));
                    (*ptr.cast::<AtomicU32>()).store(len as u32, Ordering::Release);
                }
                map.wait_fresh(Duration::from_secs(12));
            })?;
        Ok(name)
    }
    pub fn read<T>(name: &str, consume: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
        ensure!(name.starts_with(win_section::SECTION_PREFIX));
        let map = win_section::SectionMap::open(name)?;
        ensure!(map.len() >= 4);
        let start = Instant::now();
        // SAFETY: The parent commits the entire section before sending its name.
        // A successful acquire protects the immutable data until this view drops.
        let size = unsafe { &*map.as_ptr().cast::<AtomicU32>() };
        let len = loop {
            let n = size.load(Ordering::Acquire) as usize;
            if n != 0 {
                break n;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(3),
                "clip audio timed out"
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        ensure!(len <= 8_000_000 && len <= map.len() - 4);
        map.signal_fresh();
        // SAFETY: Size checked above. The worker keeps the view alive through consume.
        consume(unsafe { std::slice::from_raw_parts(map.as_ptr().add(4), len) })
    }
}

struct Mapping {
    map: MapBacking,
    capacity: usize,
}

impl Mapping {
    fn open(file: &File) -> Result<Self> {
        // SAFETY: only Yapfast's own processes open the file, and they touch the
        // slots through the triple buffer, never the same slot at once.
        let map = unsafe { MmapMut::map_mut(file) }.context("could not map the video frames")?;
        Self::from_backing(MapBacking::File(map))
    }

    fn from_backing(map: MapBacking) -> Result<Self> {
        ensure!(map.len() >= HEADER, "the video frames file is too short");
        let mapping = Self { capacity: 0, map };
        ensure!(mapping.header().magic == MAGIC, "not a video frames file");
        let capacity = mapping.header().capacity as usize;
        ensure!(
            mapping.map.len() >= HEADER + SLOTS as usize * capacity,
            "the video frames file is too short"
        );
        Ok(Self {
            capacity,
            ..mapping
        })
    }

    fn header(&self) -> &Header {
        // SAFETY: the map is at least HEADER bytes, page aligned, and Header
        // is plain integers.
        unsafe { &*self.map.as_ptr().cast::<Header>() }
    }

    fn packed(&self) -> bool {
        self.header().flags.load(Ordering::Relaxed) & PACKED_I420 != 0
    }

    fn frame_len(&self, width: u32, height: u32) -> usize {
        capacity(width, height, self.packed())
    }

    fn slot(&self, index: u32) -> *mut u8 {
        // SAFETY: Mapping::open checked the file holds every slot.
        unsafe {
            self.map
                .as_ptr()
                .cast_mut()
                .add(HEADER + index as usize * self.capacity)
        }
    }

    fn commit_slot(&self, index: u32, len: usize) -> Result<()> {
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.map {
            return section.commit_range(HEADER + index as usize * self.capacity, len);
        }
        #[cfg(not(windows))]
        let _ = (index, len);
        Ok(())
    }

    fn discard_slot_tail(&self, index: u32, active_len: usize, committed_len: usize) -> usize {
        if committed_len <= active_len {
            return 0;
        }
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.map {
            let slot_offset = HEADER + index as usize * self.capacity;
            return section.discard_range(slot_offset + active_len, committed_len - active_len);
        }
        #[cfg(not(windows))]
        let _ = (index, active_len, committed_len);
        0
    }

    fn signal_fresh(&self) {
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.map {
            section.signal_fresh();
        }
    }

    fn signal_watch_wake(&self) {
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.map {
            section.signal_watch_wake();
        }
    }

    fn wait_fresh(&self, timeout: std::time::Duration) -> bool {
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.map {
            return section.wait_fresh(timeout);
        }
        std::thread::sleep(timeout.min(std::time::Duration::from_millis(2)));
        false
    }
}

/// The UI's side: it creates the file and shows the newest frame.
pub struct Frames {
    mapping: Mapping,
    /// The slot the UI reads, while it reads it.
    front: Mutex<u32>,
    name: Mutex<Option<Name>>,
    /// Incremented by [`Self::wake_waiter`] so [`Self::wait_fresh`] can tell an
    /// explicit shutdown/retarget wakeup apart from a stale pre-consumed event.
    wake_seq: AtomicU64,
}

/// What keeps the file's name until [`Frames::unlink`].
#[cfg(not(windows))]
type Name = tempfile::TempPath;

#[cfg(windows)]
struct Name(PathBuf);

#[cfg(windows)]
impl std::ops::Deref for Name {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

#[cfg(not(windows))]
fn create_file(directory: PathBuf) -> std::io::Result<(File, Name)> {
    let file = tempfile::Builder::new()
        .prefix("yapfast-frames-")
        .tempfile_in(directory)?;
    Ok(file.into_parts())
}

impl std::fmt::Debug for Frames {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Frames")
            .field("capacity", &self.mapping.capacity)
            .finish_non_exhaustive()
    }
}

impl Frames {
    /// Creates a file for frames up to `width` by `height` pixels.
    pub fn create(width: u32, height: u32) -> Result<Self> {
        Self::create_format(width, height, false)
    }

    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    pub fn create_i420(width: u32, height: u32) -> Result<Self> {
        Self::create_format(width, height, true)
    }

    #[cfg(not(windows))]
    fn create_format(width: u32, height: u32, i420: bool) -> Result<Self> {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|directory| directory.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let (file, name) =
            create_file(directory).context("could not create the video frames file")?;
        let capacity = capacity(width, height, i420);
        file.set_len((HEADER + SLOTS as usize * capacity) as u64)
            .context("could not size the video frames file")?;
        {
            // SAFETY: the file was just created and no one else has it yet.
            let mut map =
                unsafe { MmapMut::map_mut(&file) }.context("could not map the video frames")?;
            map[..4].copy_from_slice(&MAGIC.to_ne_bytes());
            map[4..8].copy_from_slice(&u32::try_from(capacity)?.to_ne_bytes());
            // The worker starts with slot 0 and the UI with slot 2.
            map[8..12].copy_from_slice(&1u32.to_ne_bytes());
            map[12..16].copy_from_slice(&u32::from(i420).to_ne_bytes());
        }
        Ok(Self {
            mapping: Mapping::open(&file)?,
            front: Mutex::new(2),
            name: Mutex::new(Some(name)),
            wake_seq: AtomicU64::new(0),
        })
    }

    #[cfg(windows)]
    fn create_format(width: u32, height: u32, i420: bool) -> Result<Self> {
        let capacity = capacity(width, height, i420);
        let capacity_u32 = u32::try_from(capacity)?;
        let total = HEADER + SLOTS as usize * capacity;
        let (mut section, name) = win_section::SectionMap::create(total)?;
        // SAFETY: section was just created and sized to at least HEADER bytes.
        let header_bytes = unsafe { std::slice::from_raw_parts_mut(section.as_mut_ptr(), 16) };
        header_bytes[..4].copy_from_slice(&MAGIC.to_ne_bytes());
        header_bytes[4..8].copy_from_slice(&capacity_u32.to_ne_bytes());
        // The worker starts with slot 0 and the UI with slot 2.
        header_bytes[8..12].copy_from_slice(&1u32.to_ne_bytes());
        header_bytes[12..16].copy_from_slice(&u32::from(i420).to_ne_bytes());
        Ok(Self {
            mapping: Mapping::from_backing(MapBacking::Section(section))?,
            front: Mutex::new(2),
            name: Mutex::new(Some(Name(PathBuf::from(name)))),
            wake_seq: AtomicU64::new(0),
        })
    }

    /// Whether the outgoing worker should publish frames to this local preview.
    pub fn set_preview_visible(&self, visible: bool) {
        self.set_preview_demand(visible, false);
    }

    /// A visible outgoing preview updates less often while the window is unfocused.
    pub fn set_preview_demand(&self, visible: bool, throttled: bool) {
        let demand = if !visible {
            PREVIEW_HIDDEN
        } else if throttled {
            PREVIEW_THROTTLED
        } else {
            0
        };
        let _ = self.mapping.header().flags.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| {
                let previous = value & (PREVIEW_HIDDEN | PREVIEW_THROTTLED);
                (previous != demand).then(|| {
                    let value = (value & !(PREVIEW_HIDDEN | PREVIEW_THROTTLED)) | demand;
                    if visible && (previous & PREVIEW_HIDDEN != 0 || !throttled) {
                        value | PREVIEW_REFRESH
                    } else {
                        value
                    }
                })
            },
        );
    }

    /// Whether the UI currently has at least one visible consumer (grid, PiP, or popout)
    /// for this watched stream. Transitioning from hidden to visible atomically requests
    /// an immediate static-picture refresh from the worker.
    pub fn set_watch_visible(&self, visible: bool) {
        let demand = if visible { 0 } else { WATCH_HIDDEN };
        let changed = self.mapping.header().flags.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |value| {
                let was_hidden = value & WATCH_HIDDEN != 0;
                if was_hidden == !visible {
                    return None;
                }
                let next = (value & !WATCH_HIDDEN) | demand;
                Some(if visible && was_hidden {
                    next | WATCH_REFRESH
                } else {
                    next & !WATCH_REFRESH
                })
            },
        );
        if visible && changed.is_ok() {
            self.mapping.signal_watch_wake();
        }
    }

    /// Whether the UI currently reports a visible consumer for this watched stream.
    pub fn watch_visible(&self) -> bool {
        self.mapping.header().flags.load(Ordering::Acquire) & WATCH_HIDDEN == 0
    }

    fn watch_deferred(&self) -> bool {
        self.mapping.header().flags.load(Ordering::Acquire) & WATCH_DEFERRED != 0
    }

    /// Where the worker opens the file, until [`Self::unlink`].
    pub fn path(&self) -> Option<PathBuf> {
        self.name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            .map(Path::to_owned)
    }

    /// Removes the file's name once the worker has it open. On Windows the
    /// name stays until both processes close the file.
    pub fn unlink(&self) {
        self.name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    /// Calls `show` with the newest frame's width, height and RGBA pixels,
    /// if one arrived since the last call.
    pub fn take<T>(&self, show: impl FnOnce(u32, u32, &[u8]) -> T) -> Option<T> {
        self.take_timed(show).map(|(shown, _)| shown)
    }

    /// Reads a stream frame in either the packed or legacy RGBA format.
    pub fn take_stream<T>(
        &self,
        show: impl FnOnce(u32, u32, &[u8], Option<I420<'_>>) -> T,
    ) -> Option<T> {
        self.take_slot(|w, h, color, pixels| {
            let picture = self
                .mapping
                .packed()
                .then(|| I420::from_packed_with_color(w, h, pixels, color));
            show(w, h, pixels, picture)
        })
        .map(|(shown, _)| shown)
    }

    /// Re-reads the last front stream frame without waiting for a new one,
    /// returning `None` if no frame has been taken yet.
    pub fn current_stream<T>(
        &self,
        show: impl FnOnce(u32, u32, &[u8], Option<I420<'_>>) -> T,
    ) -> Option<T> {
        if self.watch_deferred() {
            return None;
        }
        let front = self
            .front
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let header = self.mapping.header();
        let [width, height] = &header.sizes[*front as usize];
        let (width, height) = (
            width.load(Ordering::Relaxed),
            height.load(Ordering::Relaxed),
        );
        if width == 0 || height == 0 {
            return None;
        }
        let color = ColorInfo::from_raw(header.colors[*front as usize].load(Ordering::Relaxed));
        let length = self
            .mapping
            .frame_len(width, height)
            .min(self.mapping.capacity);
        // SAFETY: `*front` stays the UI's front slot until `take_timed` swaps
        // it into `middle`; the worker never writes to `*front`.
        let pixels = unsafe { std::slice::from_raw_parts(self.mapping.slot(*front), length) };
        let picture = self
            .mapping
            .packed()
            .then(|| I420::from_packed_with_color(width, height, pixels, color));
        Some(show(width, height, pixels, picture))
    }

    /// Whether the writer has published a frame that the UI has not taken yet.
    pub fn has_fresh(&self) -> bool {
        !self.watch_deferred() && self.mapping.header().middle.load(Ordering::Acquire) & FRESH != 0
    }

    /// Monotonic wake sequence incremented by [`Self::wake_waiter`].
    pub fn wake_seq(&self) -> u64 {
        self.wake_seq.load(Ordering::Acquire)
    }

    /// Blocks up to `timeout` until a fresh frame arrives (or a waiter wakeup
    /// is signaled). Returns whether a fresh frame is currently waiting.
    pub fn wait_fresh(&self, timeout: std::time::Duration) -> bool {
        let start_wake = self.wake_seq();
        self.wait_fresh_since(start_wake, timeout)
    }

    /// Like [`Self::wait_fresh`], using a `start_wake` sequence captured before
    /// the caller checked its flags and polled [`Self::take_stream`], preventing
    /// lost wakeups if [`Self::wake_waiter`] fires right before sleeping.
    pub fn wait_fresh_since(&self, start_wake: u64, timeout: std::time::Duration) -> bool {
        if self.has_fresh() {
            return true;
        }
        if self.wake_seq.load(Ordering::Acquire) != start_wake {
            return false;
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return self.has_fresh();
            };
            if remaining.is_zero() {
                return self.has_fresh();
            }
            let signaled = self.mapping.wait_fresh(remaining);
            if self.has_fresh() {
                return true;
            }
            if self.wake_seq.load(Ordering::Acquire) != start_wake || !signaled {
                return false;
            }
        }
    }

    /// Wakes a thread blocked in [`Self::wait_fresh`] (for target changes or shutdown).
    pub fn wake_waiter(&self) {
        self.wake_seq.fetch_add(1, Ordering::Release);
        self.mapping.signal_fresh();
    }

    /// Total bytes currently committed by this shared mapping in the OS (Windows
    /// `SEC_RESERVE` sections report actual `MEM_COMMIT` bytes; file mappings report
    /// their mapped byte length).
    pub fn committed_bytes(&self) -> usize {
        #[cfg(windows)]
        if let MapBacking::Section(section) = &self.mapping.map {
            return section.committed_bytes();
        }
        self.mapping.map.len()
    }

    /// Total number of fresh frames consumed from this shared mapping.
    pub fn taken_frames(&self) -> u64 {
        self.mapping.header().taken.load(Ordering::Relaxed)
    }

    /// As [`Self::take`], with when the frame shows in a video file.
    pub fn take_timed<T>(&self, show: impl FnOnce(u32, u32, &[u8]) -> T) -> Option<(T, u64)> {
        self.take_slot(|width, height, _, pixels| show(width, height, pixels))
    }

    fn take_slot<T>(&self, show: impl FnOnce(u32, u32, ColorInfo, &[u8]) -> T) -> Option<(T, u64)> {
        let header = self.mapping.header();
        if self.watch_deferred() || header.middle.load(Ordering::Acquire) & FRESH == 0 {
            return None;
        }
        let mut front = self
            .front
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.watch_deferred() || header.middle.load(Ordering::Acquire) & FRESH == 0 {
            return None;
        }
        *front = header.middle.swap(*front, Ordering::AcqRel) & !FRESH;
        header.taken.fetch_add(1, Ordering::Relaxed);
        let [width, height] = &header.sizes[*front as usize];
        let (width, height) = (
            width.load(Ordering::Relaxed),
            height.load(Ordering::Relaxed),
        );
        let color = ColorInfo::from_raw(header.colors[*front as usize].load(Ordering::Relaxed));
        let length = self
            .mapping
            .frame_len(width, height)
            .min(self.mapping.capacity);
        // SAFETY: the worker no longer writes this slot: it's the UI's front
        // until the UI swaps it back.
        let pixels = unsafe { std::slice::from_raw_parts(self.mapping.slot(*front), length) };
        let time = header.times[*front as usize].load(Ordering::Relaxed);
        Some((show(width, height, color, pixels), time))
    }
}

/// The worker's side: it fills frames.
pub struct Writer {
    mapping: Mapping,
    back: u32,
    slot_committed: [usize; SLOTS as usize],
    /// High-water mark currently resident in each slot (tracks tail discards after downscaling).
    slot_resident: [usize; SLOTS as usize],
    /// Consecutive frames smaller than `slot_resident[slot]` by at least `DOWNSCALE_MIN_SAVINGS`.
    slot_small_streak: [u32; SLOTS as usize],
    /// Cumulative tail bytes discarded via OS hints after sustained downscaling.
    reclaimed_tail_bytes: u64,
}

impl Writer {
    pub fn open(path: &Path) -> Result<Self> {
        #[cfg(windows)]
        if let Some(name) = path
            .to_str()
            .filter(|name| name.starts_with(win_section::SECTION_PREFIX))
        {
            let section = win_section::SectionMap::open(name)?;
            return Ok(Self {
                mapping: Mapping::from_backing(MapBacking::Section(section))?,
                back: 0,
                slot_committed: [0; SLOTS as usize],
                slot_resident: [0; SLOTS as usize],
                slot_small_streak: [0; SLOTS as usize],
                reclaimed_tail_bytes: 0,
            });
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .context("could not open the video frames file")?;
        Ok(Self {
            mapping: Mapping::open(&file)?,
            back: 0,
            slot_committed: [0; SLOTS as usize],
            slot_resident: [0; SLOTS as usize],
            slot_small_streak: [0; SLOTS as usize],
            reclaimed_tail_bytes: 0,
        })
    }

    /// Cumulative oversized slot tail bytes returned via OS discard hints after sustained downscaling.
    pub fn reclaimed_tail_bytes(&self) -> u64 {
        self.reclaimed_tail_bytes
    }

    /// Whether the UI currently has a visible consumer for this watched stream.
    pub fn watch_visible(&self) -> bool {
        self.mapping.header().flags.load(Ordering::Acquire) & WATCH_HIDDEN == 0
    }

    /// Linearize with the visible transition. If the UI already resumed,
    /// the decoder must publish this picture normally instead of caching it.
    pub(crate) fn defer_watch_picture(&self) -> bool {
        let flags = &self.mapping.header().flags;
        let mut old = flags.load(Ordering::Acquire);
        while old & WATCH_HIDDEN != 0 {
            if old & WATCH_DEFERRED != 0 {
                return true;
            }
            match flags.compare_exchange_weak(
                old,
                old | WATCH_DEFERRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => old = actual,
            }
        }
        false
    }

    /// Whether the UI has signaled a hidden -> visible refresh that the worker has
    /// not yet consumed.
    pub fn watch_refresh_pending(&self) -> bool {
        let value = self.mapping.header().flags.load(Ordering::Acquire);
        value & WATCH_HIDDEN == 0 && value & WATCH_REFRESH != 0
    }

    /// Spawns a zero-idle-CPU Windows wait helper that invokes `wake` whenever the UI
    /// transitions this watched stream back to visible.
    #[cfg(windows)]
    pub fn spawn_watch_waker(
        &self,
        wake: impl Fn() + Send + 'static,
    ) -> Option<win_section::WatchWakeGuard> {
        if let MapBacking::Section(section) = &self.mapping.map {
            section.spawn_watch_waker(wake)
        } else {
            None
        }
    }

    /// Consumes a pending hidden -> visible refresh request from the UI.
    /// Returns `true` if the worker should immediately republish its latest valid picture.
    pub fn take_watch_refresh(&self) -> bool {
        let flags = &self.mapping.header().flags;
        let value = flags.load(Ordering::Acquire);
        if value & WATCH_HIDDEN != 0 || value & WATCH_REFRESH == 0 {
            return false;
        }
        let prev = flags.fetch_and(!WATCH_REFRESH, Ordering::AcqRel);
        prev & WATCH_HIDDEN == 0 && prev & WATCH_REFRESH != 0
    }

    /// The largest frame, in pixels, that fits.
    pub fn fits(&self, width: u32, height: u32) -> bool {
        self.mapping.frame_len(width, height) <= self.mapping.capacity
    }

    /// Writes a frame with `fill`, which gets its RGBA pixels, then shows it.
    pub fn write(&mut self, width: u32, height: u32, fill: impl FnOnce(&mut [u8])) -> Result<()> {
        self.write_timed(width, height, 0, fill)
    }

    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    pub fn write_video(
        &mut self,
        picture: I420<'_>,
        width: u32,
        height: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<()> {
        picture.validate_planes().map_err(anyhow::Error::msg)?;
        let packed = self.mapping.packed();
        self.write_timed_colored(width, height, 0, picture.color, |pixels| {
            if packed {
                picture.pack(pixels, width, height);
            } else {
                picture.to_rgba(scratch, pixels, width, height);
            }
        })
    }

    #[cfg(feature = "discord")]
    pub(crate) fn preview_ready(&self, last: Option<std::time::Instant>) -> bool {
        let value = self.mapping.header().flags.load(Ordering::Relaxed);
        value & PREVIEW_HIDDEN == 0
            && (value & PREVIEW_REFRESH != 0
                || value & PREVIEW_THROTTLED == 0
                || last.is_none_or(|last| last.elapsed() >= BACKGROUND_PREVIEW_INTERVAL))
    }

    #[cfg(all(feature = "discord", windows, hwenc))]
    pub(crate) fn preview_visible(&self) -> bool {
        self.mapping.header().flags.load(Ordering::Relaxed) & PREVIEW_HIDDEN == 0
    }

    #[cfg(feature = "discord")]
    pub(crate) fn preview_refresh_requested(&self) -> bool {
        self.mapping.header().flags.load(Ordering::Relaxed) & (PREVIEW_HIDDEN | PREVIEW_REFRESH)
            == PREVIEW_REFRESH
    }

    /// Checks demand before scaling. Consume the refresh request before writing
    /// so a renewed request racing with publication is kept for the next frame.
    #[cfg(feature = "discord")]
    pub(crate) fn begin_preview_frame(&self) -> bool {
        let flags = &self.mapping.header().flags;
        let value = flags.load(Ordering::Relaxed);
        if value & PREVIEW_HIDDEN != 0 {
            return false;
        }
        if value & PREVIEW_REFRESH != 0 {
            return flags.fetch_and(!PREVIEW_REFRESH, Ordering::Relaxed) & PREVIEW_HIDDEN == 0;
        }
        true
    }

    /// Whether the middle slot currently holds a fresh frame not yet consumed by the UI.
    pub fn has_fresh(&self) -> bool {
        self.mapping.header().middle.load(Ordering::Acquire) & FRESH != 0
    }

    /// Total number of fresh frames consumed by the reader side.
    pub fn taken_frames(&self) -> u64 {
        self.mapping.header().taken.load(Ordering::Relaxed)
    }

    /// Total number of fresh frames overwritten before the reader consumed them.
    pub fn overwritten_frames(&self) -> u64 {
        self.mapping.header().overwritten.load(Ordering::Relaxed)
    }

    /// As [`Self::write`], for a frame of a video file showing at `time_ms`.
    /// Returns an error without publishing or marking the slot `FRESH` if the frame
    /// exceeds slot capacity or backing page commit fails.
    pub fn write_timed(
        &mut self,
        width: u32,
        height: u32,
        time_ms: u64,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<()> {
        self.write_timed_colored(width, height, time_ms, ColorInfo::default(), fill)
    }

    fn write_timed_colored(
        &mut self,
        width: u32,
        height: u32,
        time_ms: u64,
        color: ColorInfo,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<()> {
        ensure!(
            width > 0 && height > 0 && self.fits(width, height),
            "video frame {width}x{height} does not fit slot capacity {}",
            self.mapping.capacity
        );
        let frame_len = self.mapping.frame_len(width, height);
        let slot = self.back as usize;
        if frame_len > self.slot_committed[slot] {
            if let Err(error) = self.mapping.commit_slot(self.back, frame_len) {
                tracing::warn!(%error, width, height, "could not commit video frame slot");
                return Err(error);
            }
            self.slot_committed[slot] = frame_len;
        }
        if frame_len > self.slot_resident[slot] {
            self.slot_resident[slot] = frame_len;
            self.slot_small_streak[slot] = 0;
        } else if self.slot_resident[slot].saturating_sub(frame_len) >= DOWNSCALE_MIN_SAVINGS {
            self.slot_small_streak[slot] = self.slot_small_streak[slot].saturating_add(1);
            if self.slot_small_streak[slot] >= DOWNSCALE_RECLAIM_FRAMES {
                let discarded =
                    self.mapping
                        .discard_slot_tail(self.back, frame_len, self.slot_resident[slot]);
                if discarded > 0 {
                    self.reclaimed_tail_bytes =
                        self.reclaimed_tail_bytes.saturating_add(discarded as u64);
                    self.slot_resident[slot] = frame_len;
                }
                self.slot_small_streak[slot] = 0;
            }
        } else {
            self.slot_small_streak[slot] = 0;
        }
        // SAFETY: the back slot is committed through `frame_len` and owned by the
        // worker alone until it's swapped in.
        let pixels =
            unsafe { std::slice::from_raw_parts_mut(self.mapping.slot(self.back), frame_len) };
        fill(pixels);
        let header = self.mapping.header();
        let [w, h] = &header.sizes[self.back as usize];
        w.store(width, Ordering::Relaxed);
        h.store(height, Ordering::Relaxed);
        header.times[self.back as usize].store(time_ms, Ordering::Relaxed);
        header.colors[self.back as usize].store(color.to_raw(), Ordering::Relaxed);
        let previous = header.middle.swap(self.back | FRESH, Ordering::AcqRel);
        if previous & FRESH != 0 {
            header.overwritten.fetch_add(1, Ordering::Relaxed);
        }
        self.back = previous & !FRESH;
        // Only this writer sets DEFERRED. Publish the new middle slot before
        // letting a resumed reader touch it; preserve concurrent demand bits.
        if header.flags.load(Ordering::Relaxed) & WATCH_DEFERRED != 0 {
            header.flags.fetch_and(!WATCH_DEFERRED, Ordering::Release);
        }
        self.mapping.signal_fresh();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_stream_frames_match_the_rgba_path() {
        let (width, height) = (9, 7);
        let bytes: Vec<_> = (0..I420::packed_len(width, height))
            .map(|n| (n * 17) as u8)
            .collect();
        let source = I420::from_packed(width, height, &bytes);
        let frames = Frames::create_i420(width, height).unwrap();
        let mut writer = Writer::open(&frames.path().unwrap()).unwrap();
        for (w, h) in [(width, height), (6, 4)] {
            let mut scratch = Vec::new();
            let mut expected = vec![0; (w * h * 4) as usize];
            source.to_rgba(&mut scratch, &mut expected, w, h);
            writer.write_video(source, w, h, &mut scratch).unwrap();
            let shown = frames
                .take_stream(|w, h, pixels, picture| {
                    assert_eq!(pixels.len(), I420::packed_len(w, h));
                    let mut rgba = vec![0; (w * h * 4) as usize];
                    picture.unwrap().to_rgba(&mut scratch, &mut rgba, w, h);
                    rgba
                })
                .unwrap();
            assert_eq!(shown, expected);
        }
    }

    #[test]
    fn packed_stream_frames_preserve_color_info() {
        let (w, h) = (8, 4);
        let bytes = vec![128u8; I420::packed_len(w, h)];
        let source = I420::from_packed_with_color(w, h, &bytes, ColorInfo::BT709_FULL);
        let frames = Frames::create_i420(w, h).unwrap();
        let mut writer = Writer::open(&frames.path().unwrap()).unwrap();
        let mut scratch = Vec::new();
        writer.write_video(source, w, h, &mut scratch).unwrap();
        let taken_color = frames
            .take_stream(|_, _, _, pic| pic.unwrap().color)
            .unwrap();
        assert_eq!(taken_color, ColorInfo::BT709_FULL);
        let current_color = frames
            .current_stream(|_, _, _, pic| pic.unwrap().color)
            .unwrap();
        assert_eq!(current_color, ColorInfo::BT709_FULL);
    }

    #[test]
    fn frames_pass_from_writer_to_reader() {
        let frames = Frames::create(4, 2).unwrap();
        let path = frames.path().unwrap();
        #[cfg(windows)]
        assert!(
            path.to_str()
                .unwrap()
                .starts_with(win_section::SECTION_PREFIX)
        );
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();
        assert!(frames.path().is_none());
        assert!(!path.exists());
        assert!(frames.take(|_, _, _| ()).is_none(), "nothing yet");
        assert!(writer.fits(2, 4) && !writer.fits(5, 2));

        writer.write(2, 1, |pixels| pixels.fill(1)).unwrap();
        writer.write(4, 2, |pixels| pixels.fill(2)).unwrap();
        let newest = frames.take(|width, height, pixels| (width, height, pixels.to_vec()));
        assert_eq!(newest, Some((4, 2, vec![2; 32])), "only the newest");
        assert!(frames.take(|_, _, _| ()).is_none(), "taken once");

        // Many frames while the UI holds one: it never sees a partial frame.
        for value in 3..10 {
            writer.write(1, 1, |pixels| pixels.fill(value)).unwrap();
        }
        assert_eq!(
            frames.take(|_, _, pixels| pixels.to_vec()),
            Some(vec![9; 4])
        );

        // A video's frames carry their time.
        writer
            .write_timed(1, 1, 1234, |pixels| pixels.fill(0))
            .unwrap();
        assert_eq!(frames.take_timed(|_, _, _| ()), Some(((), 1234)));

        drop((writer, frames));
        assert!(!path.exists(), "gone once both let go");
    }

    #[cfg(windows)]
    #[test]
    fn windows_file_fallback_round_trips() {
        let cap = capacity(2, 2, false);
        let temp = tempfile::NamedTempFile::new().unwrap();
        temp.as_file()
            .set_len((HEADER + SLOTS as usize * cap) as u64)
            .unwrap();
        {
            let mut map = unsafe { MmapMut::map_mut(temp.as_file()) }.unwrap();
            map[..4].copy_from_slice(&MAGIC.to_ne_bytes());
            map[4..8].copy_from_slice(&(cap as u32).to_ne_bytes());
            map[8..12].copy_from_slice(&1u32.to_ne_bytes());
            map[12..16].copy_from_slice(&0u32.to_ne_bytes());
        }
        let frames = Frames {
            mapping: Mapping::open(temp.as_file()).unwrap(),
            front: Mutex::new(2),
            name: Mutex::new(None),
            wake_seq: AtomicU64::new(0),
        };
        let mut writer = Writer::open(temp.path()).unwrap();
        writer.write(2, 2, |pixels| pixels.fill(7)).unwrap();
        assert_eq!(
            frames.take(|width, height, pixels| (width, height, pixels.to_vec())),
            Some((2, 2, vec![7; 16]))
        );
    }

    #[test]
    fn current_stream_rereads_last_front_frame_and_is_none_before_first() {
        let frames = Frames::create(2, 2).unwrap();
        let path = frames.path().unwrap();
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        assert!(frames.current_stream(|w, h, _, _| (w, h)).is_none());
        writer.write(2, 2, |pixels| pixels.fill(5)).unwrap();
        assert!(
            frames.current_stream(|w, h, _, _| (w, h)).is_none(),
            "unread middle frame is not in front yet"
        );
        assert_eq!(
            frames.take_stream(|w, h, pixels, pic| (w, h, pixels[0], pic.is_some())),
            Some((2, 2, 5, false))
        );
        assert_eq!(
            frames.current_stream(|w, h, pixels, pic| (w, h, pixels[0], pic.is_some())),
            Some((2, 2, 5, false))
        );
        assert_eq!(
            frames.current_stream(|w, h, pixels, _| (w, h, pixels.len())),
            Some((2, 2, 16))
        );
    }

    #[cfg(feature = "discord")]
    #[test]
    fn preview_demand_tracks_visibility_throttle_and_refresh() {
        let frames = Frames::create_i420(4, 2).unwrap();
        let path = frames.path().unwrap();
        let writer = Writer::open(&path).unwrap();
        frames.unlink();

        assert!(writer.preview_ready(None));
        assert!(writer.begin_preview_frame());
        assert!(!writer.preview_refresh_requested());

        frames.set_preview_demand(false, true);
        assert!(!writer.preview_ready(None));
        assert!(!writer.begin_preview_frame());

        frames.set_preview_demand(true, true);
        assert!(writer.preview_refresh_requested());
        assert!(writer.preview_ready(None));
        assert!(writer.begin_preview_frame());
        assert!(!writer.preview_refresh_requested());
        assert!(!writer.preview_ready(Some(std::time::Instant::now())));
        assert!(writer.preview_ready(Some(
            std::time::Instant::now()
                - BACKGROUND_PREVIEW_INTERVAL
                - std::time::Duration::from_millis(5)
        )));

        frames.set_preview_demand(true, false);
        assert!(writer.preview_refresh_requested());
        assert!(writer.preview_ready(Some(std::time::Instant::now())));
    }

    #[test]
    fn tracks_taken_overwritten_and_wakes_waiter_on_fresh_frame() {
        let frames = std::sync::Arc::new(Frames::create(4, 2).unwrap());
        let path = frames.path().unwrap();
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        assert_eq!(writer.taken_frames(), 0);
        assert_eq!(writer.overwritten_frames(), 0);
        assert!(!frames.has_fresh());

        writer.write(4, 2, |buf| buf.fill(1)).unwrap();
        assert!(frames.has_fresh());
        writer.write(4, 2, |buf| buf.fill(2)).unwrap();
        assert_eq!(writer.overwritten_frames(), 1);
        assert_eq!(frames.take(|_, _, p| p[0]), Some(2));
        assert_eq!(writer.taken_frames(), 1);
        assert_eq!(frames.taken_frames(), 1);
        assert!(!frames.has_fresh());

        let reader = frames.clone();
        let waiter =
            std::thread::spawn(move || reader.wait_fresh(std::time::Duration::from_millis(500)));
        std::thread::sleep(std::time::Duration::from_millis(10));
        writer.write(4, 2, |buf| buf.fill(9)).unwrap();
        assert!(waiter.join().unwrap());
        assert_eq!(frames.take(|_, _, p| p[0]), Some(9));
        assert_eq!(writer.taken_frames(), 2);
    }

    #[test]
    fn wait_fresh_since_handles_pre_wait_wake_without_sleeping() {
        let frames = std::sync::Arc::new(Frames::create(4, 2).unwrap());
        let _writer = Writer::open(&frames.path().unwrap()).unwrap();
        frames.unlink();

        let seq = frames.wake_seq();
        // Simulate update_target / wake_waiter firing before wait_fresh_since is entered.
        frames.wake_waiter();
        let started = std::time::Instant::now();
        let has_fresh = frames.wait_fresh_since(seq, std::time::Duration::from_millis(500));
        assert!(!has_fresh, "no frame was written, only a waiter wakeup");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "must not sleep full timeout on pre-wait wake ({:?})",
            started.elapsed()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_sec_reserve_commits_slots_lazily_across_resolutions() {
        let frames = Frames::create_i420(3840, 2160).unwrap();
        let path = frames.path().unwrap();
        let committed = |f: &Frames| match &f.mapping.map {
            MapBacking::Section(section) => section.committed_bytes(),
            MapBacking::File(_) => unreachable!(),
        };
        let initial_committed = committed(&frames);
        assert!(
            initial_committed <= 64 * 1024,
            "4K section should only commit header initially (got {initial_committed} B)"
        );

        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        // Exercise 1080p -> 1440p -> 4K across all 3 triple-buffer slots with unaligned starts/ends.
        for (idx, (w, h, marker)) in [
            (1920u32, 1080u32, 0x11u8),
            (1920, 1080, 0x22),
            (1920, 1080, 0x33),
            (2560, 1440, 0x44),
            (2560, 1440, 0x55),
            (3840, 2160, 0x66),
            (3840, 2160, 0x77),
            (3840, 2160, 0x88),
        ]
        .into_iter()
        .enumerate()
        {
            let expected_len = I420::packed_len(w, h);
            writer
                .write(w, h, |buf| {
                    assert_eq!(buf.len(), expected_len);
                    buf[0] = marker;
                    buf[expected_len / 2] = marker.wrapping_add(1);
                    buf[expected_len - 1] = marker.wrapping_add(2);
                })
                .unwrap();
            let (rw, rh, first, mid, last) = frames
                .take_stream(|fw, fh, pixels, pic| {
                    assert!(pic.is_some());
                    (
                        fw,
                        fh,
                        pixels[0],
                        pixels[pixels.len() / 2],
                        pixels[pixels.len() - 1],
                    )
                })
                .expect("written frame must be readable across mapped views");
            assert_eq!(
                (rw, rh, first, mid, last),
                (w, h, marker, marker.wrapping_add(1), marker.wrapping_add(2))
            );
            if idx == 2 {
                let after_1080p = committed(&frames);
                assert!(
                    after_1080p < 14 * 1024 * 1024,
                    "1080p across 3 slots must stay well under 35.6 MiB full 4K commit (got {after_1080p} B)"
                );
            }
        }
    }

    #[test]
    fn write_errors_on_oversized_or_empty_frame_without_marking_fresh_or_overwritten() {
        let frames = Frames::create(4, 2).unwrap();
        let path = frames.path().unwrap();
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        assert!(writer.write(0, 2, |_| {}).is_err());
        assert!(writer.write(5, 2, |_| {}).is_err());
        assert!(!frames.has_fresh());
        assert_eq!(writer.overwritten_frames(), 0);
        assert_eq!(frames.taken_frames(), 0);
    }

    #[test]
    fn watch_visibility_flags_request_refresh_only_on_hidden_to_visible() {
        let frames = Frames::create_i420(4, 2).unwrap();
        let path = frames.path().unwrap();
        let writer = Writer::open(&path).unwrap();
        frames.unlink();

        assert!(frames.watch_visible());
        assert!(writer.watch_visible());
        assert!(!writer.take_watch_refresh());

        frames.set_watch_visible(false);
        assert!(!frames.watch_visible());
        assert!(!writer.watch_visible());
        assert!(!writer.take_watch_refresh());

        frames.set_watch_visible(false);
        assert!(!writer.take_watch_refresh());

        frames.set_watch_visible(true);
        assert!(writer.watch_visible());
        assert!(writer.take_watch_refresh());
        assert!(!writer.take_watch_refresh());
    }

    #[cfg(windows)]
    #[test]
    fn sustained_4k_to_720p_downscale_discards_oversized_tail_pages_safely() {
        let frames = Frames::create_i420(3840, 2160).unwrap();
        let path = frames.path().unwrap();
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        for i in 0..6u8 {
            writer
                .write(3840, 2160, |buf| {
                    buf[0] = i;
                    *buf.last_mut().unwrap() = i;
                })
                .unwrap();
            let _ = frames.take_stream(|w, h, _, _| (w, h));
        }
        assert_eq!(writer.reclaimed_tail_bytes(), 0);

        // Brief 720p dip below hysteresis threshold does not thrash discard.
        for _ in 0..10 {
            writer.write(1280, 720, |buf| buf.fill(0x33)).unwrap();
            let _ = frames.take_stream(|w, h, _, _| (w, h));
        }
        assert_eq!(writer.reclaimed_tail_bytes(), 0);

        // Sustained 720p playback triggers tail page discard across all 3 slots.
        for step in 0..(DOWNSCALE_RECLAIM_FRAMES * 3 + 6) {
            let tag = (step & 0xff) as u8;
            writer
                .write(1280, 720, |buf| {
                    buf[0] = tag;
                    *buf.last_mut().unwrap() = tag.wrapping_add(1);
                })
                .unwrap();
            let read = frames
                .take_stream(|w, h, pixels, _| (w, h, pixels[0], *pixels.last().unwrap()))
                .unwrap();
            assert_eq!(read, (1280, 720, tag, tag.wrapping_add(1)));
        }
        assert!(
            writer.reclaimed_tail_bytes() >= 20 * 1024 * 1024,
            "expected >= 20 MiB tail pages discarded across 3 slots, got {}",
            writer.reclaimed_tail_bytes()
        );

        // Upscaling back to 4K after discard still writes and reads cleanly.
        writer
            .write(3840, 2160, |buf| {
                buf[0] = 0xAA;
                *buf.last_mut().unwrap() = 0x55;
            })
            .unwrap();
        let back_4k = frames
            .take_stream(|w, h, pixels, _| (w, h, pixels[0], *pixels.last().unwrap()))
            .unwrap();
        assert_eq!(back_4k, (3840, 2160, 0xAA, 0x55));
    }

    #[cfg(windows)]
    #[test]
    fn watch_waker_fires_immediately_on_hidden_to_visible_and_stops_cleanly() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let frames = Frames::create_i420(64, 64).unwrap();
        let path = frames.path().unwrap();
        let writer = Writer::open(&path).unwrap();
        frames.unlink();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let guard = writer
            .spawn_watch_waker(move || {
                wakes_cb.fetch_add(1, Ordering::Release);
            })
            .expect("Windows named section creates watch wake event");

        frames.set_watch_visible(false);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert_eq!(wakes.load(Ordering::Acquire), 0);

        frames.set_watch_visible(true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while wakes.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(wakes.load(Ordering::Acquire), 1);
        assert!(writer.watch_refresh_pending());
        assert!(writer.take_watch_refresh());
        assert!(!writer.watch_refresh_pending());

        drop(guard);
    }
}
