//! A console for one child process. No TCP listener or shared credentials. Clipboard text
//! moves only in the directions the machine allows, on request or, for a machine that
//! chose it, automatically while its console is shown.
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, SyncSender},
};
use std::time::Instant;

/// Host text on its way to the guest clipboard. The text travels with the
/// command, so a send can never take another send's payload, and a command
/// the queue refuses leaves nothing behind for a later one to pick up.
///
/// A manual send, from the Devices command, is delivered whenever the
/// runner reaches it. An automatic send carries the console epoch it was
/// queued in: hiding, parking or reopening the console moves the epoch,
/// and the runner drops an automatic send from an earlier epoch instead
/// of delivering host text to the guest after the console was hidden.
#[derive(Clone, Debug)]
pub struct Paste {
    text: String,
    automatic: Option<(Arc<AtomicU64>, u64)>,
}

impl PartialEq for Paste {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && match (&self.automatic, &other.automatic) {
                (None, None) => true,
                (Some((epoch, queued)), Some((other_epoch, other_queued))) => {
                    Arc::ptr_eq(epoch, other_epoch) && queued == other_queued
                }
                _ => false,
            }
    }
}
impl Eq for Paste {}

impl Paste {
    /// Text the user asked to send, delivered whenever the runner reaches it.
    pub fn manual(text: String) -> Self {
        Self { text, automatic: None }
    }
    /// Text automatic sync offered in the console epoch `epoch` now holds.
    fn automatic(text: String, epoch: &Arc<AtomicU64>) -> Self {
        Self { text, automatic: Some((Arc::clone(epoch), epoch.load(Ordering::SeqCst))) }
    }
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
    /// Whether this send is still wanted when the runner reaches it. A
    /// manual send always is; an automatic one only in its own epoch.
    pub(crate) fn still_wanted(&self) -> bool {
        self.automatic.as_ref().is_none_or(|(epoch, queued)| epoch.load(Ordering::SeqCst) == *queued)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    Pause,
    Resume,
    Shutdown,
    Reset,
    PowerOff,
    CtrlAltDel,
    Eject,
    Link(bool),
    Key(u32, bool),
    Pointer(u16, u16, u8),
    /// Pointer movement in guest pixels with the buttons held, for a guest that takes no positions
    /// (see [`Notice::Relative`]).
    Motion(i16, i16, u8),
    /// Ask the guest for a display of this many pixels. The guest decides whether to follow.
    Resize(u16, u16),
    /// Offer this host text to the guest clipboard. [`Console::send`]
    /// checks the text the same way [`Console::send_clipboard`] does.
    Paste(Paste),
    /// Show this guest monitor, counted from 0. Frames, pointer positions and size requests follow it.
    Monitor(usize),
    /// Copy this host file into the guest folder, keeping its name.
    /// [`Console::send`] checks the file and the folder the same way
    /// [`Console::send_file`] does.
    SendFile {
        source: String,
        folder: String,
    },
}
#[derive(Debug)]
pub enum Notice {
    /// The guest is running, and when the runner received the transition.
    /// A guest copy the runner received after that moment crossed while
    /// the guest ran, even when the client processes both notices in one
    /// later batch.
    Running {
        at: std::time::Instant,
    },
    Paused,
    Error(String),
    /// Something the guest or the session did, and when the runner
    /// received it. The time tells a guest copy received after a reset
    /// from one queued before it, as with [`Notice::Running`].
    Message {
        text: String,
        at: std::time::Instant,
    },
    /// Text the guest copied, and when the runner received it. The client
    /// decides whether it reaches the host clipboard; the time tells a copy
    /// made while the console was shown and running from one queued before.
    Clipboard {
        text: String,
        at: std::time::Instant,
    },
    /// What the guest reports about itself, when it changed.
    Guest(crate::GuestInfo),
    /// The guest has more than one monitor and the console now shows this one, counted from 0.
    /// Frames taken after this notice belong to it.
    Monitor(usize),
    /// Whether the guest's pointer takes movement only, as a PS/2 mouse does, or positions, as a tablet
    /// does. A QEMU guest changes this when its USB tablet driver starts or stops.
    Relative(bool),
}
impl Notice {
    /// A message notice stamped when the runner received it.
    pub fn message(text: String) -> Self {
        Notice::Message { text, at: std::time::Instant::now() }
    }
}

/// Bounding rectangle of pixels updated inside a guest framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl DirtyRect {
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn area(&self) -> usize {
        self.width.saturating_mul(self.height)
    }

    pub const fn fits_in(&self, frame_width: usize, frame_height: usize) -> bool {
        matches!(self.x.checked_add(self.width), Some(end) if end <= frame_width)
            && matches!(self.y.checked_add(self.height), Some(end) if end <= frame_height)
    }

    /// Smallest rectangle enclosing both `self` and `other`.
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.x.saturating_add(self.width).max(other.x.saturating_add(other.width));
        let y1 = self.y.saturating_add(self.height).max(other.y.saturating_add(other.height));
        Self { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    }
}

/// Tightly packed RGBA8888 sub-rectangle for partial GPU texture updates (`set_partial`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramePatch {
    pub frame_width: usize,
    pub frame_height: usize,
    pub rect: DirtyRect,
    pub pixels: Vec<u8>,
}

/// Backend-neutral display surface update published to the desktop console.
#[derive(Clone)]
pub enum SurfaceUpdate {
    Full(Frame),
    Partial(FramePatch),
}

impl SurfaceUpdate {
    pub fn frame_size(&self) -> (usize, usize) {
        match self {
            Self::Full(frame) => (frame.width, frame.height),
            Self::Partial(patch) => (patch.frame_width, patch.frame_height),
        }
    }

    pub fn pixel_bytes(&self) -> usize {
        match self {
            Self::Full(frame) => frame.pixels.len(),
            Self::Partial(patch) => patch.pixels.len(),
        }
    }
}

/// Rolling display delivery and input-to-frame timing telemetry for an attached console.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayMetrics {
    pub full_frames: u64,
    pub partial_frames: u64,
    pub pixel_bytes_copied: u64,
    /// Recent guest frame delivery rate scaled by 10 (e.g. `295` means `29.5 fps`).
    pub recent_fps_tenths: u32,
    /// 95th-percentile interval between recent published frames, in milliseconds.
    pub p95_frame_interval_ms: Option<u32>,
    /// 95th-percentile latency from console input queueing to the next published frame, in milliseconds.
    pub p95_input_to_frame_ms: Option<u32>,
}

impl DisplayMetrics {
    pub const fn total_frames(&self) -> u64 {
        self.full_frames.saturating_add(self.partial_frames)
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.recent_fps_tenths > 0 {
            parts.push(format!("{}.{} fps", self.recent_fps_tenths / 10, self.recent_fps_tenths % 10));
        }
        if let Some(frame_ms) = self.p95_frame_interval_ms {
            parts.push(format!("p95 frame {frame_ms} ms"));
        }
        if let Some(input_ms) = self.p95_input_to_frame_ms {
            parts.push(format!("p95 input {input_ms} ms"));
        }
        parts.push(format!("{} partial / {} full", self.partial_frames, self.full_frames));
        let mib_tenths = (self.pixel_bytes_copied.saturating_mul(10)) / (1024 * 1024);
        parts.push(format!("{}.{} MiB copied", mib_tenths / 10, mib_tenths % 10));
        parts.join(" · ")
    }
}

#[derive(Default, Clone)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Extract a tightly packed RGBA sub-rectangle without cloning the full framebuffer.
    pub fn extract_patch(&self, rect: DirtyRect) -> Option<FramePatch> {
        if rect.is_empty() || !rect.fits_in(self.width, self.height) {
            return None;
        }
        if self.pixels.len() != self.width.checked_mul(self.height)?.checked_mul(4)? {
            return None;
        }
        let row_bytes = rect.width.checked_mul(4)?;
        let mut pixels = Vec::with_capacity(row_bytes.checked_mul(rect.height)?);
        for y in rect.y..rect.y + rect.height {
            let start = (y * self.width + rect.x) * 4;
            pixels.extend_from_slice(&self.pixels[start..start + row_bytes]);
        }
        Some(FramePatch { frame_width: self.width, frame_height: self.height, rect, pixels })
    }

    /// Blit a partial dirty rectangle into this full framebuffer, keeping screenshots exact.
    pub fn apply_patch(&mut self, patch: &FramePatch) -> bool {
        if self.width != patch.frame_width
            || self.height != patch.frame_height
            || patch.rect.is_empty()
            || !patch.rect.fits_in(self.width, self.height)
        {
            return false;
        }
        let Some(row_bytes) = patch.rect.width.checked_mul(4) else { return false };
        let Some(expected_patch_len) = row_bytes.checked_mul(patch.rect.height) else { return false };
        let Some(expected_frame_len) = self.width.checked_mul(self.height).and_then(|n| n.checked_mul(4)) else {
            return false;
        };
        if patch.pixels.len() != expected_patch_len || self.pixels.len() != expected_frame_len {
            return false;
        }
        for row in 0..patch.rect.height {
            let src_start = row * row_bytes;
            let dst_start = ((patch.rect.y + row) * self.width + patch.rect.x) * 4;
            self.pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&patch.pixels[src_start..src_start + row_bytes]);
        }
        true
    }
}

const METRICS_WINDOW: usize = 64;

fn p95_ms(samples: &VecDeque<u32>) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let rank = (sorted.len() * 95).div_ceil(100).saturating_sub(1);
    sorted.get(rank).copied()
}

/// Shared latest-frame slot coalescing dirty patches and recording bounded display telemetry.
#[derive(Default)]
pub(crate) struct FrameSlot {
    pending: Option<SurfaceUpdate>,
    /// Dimensions of the base texture held by a consumer using `display_update`.
    /// Left `None` for callers that only read complete frames via `Console::frame()`.
    base_size: Option<(usize, usize)>,
    full_frames: u64,
    partial_frames: u64,
    pixel_bytes_copied: u64,
    frame_times: VecDeque<Instant>,
    frame_intervals_ms: VecDeque<u32>,
    pending_input_at: Option<Instant>,
    input_latencies_ms: VecDeque<u32>,
}

impl FrameSlot {
    fn record_publish(&mut self, at: Instant, partial: bool, bytes: usize) {
        if partial {
            self.partial_frames = self.partial_frames.saturating_add(1);
        } else {
            self.full_frames = self.full_frames.saturating_add(1);
        }
        self.pixel_bytes_copied = self.pixel_bytes_copied.saturating_add(bytes as u64);
        if let Some(&prev) = self.frame_times.back() {
            let interval_ms = at.saturating_duration_since(prev).as_millis().min(u128::from(u32::MAX)) as u32;
            if self.frame_intervals_ms.len() >= METRICS_WINDOW {
                self.frame_intervals_ms.pop_front();
            }
            self.frame_intervals_ms.push_back(interval_ms);
        }
        if self.frame_times.len() >= METRICS_WINDOW {
            self.frame_times.pop_front();
        }
        self.frame_times.push_back(at);
        if let Some(sent_at) = self.pending_input_at.take() {
            let latency_ms = at.saturating_duration_since(sent_at).as_millis().min(u128::from(u32::MAX)) as u32;
            if self.input_latencies_ms.len() >= METRICS_WINDOW {
                self.input_latencies_ms.pop_front();
            }
            self.input_latencies_ms.push_back(latency_ms);
        }
    }

    pub(crate) fn publish_full(&mut self, frame: Frame) {
        self.publish_full_at(frame, Instant::now());
    }

    pub(crate) fn publish_full_at(&mut self, frame: Frame, at: Instant) {
        let bytes = frame.pixels.len();
        self.pending = Some(SurfaceUpdate::Full(frame));
        self.record_publish(at, false, bytes);
    }

    /// Publish only the coalesced dirty sub-rectangle when the consumer already holds a base
    /// texture of the same dimensions and the dirty area is strictly under half the frame.
    #[cfg(any(test, qemu_host))]
    pub(crate) fn publish_dirty(&mut self, latest: &Frame, dirty: DirtyRect) {
        self.publish_dirty_at(latest, dirty, Instant::now());
    }

    #[cfg(any(test, qemu_host))]
    pub(crate) fn publish_dirty_at(&mut self, latest: &Frame, dirty: DirtyRect, at: Instant) {
        let can_patch = self.base_size == Some((latest.width, latest.height))
            && !dirty.is_empty()
            && dirty.fits_in(latest.width, latest.height)
            && !matches!(self.pending, Some(SurfaceUpdate::Full(_)));
        if can_patch {
            let effective = match &self.pending {
                Some(SurfaceUpdate::Partial(prev))
                    if prev.frame_width == latest.width && prev.frame_height == latest.height =>
                {
                    prev.rect.union(dirty)
                }
                _ => dirty,
            };
            let full_area = latest.width.saturating_mul(latest.height);
            if effective.area().saturating_mul(2) < full_area
                && let Some(patch) = latest.extract_patch(effective)
            {
                let bytes = patch.pixels.len();
                self.pending = Some(SurfaceUpdate::Partial(patch));
                self.record_publish(at, true, bytes);
                return;
            }
        }
        self.publish_full_at(latest.clone(), at);
    }

    #[cfg(any(test, qemu_host))]
    pub(crate) fn clear(&mut self) {
        self.pending = None;
        self.base_size = None;
    }

    pub(crate) fn take_full(&mut self) -> Option<Frame> {
        match self.pending.take() {
            Some(SurfaceUpdate::Full(frame)) => Some(frame),
            Some(SurfaceUpdate::Partial(_)) | None => None,
        }
    }

    pub(crate) fn take_update(&mut self) -> Option<SurfaceUpdate> {
        let update = self.pending.take()?;
        if let SurfaceUpdate::Full(frame) = &update {
            self.base_size = Some((frame.width, frame.height));
        }
        Some(update)
    }

    pub(crate) fn note_input(&mut self, at: Instant) {
        if self.pending_input_at.is_none() {
            self.pending_input_at = Some(at);
        }
    }

    pub(crate) fn metrics(&self) -> DisplayMetrics {
        let recent_fps_tenths = if self.frame_times.len() >= 2 {
            let first = *self.frame_times.front().unwrap();
            let last = *self.frame_times.back().unwrap();
            let span_ms = last.saturating_duration_since(first).as_millis();
            let intervals = (self.frame_times.len() - 1) as u128;
            (intervals * 10_000).checked_div(span_ms).map_or(0, |v| v.min(u128::from(u32::MAX)) as u32)
        } else {
            0
        };
        DisplayMetrics {
            full_frames: self.full_frames,
            partial_frames: self.partial_frames,
            pixel_bytes_copied: self.pixel_bytes_copied,
            recent_fps_tenths,
            p95_frame_interval_ms: p95_ms(&self.frame_intervals_ms),
            p95_input_to_frame_ms: p95_ms(&self.input_latencies_ms),
        }
    }
}

pub struct Console {
    pub(crate) tx: SyncSender<Control>,
    pub(crate) events: Receiver<Notice>,
    pub(crate) frame: Arc<Mutex<FrameSlot>>,
}

/// Whether host text is longer than [`Console::send_clipboard`] accepts. Automatic sync
/// asks first, so a refusal is told apart from a queue that could not take the text.
pub fn clipboard_text_too_large(text: &str) -> bool {
    text.len() > boxcraft_model::Clipboard::MAX_BYTES
}

/// The most clipboard text, in bytes, that crosses in either direction.
pub fn clipboard_text_limit() -> usize {
    boxcraft_model::Clipboard::MAX_BYTES
}

/// Whether host text may cross to the guest clipboard at all: some text,
/// within the limit both directions share, and no NUL a guest agent could
/// cut the text at. Every path that queues a paste asks here, so the
/// generic [`Console::send`] cannot carry what the helpers refuse.
pub(crate) fn check_clipboard_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err("The host clipboard has no text".into());
    }
    if clipboard_text_too_large(text) {
        return Err("The host clipboard text is larger than 64 KiB and was not sent".into());
    }
    if text.contains('\0') {
        return Err("The host clipboard text holds a NUL character and was not sent".into());
    }
    Ok(())
}

/// Whether a host file may be copied into a guest folder: a regular file
/// of up to 64 MiB, and an absolute guest folder, neither holding control
/// characters a line-based helper could read as another command. Returns
/// the file's size. Every path that queues or carries out a copy asks
/// here, so the generic [`Console::send`] cannot carry what
/// [`Console::send_file`] refuses.
pub(crate) fn check_send_file(source: &str, folder: &str) -> Result<u64, String> {
    let unusable = |text: &str| text.chars().any(char::is_control);
    if unusable(source) || unusable(folder) {
        return Err("File names with control characters cannot be sent".into());
    }
    let windows = folder.len() > 2
        && folder.as_bytes()[1] == b':'
        && matches!(folder.as_bytes()[2], b'\\' | b'/')
        && folder.as_bytes()[0].is_ascii_alphabetic();
    if !folder.starts_with('/') && !windows && !folder.starts_with(r"\\") {
        return Err("Enter an absolute guest folder such as /tmp".into());
    }
    if folder.split(['/', '\\']).any(|part| part == "..") {
        return Err("Guest folder must not contain '..' parent-directory traversal.".into());
    }
    let meta = std::fs::metadata(source).map_err(|e| format!("Cannot read {source} ({e})"))?;
    if !meta.is_file() {
        return Err("Choose a regular file to send".into());
    }
    // The same limit as the QEMU guest agent path, so a machine behaves alike on both hosts.
    if meta.len() > 64 << 20 {
        return Err("Files over 64 MiB cannot be sent".into());
    }
    Ok(meta.len())
}

impl Console {
    pub fn send(&self, cmd: Control) -> Result<(), String> {
        // The payload-carrying commands are checked here, not only in
        // their helpers, so this generic path is no way around them.
        match &cmd {
            Control::Paste(paste) => check_clipboard_text(paste.text())?,
            Control::SendFile { source, folder } => {
                check_send_file(source, folder)?;
            }
            _ => {}
        }
        let track_input = matches!(cmd, Control::Key(..) | Control::Pointer(..) | Control::Motion(..));
        self.tx
            .try_send(cmd)
            .map(|()| {
                if track_input && let Ok(mut slot) = self.frame.lock() {
                    slot.note_input(Instant::now());
                }
            })
            .map_err(|e| match e {
                std::sync::mpsc::TrySendError::Full(_) => "The console is busy; try again".to_owned(),
                std::sync::mpsc::TrySendError::Disconnected(_) => "The console is closed".to_owned(),
            })
    }
    /// Queue host text for the guest clipboard, as the Devices command does.
    /// The session drops it unless the machine allows host to guest sharing.
    /// Returns the number of characters queued.
    pub fn send_clipboard(&self, text: String) -> Result<usize, String> {
        self.queue_paste(Paste::manual(text))
    }
    /// Queue host text automatic sync offered in the console epoch `epoch`
    /// now holds. Moving the epoch, as hiding or reopening the console
    /// does, drops the send if the runner has not reached it yet.
    pub fn send_clipboard_automatic(&self, text: String, epoch: &Arc<AtomicU64>) -> Result<usize, String> {
        self.queue_paste(Paste::automatic(text, epoch))
    }
    fn queue_paste(&self, paste: Paste) -> Result<usize, String> {
        check_clipboard_text(paste.text())?;
        let count = paste.text().chars().count();
        self.send(Control::Paste(paste))?;
        Ok(count)
    }
    /// Queue one host file of up to 64 MiB for a console that copies files itself, which only
    /// Hyper-V's does. The guest path is new and ends with the file's own name. The outcome
    /// arrives as a message or an error notice.
    pub fn send_file(&self, source: &std::path::Path, guest_path: &str) -> Result<(), String> {
        let name = source.file_name().and_then(|name| name.to_str()).ok_or("Expected a Unicode file name")?;
        let folder = copy_folder(name, guest_path)?;
        let source = source.to_str().ok_or("Expected a Unicode file path")?;
        let source = send_file_source(source);
        check_send_file(&source, folder)?;
        self.send(Control::SendFile { source, folder: folder.to_owned() })
    }
    pub fn next_event(&self) -> Option<Notice> {
        self.events.try_recv().ok()
    }
    pub fn frame(&self) -> Option<Frame> {
        self.frame.lock().ok()?.take_full()
    }

    /// Take up to `limit` notices and the pending complete picture for one display redraw.
    /// A full notice batch may leave a monitor change queued, so defer the picture in that case.
    pub fn display_snapshot(&self, limit: usize) -> (Vec<Notice>, Option<Frame>) {
        // QEMU announces a monitor change under this lock before it can publish that monitor's
        // picture. Hold it across both reads so a redraw cannot take that picture ahead of the notice.
        let frame = self.frame.lock().ok();
        let notices: Vec<_> = std::iter::from_fn(|| self.next_event()).take(limit).collect();
        let picture = frame.filter(|_| notices.len() < limit).and_then(|mut slot| slot.take_full());
        (notices, picture)
    }

    /// Take up to `limit` notices and the next full or dirty-rect surface update for the desktop
    /// console. Enables partial dirty-rectangle uploads after the first complete frame is taken.
    pub fn display_update(&self, limit: usize) -> (Vec<Notice>, Option<SurfaceUpdate>) {
        let frame = self.frame.lock().ok();
        let notices: Vec<_> = std::iter::from_fn(|| self.next_event()).take(limit).collect();
        let picture = frame.filter(|_| notices.len() < limit).and_then(|mut slot| slot.take_update());
        (notices, picture)
    }

    /// Snapshot bounded frame-timing, copy-count, and input-to-display latency metrics.
    pub fn metrics(&self) -> DisplayMetrics {
        self.frame.lock().ok().map(|slot| slot.metrics()).unwrap_or_default()
    }
}

#[test]
fn a_monitor_notice_cannot_lag_behind_its_idle_picture() {
    let (tx, _) = std::sync::mpsc::sync_channel(1);
    let (events, rx) = std::sync::mpsc::channel();
    let frame = Arc::new(Mutex::new(FrameSlot::default()));
    let console = Console { tx, events: rx, frame: frame.clone() };
    events.send(Notice::Paused).unwrap();

    // The new monitor sends one full picture and then stays idle. QEMU
    // queues the switch under the same lock it uses to publish the picture.
    let pixels = vec![40, 180, 90, 255];
    {
        let mut slot = frame.lock().unwrap();
        events.send(Notice::Monitor(1)).unwrap();
        slot.publish_full(Frame { width: 1, height: 1, pixels: pixels.clone() });
    }

    // A redraw that has not reached the notice cannot take the picture.
    let (notices, first) = console.display_snapshot(1);
    assert!(matches!(notices.as_slice(), [Notice::Paused]));
    assert!(first.is_none(), "the first redraw took the new picture before its monitor notice");

    // The next redraw can clear the old texture and use the new picture.
    let (notices, next) = console.display_snapshot(2);
    assert!(matches!(notices.as_slice(), [Notice::Monitor(1)]));
    assert_eq!(next.unwrap().pixels, pixels);
    assert!(console.frame().is_none());
}

#[test]
fn dirty_rect_patching_coalescing_promotion_and_display_metrics() {
    use std::time::Duration;

    let r1 = DirtyRect { x: 2, y: 1, width: 2, height: 2 };
    let r2 = DirtyRect { x: 5, y: 3, width: 1, height: 1 };
    let u = r1.union(r2);
    assert_eq!(u, DirtyRect { x: 2, y: 1, width: 4, height: 3 });
    assert_eq!(u.area(), 12);
    assert!(u.fits_in(8, 8));
    assert!(!u.fits_in(5, 8));
    assert_eq!(DirtyRect { x: 0, y: 0, width: 0, height: 0 }.union(r1), r1);

    // Build an 8x8 frame and verify patch extraction + application preserves pixels exactly.
    let mut base = Frame { width: 8, height: 8, pixels: vec![10; 8 * 8 * 4] };
    let mut updated = base.clone();
    for y in 2..4 {
        for x in 3..5 {
            let o = (y * 8 + x) * 4;
            updated.pixels[o..o + 4].copy_from_slice(&[200, 100, 50, 255]);
        }
    }
    let small = DirtyRect { x: 3, y: 2, width: 2, height: 2 };
    let patch = updated.extract_patch(small).unwrap();
    assert_eq!(patch.pixels.len(), 2 * 2 * 4);
    assert!(base.apply_patch(&patch));
    assert_eq!(base.pixels, updated.pixels);
    // Out-of-bounds or dimension-mismatched patch is rejected cleanly.
    assert!(!Frame { width: 4, height: 4, pixels: vec![0; 64] }.apply_patch(&patch));

    // FrameSlot starts with Full, transitions to Partial after take_update, coalesces overlapping
    // partial patches, promotes >=50% area updates to Full, and tracks FPS + p95 latency.
    let t0 = Instant::now();
    let mut slot = FrameSlot::default();
    slot.publish_dirty_at(&base, small, t0);
    // Before consumer has taken a base frame, even a small dirty rect publishes Full.
    let first = slot.take_update().unwrap();
    assert!(matches!(first, SurfaceUpdate::Full(_)));
    assert_eq!(first.frame_size(), (8, 8));
    assert_eq!(first.pixel_bytes(), 256);

    // Queue an input edge, then publish two small dirty rects before the consumer polls -> coalesced Partial!
    slot.note_input(t0 + Duration::from_millis(10));
    slot.publish_dirty_at(&updated, DirtyRect { x: 0, y: 0, width: 2, height: 2 }, t0 + Duration::from_millis(25));
    slot.publish_dirty_at(&updated, DirtyRect { x: 2, y: 0, width: 2, height: 2 }, t0 + Duration::from_millis(50));
    let second = slot.take_update().unwrap();
    let SurfaceUpdate::Partial(coalesced) = second else { panic!("expected Partial") };
    assert_eq!(coalesced.rect, DirtyRect { x: 0, y: 0, width: 4, height: 2 });
    assert_eq!(coalesced.pixels.len(), 4 * 2 * 4);

    // A large dirty rect (>= 50% of 8x8 = 32 pixels) promotes back to Full.
    slot.publish_dirty_at(&updated, DirtyRect { x: 0, y: 0, width: 8, height: 4 }, t0 + Duration::from_millis(75));
    assert!(matches!(slot.take_update(), Some(SurfaceUpdate::Full(_))));

    // Clear resets base_size (monitor switch), forcing the next update to be Full.
    slot.clear();
    slot.publish_dirty_at(&updated, small, t0 + Duration::from_millis(100));
    assert!(matches!(slot.take_update(), Some(SurfaceUpdate::Full(_))));

    let metrics = slot.metrics();
    assert_eq!(metrics.full_frames, 3);
    assert_eq!(metrics.partial_frames, 2);
    assert_eq!(metrics.total_frames(), 5);
    assert_eq!(metrics.recent_fps_tenths, 400); // 4 intervals over 100 ms = 40.0 fps
    assert_eq!(metrics.p95_frame_interval_ms, Some(25));
    assert_eq!(metrics.p95_input_to_frame_ms, Some(15));
    let summary = metrics.summary();
    assert!(
        summary.contains("40.0 fps") && summary.contains("p95 frame 25 ms") && summary.contains("p95 input 15 ms"),
        "{summary}"
    );
}

/// The host path a copy carries, with a Windows verbatim prefix taken
/// off: the helper that receives the path does not take the prefix, and
/// a verbatim UNC path keeps its leading pair of separators, so
/// `\\?\UNC\server\share\file` becomes `\\server\share\file`
/// rather than the relative `UNC\server\share\file` a plain prefix
/// strip would leave. A verbatim drive path becomes the plain drive
/// path, and any other path is carried as it is.
fn send_file_source(source: &str) -> String {
    if let Some(rest) = source.strip_prefix(r"\\?\")
        && let Some(share) = rest.get(4..)
        && rest[..4].eq_ignore_ascii_case(r"UNC\")
    {
        return format!(r"\\{share}");
    }
    source.strip_prefix(r"\\?\").unwrap_or(source).to_owned()
}

/// The guest folder for a file called `name` sent to `guest_path`. Hyper-V takes a folder and
/// names the copy after the host file, and only a Linux guest's side of that was checked.
fn copy_folder<'a>(name: &str, guest_path: &'a str) -> Result<&'a str, String> {
    let Some((folder, last)) = guest_path.rsplit_once('/').filter(|_| guest_path.starts_with('/')) else {
        return Err("Enter an absolute guest path such as /tmp/file. Windows guest paths are not supported yet.".into());
    };
    if last != name {
        return Err(format!("Hyper-V keeps the file's name. End the guest path with /{name}"));
    }
    Ok(if folder.is_empty() { "/" } else { folder })
}

#[test]
fn a_verbatim_unc_source_keeps_its_leading_separators_and_a_drive_source_its_drive() {
    assert_eq!(send_file_source(r"\\?\UNC\server\share\file.txt"), r"\\server\share\file.txt");
    assert_eq!(send_file_source(r"\\?\unc\server\share\file.txt"), r"\\server\share\file.txt");
    assert_eq!(send_file_source(r"\\?\C:\Users\me\file.txt"), r"C:\Users\me\file.txt");
    assert_eq!(send_file_source(r"\\server\share\file.txt"), r"\\server\share\file.txt");
    assert_eq!(send_file_source("/home/me/file.txt"), "/home/me/file.txt");
    // A folder that merely starts with the letters is not a UNC path.
    assert_eq!(send_file_source(r"\\?\UNCLE\file.txt"), r"UNCLE\file.txt");
}

#[test]
fn a_hyperv_copy_goes_to_the_folder_of_a_guest_path_that_keeps_the_file_name() {
    assert_eq!(copy_folder("notes one.txt", "/tmp/notes one.txt"), Ok("/tmp"));
    assert_eq!(copy_folder("a", "/a"), Ok("/"));
    assert_eq!(copy_folder("a", "/srv/in/a"), Ok("/srv/in"));
    assert!(copy_folder("a", "/tmp/b").unwrap_err().contains("End the guest path with /a"));
    for refused in ["", "a", "tmp/a", r"C:\Temp\a", "/tmp/"] {
        assert!(copy_folder("a", refused).is_err(), "{refused}");
    }
}

#[test]
fn the_generic_send_refuses_what_the_clipboard_and_file_helpers_refuse() {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Control>(8);
    let (_notices, events) = std::sync::mpsc::channel();
    let console = Console { tx, events, frame: Default::default() };
    // Empty, oversized and NUL-holding text is refused on the generic
    // path exactly as send_clipboard refuses it, and queues nothing.
    for text in ["".to_owned(), "x".repeat(clipboard_text_limit() + 1), "a\0b".to_owned()] {
        assert!(console.send(Control::Paste(Paste::manual(text))).is_err());
    }
    assert!(rx.try_recv().is_err());
    console.send(Control::Paste(Paste::manual("text".into()))).unwrap();
    assert!(matches!(rx.try_recv(), Ok(Control::Paste(_))));
    // A directory, a missing file, a relative guest folder and control
    // characters are refused on the generic path as send_file refuses
    // them; a regular file into an absolute folder queues.
    let dir = std::env::temp_dir();
    let file = dir.join(format!("boxcraft-send-check-{}", std::process::id()));
    std::fs::write(&file, b"12345").unwrap();
    let source = file.to_str().unwrap().to_owned();
    for (source, folder) in [
        (dir.to_str().unwrap().to_owned(), "/tmp".to_owned()),
        ("/no/such/file".to_owned(), "/tmp".to_owned()),
        (source.clone(), "tmp".to_owned()),
        (source.clone(), "/tmp\t/evil".to_owned()),
    ] {
        assert!(console.send(Control::SendFile { source, folder }).is_err());
    }
    assert!(rx.try_recv().is_err());
    console.send(Control::SendFile { source, folder: "/tmp".into() }).unwrap();
    assert!(matches!(rx.try_recv(), Ok(Control::SendFile { .. })));
    let _ = std::fs::remove_file(&file);
    // The recipient-side check names the same refusals.
    assert!(check_clipboard_text("").is_err());
    assert!(check_send_file("/no/such/file", "/tmp").is_err());
    assert!(check_send_file("/no/such/file", "/tmp/../etc").unwrap_err().contains(".."));
    assert!(check_send_file("/no/such/file", r"C:\Users\..\Windows").unwrap_err().contains(".."));
}

#[cfg(qemu_host)]
#[path = "qemu.rs"]
pub(crate) mod qemu;

#[test]
fn each_queued_send_keeps_its_own_payload_and_a_refused_one_queues_none() {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Control>(2);
    let (_notices, events) = std::sync::mpsc::channel();
    let console = Console { tx, events, frame: Default::default() };
    let epoch = Arc::new(AtomicU64::new(0));
    // A manual send, then an automatic one before either is consumed: each
    // command carries its own text, so neither can take the other's.
    console.send_clipboard("manual".into()).unwrap();
    console.send_clipboard_automatic("automatic".into(), &epoch).unwrap();
    // The command queue is full, so this send is refused and queues nothing
    // for a later command to pick up by mistake.
    assert!(console.send_clipboard("refused".into()).is_err());
    let Control::Paste(manual) = rx.try_recv().unwrap() else { panic!("a paste") };
    let Control::Paste(automatic) = rx.try_recv().unwrap() else { panic!("a paste") };
    assert!(rx.try_recv().is_err());
    assert_eq!((manual.text(), automatic.text()), ("manual", "automatic"));
    // Hiding the console moves the epoch: the automatic send still queued
    // then is dropped by the runner, and the manual one is not.
    assert!(manual.still_wanted() && automatic.still_wanted());
    epoch.fetch_add(1, Ordering::SeqCst);
    assert!(manual.still_wanted() && !automatic.still_wanted());
}
