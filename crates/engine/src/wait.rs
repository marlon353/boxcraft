//! Wait for a guest display to change or to stop changing, so a client need not poll screenshots.
use super::{Frame, MachineId, Manager};
use serde::Serialize;
use std::time::{Duration, Instant};

/// What a caller waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayWait {
    /// The display differs from how it looked when the wait began.
    Change,
    /// The display has stayed the same for the quiet period.
    Settle,
}

impl DisplayWait {
    pub const NAMES: [&'static str; 2] = ["change", "settle"];
}

impl std::str::FromStr for DisplayWait {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "change" => Ok(Self::Change),
            "settle" => Ok(Self::Settle),
            _ => Err("Wait until change or settle".into()),
        }
    }
}

/// How a wait ended. `reached` is false when the time ran out first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DisplayWaited {
    pub reached: bool,
    /// Whether the display differed, at any point, from how it looked when the wait began.
    pub changed: bool,
    pub elapsed_ms: u64,
    pub width: usize,
    pub height: usize,
}

/// The longest a single wait may take, so a caller always gets an answer.
pub const MAX_DISPLAY_WAIT: Duration = Duration::from_secs(120);
/// The longest quiet period a settle may ask for.
pub const MAX_DISPLAY_QUIET: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(200);

/// The pixels that must differ before two frames count as different when the caller names no
/// number: a thousandth of the display, which a blinking text cursor stays under.
pub fn default_display_threshold(frame: &Frame) -> usize {
    (frame.width * frame.height / 1000).max(1)
}

/// Whether two frames differ in at least `threshold` pixels, by default a share of the display as it is
/// now, whose size a guest can change during the wait. Frames of different sizes always differ.
fn differs(a: &Frame, b: &Frame, threshold: Option<usize>) -> bool {
    if (a.width, a.height) != (b.width, b.height) || a.pixels.len() != b.pixels.len() {
        return true;
    }
    let threshold = threshold.unwrap_or_else(|| default_display_threshold(a));
    let mut count = 0;
    for (left, right) in a.pixels.as_chunks::<4>().0.iter().zip(b.pixels.as_chunks::<4>().0) {
        // The fourth byte is padding in some display formats.
        if left[..3] != right[..3] {
            count += 1;
            if count >= threshold.max(1) {
                return true;
            }
        }
    }
    false
}

/// The wait itself, over any source of frames and any clock.
fn watch(
    until: DisplayWait,
    timeout: Duration,
    quiet: Duration,
    threshold: Option<usize>,
    mut frame: impl FnMut() -> Result<Frame, String>,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> Result<DisplayWaited, String> {
    if timeout > MAX_DISPLAY_WAIT {
        return Err(format!("Wait for at most {} seconds at a time", MAX_DISPLAY_WAIT.as_secs()));
    }
    if until == DisplayWait::Settle && (quiet > MAX_DISPLAY_QUIET || quiet > timeout) {
        return Err(format!(
            "The quiet period is at most {} seconds and no longer than the timeout",
            MAX_DISPLAY_QUIET.as_secs()
        ));
    }
    let first = frame()?;
    let mut last = first.clone();
    let mut changed = false;
    let mut still_since = elapsed();
    loop {
        let now = elapsed();
        let reached = match until {
            DisplayWait::Change => changed,
            DisplayWait::Settle => now.saturating_sub(still_since) >= quiet,
        };
        if reached || now >= timeout {
            return Ok(DisplayWaited {
                reached,
                changed,
                elapsed_ms: u64::try_from(now.as_millis()).unwrap_or(u64::MAX),
                width: last.width,
                height: last.height,
            });
        }
        pause(POLL);
        let next = frame()?;
        if differs(&next, &first, threshold) {
            changed = true;
        }
        if differs(&next, &last, threshold) {
            still_since = elapsed();
            last = next;
        }
    }
}

impl Manager {
    /// Watch a running or paused guest's display through the same read-only view as `capture`, until it
    /// changes or settles or `timeout` passes. `threshold` is the number of pixels that must differ
    /// for two frames to count as different, by default [`default_display_threshold`]. A guest that
    /// stops during the wait ends it with the capture's own error.
    pub fn wait_display(
        &self,
        id: MachineId,
        until: DisplayWait,
        timeout: Duration,
        quiet: Duration,
        threshold: Option<usize>,
    ) -> Result<DisplayWaited, String> {
        let start = Instant::now();
        watch(until, timeout, quiet, threshold, || self.capture(id), || start.elapsed(), std::thread::sleep)
    }
}

#[cfg(test)]
mod tests {
    use super::{DisplayWait, Duration, Frame, MAX_DISPLAY_WAIT, differs, watch};
    use std::cell::Cell;

    fn frame(lit: usize) -> Frame {
        let mut pixels = vec![0; 100 * 100 * 4];
        for pixel in pixels.as_chunks_mut::<4>().0.iter_mut().take(lit) {
            pixel[1] = 255;
        }
        Frame { width: 100, height: 100, pixels }
    }

    /// Runs a wait over `frames`, the last one repeating, on a clock that only `pause` advances.
    fn run(until: DisplayWait, timeout: u64, quiet: u64, frames: &[usize]) -> super::DisplayWaited {
        let (clock, taken) = (Cell::new(Duration::ZERO), Cell::new(0));
        let next = || {
            let index = taken.get().min(frames.len() - 1);
            taken.set(taken.get() + 1);
            Ok(frame(frames[index]))
        };
        let (timeout, quiet) = (Duration::from_secs(timeout), Duration::from_secs(quiet));
        watch(until, timeout, quiet, None, next, || clock.get(), |step| clock.set(clock.get() + step)).unwrap()
    }

    #[test]
    fn a_wait_ends_on_a_change_or_on_stillness_and_says_when_time_ran_out() {
        // A new picture ends a wait for change before the timeout, and a still one runs it out.
        let changed = run(DisplayWait::Change, 10, 1, &[0, 0, 0, 5000]);
        assert!(changed.reached && changed.changed && changed.elapsed_ms < 10_000);
        let still = run(DisplayWait::Change, 10, 1, &[0]);
        assert!(!still.reached && !still.changed && still.elapsed_ms >= 10_000);
        // A settle outlasts the changes and reports that there were some.
        let busy = [0, 1000, 2000, 3000, 4000, 5000];
        let settled = run(DisplayWait::Settle, 60, 2, &busy);
        assert!(settled.reached && settled.changed);
        assert!(settled.elapsed_ms > run(DisplayWait::Settle, 60, 2, &[0]).elapsed_ms);
        assert!(!run(DisplayWait::Settle, 60, 2, &[0]).changed);
        // A display that never stops changing never settles.
        let restless: Vec<usize> = (0..2000).map(|step| step * 50 % 9000).collect();
        assert!(!run(DisplayWait::Settle, 20, 2, &restless).reached);
        // A blinking cursor is not a change: a few pixels stay under the default threshold.
        assert!(!run(DisplayWait::Change, 5, 1, &[0, 4, 0, 4, 0, 4]).changed);
        assert!(run(DisplayWait::Settle, 30, 2, &[0, 4, 0, 4, 0, 4, 0, 4]).reached);
    }

    #[test]
    fn the_default_threshold_follows_the_display_when_the_guest_changes_its_mode() {
        // A guest leaves a small boot screen for a larger one, where a cursor covers more pixels.
        let sized = |side: usize, lit: usize| {
            let mut pixels = vec![0; side * side * 4];
            pixels.as_chunks_mut::<4>().0.iter_mut().take(lit).for_each(|pixel| pixel[1] = 255);
            Frame { width: side, height: side, pixels }
        };
        let cursor = super::default_display_threshold(&sized(400, 0)) / 2;
        assert!(cursor >= super::default_display_threshold(&sized(100, 0)));
        let (clock, taken) = (Cell::new(Duration::ZERO), Cell::new(0));
        let blinking = || {
            let at = taken.replace(taken.get() + 1);
            Ok(if at == 0 { sized(100, 0) } else { sized(400, at % 2 * cursor) })
        };
        let (timeout, quiet) = (Duration::from_secs(20), Duration::from_secs(2));
        let pause = |step| clock.set(clock.get() + step);
        let waited = watch(DisplayWait::Settle, timeout, quiet, None, blinking, || clock.get(), pause).unwrap();
        assert!(waited.reached && waited.changed);
    }

    #[test]
    fn frames_differ_by_size_or_by_enough_pixels_and_limits_are_refused() {
        assert!(!differs(&frame(0), &frame(3), Some(4)));
        assert!(differs(&frame(0), &frame(4), Some(4)));
        assert!(differs(&frame(0), &frame(1), Some(0)));
        let wide = Frame { width: 200, height: 50, pixels: vec![0; 100 * 100 * 4] };
        assert!(differs(&frame(0), &wide, Some(usize::MAX)));
        let mut padded = frame(0);
        padded.pixels[3] = 255;
        assert!(!differs(&frame(0), &padded, Some(1)));
        let none = || -> Result<Frame, String> { Err("unreachable".into()) };
        let long = MAX_DISPLAY_WAIT + Duration::from_secs(1);
        assert!(watch(DisplayWait::Change, long, Duration::ZERO, None, none, || Duration::ZERO, |_| {}).is_err());
        let (short, quiet) = (Duration::from_secs(1), Duration::from_secs(2));
        assert!(watch(DisplayWait::Settle, short, quiet, None, none, || Duration::ZERO, |_| {}).is_err());
        // A guest that is not running ends the wait with the capture's reason.
        let stopped = || -> Result<Frame, String> { Err("Machine is not running".into()) };
        let refused = watch(DisplayWait::Settle, short, Duration::ZERO, None, stopped, || Duration::ZERO, |_| {});
        assert_eq!(refused.unwrap_err(), "Machine is not running");
    }
}
