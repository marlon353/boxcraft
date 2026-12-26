//! The sampler belongs to a single attached console. Discard its inbox when the view changes.
use super::*;
use boxcraft_engine::{Activity, DiskHistory, DiskRate, GuestInfo};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::mpsc,
    time::Instant,
};

const CPU_INTERVALS: usize = 10;
const MEMORY_SAMPLES: usize = 10;

pub(super) type Guest = Result<GuestInfo, String>;

enum Sample {
    Activity(Instant, Option<Activity>),
    // Sent after the activity, since a guest without the agent takes two seconds to not answer.
    Guest(Guest),
}

fn next_sample_in(last_started: Option<Instant>, now: Instant, interval: Duration) -> Duration {
    last_started.map_or(Duration::ZERO, |last| interval.saturating_sub(now.saturating_duration_since(last)))
}

#[derive(Default)]
pub(super) struct Meter {
    pending: Option<mpsc::Receiver<Sample>>,
    last_started: Option<Instant>,
    last: Option<Activity>,
    guest: Option<Guest>,
    cpu: CpuHistory,
    disk: DiskHistory,
    memory: MemoryHistory,
}

impl Meter {
    pub fn sample(&mut self, ctx: &Context, manager: &Manager, id: MachineId, interval: Duration) -> Option<&Activity> {
        self.receive();
        let now = Instant::now();
        if self.pending.is_none() && next_sample_in(self.last_started, now, interval).is_zero() {
            let path = manager.path().to_owned();
            let wake = ctx.clone();
            let (tx, rx) = mpsc::channel();
            self.pending = Some(rx);
            self.last_started = Some(now);
            std::thread::spawn(move || {
                let manager = Manager::open(Some(path)).ok();
                let result = manager.as_ref().and_then(|m| m.activity(id).ok());
                let running = result.as_ref().is_some_and(|sample| sample.state == "running");
                if tx.send(Sample::Activity(Instant::now(), result)).is_ok() {
                    wake.request_repaint();
                }
                // A paused guest cannot answer, and asking it would only queue requests.
                if let Some(manager) = manager.filter(|_| running)
                    && tx.send(Sample::Guest(manager.guest_info(id))).is_ok()
                {
                    wake.request_repaint();
                }
            });
        }
        let left = next_sample_in(self.last_started, now, interval);
        ctx.request_repaint_after(if left.is_zero() { interval } else { left });
        self.last.as_ref()
    }

    pub fn paused(&self) -> bool {
        self.last.as_ref().is_some_and(|sample| sample.state == "paused")
    }

    /// The guest agent's last answer, or why there was none. Absent until asked and while paused.
    pub fn guest(&self) -> Option<&Guest> {
        self.guest.as_ref()
    }

    pub fn cpu(&self) -> &VecDeque<u8> {
        &self.cpu.percent
    }

    pub fn disk(&self) -> &VecDeque<DiskRate> {
        self.disk.rates()
    }

    pub fn memory(&self) -> &VecDeque<u64> {
        &self.memory.available
    }

    fn receive(&mut self) {
        while let Some(rx) = &self.pending {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Ok(Sample::Activity(time, sample)) => {
                    let running = sample.as_ref().filter(|sample| sample.state == "running");
                    self.cpu.observe(running.and_then(|sample| CpuReading::from_activity(time, sample)));
                    self.disk.sample(time, running);
                    self.memory.observe(running);
                    if sample.as_ref().is_none_or(|sample| sample.state != "running") {
                        self.guest = None;
                    }
                    self.last = sample;
                }
                Ok(Sample::Guest(guest)) => self.guest = Some(guest),
            }
        }
    }
}

struct CpuReading {
    at: Instant,
    session: MachineId,
    ns: u64,
    cpus: usize,
}

impl CpuReading {
    fn from_activity(at: Instant, sample: &Activity) -> Option<Self> {
        (sample.state == "running").then_some(())?;
        Some(Self { at, session: sample.vcpu_session?, ns: sample.vcpu_time_ns?, cpus: sample.cpus })
    }
}

type ListBatch = Vec<(MachineId, Option<CpuReading>)>;

/// List samples never ask the guest agent, and one worker serves all visible running rows.
#[derive(Default)]
pub(super) struct ListCpu {
    pending: Option<mpsc::Receiver<ListBatch>>,
    last_started: Option<Instant>,
    history: HashMap<MachineId, CpuHistory>,
    wanted: HashSet<MachineId>,
}

impl ListCpu {
    pub fn clear(&mut self) {
        // Keep the worker slot until its sender is done, even across a rapid off/on toggle.
        self.history.clear();
        self.wanted.clear();
        self.last_started = None;
    }

    pub fn sample(&mut self, ctx: &Context, manager: &Manager, running: HashSet<MachineId>, interval: Duration) {
        self.history.retain(|id, _| running.contains(id));
        self.wanted.retain(|id| running.contains(id));
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(batch) => {
                    self.pending = None;
                    for (id, reading) in batch {
                        if self.wanted.contains(&id) {
                            self.history.entry(id).or_default().observe(reading);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if running.is_empty() {
            self.clear();
            return;
        }
        let now = Instant::now();
        if self.pending.is_none() && next_sample_in(self.last_started, now, interval).is_zero() {
            let path = manager.path().to_owned();
            let wake = ctx.clone();
            let (tx, rx) = mpsc::channel();
            self.pending = Some(rx);
            self.last_started = Some(now);
            self.wanted.clone_from(&running);
            std::thread::spawn(move || {
                let manager = Manager::open(Some(path)).ok();
                let batch = running
                    .into_iter()
                    .map(|id| {
                        let reading = manager
                            .as_ref()
                            .and_then(|manager| manager.activity(id).ok())
                            .and_then(|sample| CpuReading::from_activity(Instant::now(), &sample));
                        (id, reading)
                    })
                    .collect();
                let _ = tx.send(batch);
                wake.request_repaint();
            });
        }
        let left = next_sample_in(self.last_started, now, interval);
        ctx.request_repaint_after(if left.is_zero() { interval } else { left });
    }

    pub fn picture(&self, id: MachineId, name: &str) -> Option<craft_ui::display::Picture<'_>> {
        use craft_ui::{display::Picture, list::ThumbAspect, primitives::StrokeWidth};
        let samples = &self.history.get(&id)?.percent;
        if samples.len() < 2 {
            return None;
        }
        let values = samples.iter().map(|p| format!("{p}%")).collect::<Vec<_>>().join(", ");
        let label = format!("{name} CPU history, oldest first: {values}");
        Some(Picture::painter(label, ThumbAspect::new(2, 1), move |cx, rect| {
            let width = cx.stroke_width(StrokeWidth::Medium);
            let rect = rect.shrink(width);
            if rect.is_positive() {
                let points = samples
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        egui::pos2(
                            rect.left() + rect.width() * i as f32 / (samples.len() - 1) as f32,
                            rect.bottom() - rect.height() * f32::from(*p) / 100.,
                        )
                    })
                    .collect();
                cx.data_shapes([egui::Shape::line(points, egui::Stroke::new(width, cx.ink()))]);
            }
        }))
    }
}

#[derive(Default)]
struct CpuHistory {
    previous: Option<CpuReading>,
    percent: VecDeque<u8>,
}

impl CpuHistory {
    fn observe(&mut self, reading: Option<CpuReading>) {
        let fraction = self.previous.as_ref().zip(reading.as_ref()).and_then(|(old, new)| {
            if old.session != new.session || old.cpus != new.cpus || new.cpus == 0 {
                return None;
            }
            let available = new.at.checked_duration_since(old.at)?.as_nanos() as f64 * new.cpus as f64;
            (available > 0.).then_some(new.ns.checked_sub(old.ns)? as f64 / available)
        });
        self.previous = reading;
        if let Some(fraction) = fraction {
            if self.percent.len() >= CPU_INTERVALS {
                self.percent.pop_front();
            }
            self.percent.push_back((fraction * 100.).clamp(0., 100.).round() as u8);
        } else {
            self.percent.clear();
        }
    }
}

#[derive(Default)]
struct MemoryHistory {
    session: Option<MachineId>,
    available: VecDeque<u64>,
}

impl MemoryHistory {
    fn observe(&mut self, running: Option<&Activity>) {
        // The balloon is offered on QEMU disk guests. Use the same process identity as disk history,
        // rather than the VM's ID, which survives a restart.
        let reading = running.and_then(|sample| Some((sample.disk_session?, sample.guest_available_bytes?)));
        if self.session != reading.map(|(session, _)| session) || reading.is_none() {
            self.available.clear();
        }
        self.session = reading.map(|(session, _)| session);
        if let Some((_, available)) = reading {
            if self.available.len() == MEMORY_SAMPLES {
                self.available.pop_front();
            }
            self.available.push_back(available);
        }
    }
}

pub(super) fn bytes(value: u64) -> String {
    if value < 1024 {
        return format!("{value} B");
    }
    let mut amount = value as f64;
    for unit in ["KiB", "MiB", "GiB"] {
        amount /= 1024.;
        if amount < 1024. {
            return format!("{amount:.1} {unit}");
        }
    }
    format!("{:.1} TiB", amount / 1024.)
}

pub(super) fn show(
    ui: &mut Ui,
    sample: &Activity,
    cpu: &VecDeque<u8>,
    disk: &VecDeque<DiskRate>,
    memory: &VecDeque<u64>,
) {
    if let Some(current) = cpu.back() {
        section(ui, "Guest CPU activity");
        Text::new(format!("{current}% of virtual CPU capacity")).show(ui);
        if cpu.len() > 1 {
            cpu_graph(ui, cpu);
            let samples = cpu.iter().map(|value| format!("{value}%")).collect::<Vec<_>>().join(" · ");
            caption(ui, &format!("Recent samples, oldest first: {samples}"));
        }
    }
    section(ui, "Disk activity");
    Text::new(format!("{} read   ·   {} written", bytes(sample.read_bytes), bytes(sample.written_bytes))).show(ui);
    if !disk.is_empty() {
        let peak = disk.iter().map(|sample| sample.read.max(sample.write)).max().unwrap_or(0).max(1);
        if disk.len() > 1 {
            caption(ui, &format!("Shared scale: 0 to {}/s", bytes(peak)));
        }
        disk_series(ui, "Read", disk.iter().map(|sample| sample.read), peak);
        disk_series(ui, "Write", disk.iter().map(|sample| sample.write), peak);
    }
    if let Some(host) = host_memory(sample) {
        section(ui, "Host memory");
        Text::new(host).show(ui);
    }
    if let Some(guest) = guest_memory(sample) {
        section(ui, "Guest memory");
        Text::new(guest).show(ui);
        memory_series(ui, memory, sample.memory_bytes);
    }
}

fn memory_series(ui: &mut Ui, samples: &VecDeque<u64>, configured: u64) {
    if samples.len() < 2 {
        return;
    }
    let peak = samples.iter().copied().max().unwrap_or(0).max(configured).max(1);
    caption(ui, &format!("Available in guest, 0 to {}", bytes(peak)));
    graph(
        ui,
        samples.iter().map(|&available| available as f32 / peak as f32),
        samples.len(),
        &format!("Available guest memory history, from 0 to {}", bytes(peak)),
    );
    let values = samples.iter().map(|&available| bytes(available)).collect::<Vec<_>>().join(" · ");
    caption(ui, &format!("Available memory samples, oldest first: {values}"));
}

fn disk_series(ui: &mut Ui, direction: &str, samples: impl Iterator<Item = u64>, peak: u64) {
    let samples: Vec<_> = samples.collect();
    let Some(current) = samples.last() else { return };
    Text::new(format!("{direction}: {}/s", bytes(*current))).show(ui);
    if samples.len() > 1 {
        graph(
            ui,
            samples.iter().map(|&rate| rate as f32 / peak as f32),
            samples.len(),
            &format!("Disk {direction} history, from 0 to {}/s", bytes(peak)),
        );
        let values = samples.iter().map(|&rate| format!("{}/s", bytes(rate))).collect::<Vec<_>>().join(" · ");
        caption(ui, &format!("{direction} samples, oldest first: {values}"));
    }
}

/// Plot this overview's own vCPU samples. The adjacent text also gives every value and its order.
fn cpu_graph(ui: &mut Ui, samples: &VecDeque<u8>) {
    graph(ui, samples.iter().map(|&p| f32::from(p) / 100.), samples.len(), "CPU history from 0 to 100 percent");
}

// The caller names the scale and supplies matching text rather than encoding meaning in colour.
fn graph(ui: &mut Ui, samples: impl Iterator<Item = f32>, count: usize, label: &str) {
    let samples: Vec<f32> = samples.collect();
    let (height, inset, width, ink) = {
        let env = craft_ui::runtime::env::Env::of(ui);
        let t = &env.tokens;
        (
            t.space.gap.section + t.space.gap.stack,
            t.stroke.medium,
            t.stroke.thick,
            craft_ui::style::rgba_color(t.color.text.normal),
        )
    };
    let available = ui.available_width();
    if available <= 0. || height <= 0. {
        return;
    }
    let aspect = craft_ui::list::ThumbAspect::of_size(available, height);
    craft_ui::display::Picture::painter(label.to_owned(), aspect, move |painter, rect| {
        let rect = rect.shrink(inset);
        if !rect.is_positive() || count < 2 {
            return;
        }
        let points = samples
            .iter()
            .enumerate()
            .map(|(i, &fraction)| {
                let x = i as f32 / (count - 1) as f32;
                egui::pos2(rect.left() + rect.width() * x, rect.bottom() - rect.height() * fraction)
            })
            .collect();
        painter.painter.add(egui::Shape::line(points, egui::Stroke::new(width, ink)));
    })
    .extent(craft_ui::display::PictureSize::Fill)
    .show(ui);
}

/// Resident host memory of the QEMU process against configured RAM, kept separate from guest balloon stats.
fn host_memory(sample: &Activity) -> Option<String> {
    Some(format!(
        "{} resident on host   ·   {} MiB configured",
        bytes(sample.host_rss_bytes?),
        sample.memory_bytes >> 20
    ))
}

/// Configured against balloon-adjusted memory, for a session that has a balloon.
fn guest_memory(sample: &Activity) -> Option<String> {
    let mut line = format!("{} of {} MiB in the guest", sample.balloon_bytes? >> 20, sample.memory_bytes >> 20);
    if let Some(available) = sample.guest_available_bytes {
        line += &format!("   ·   {} MiB available inside", available >> 20);
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_history_limits_its_length_and_uses_elapsed_time_and_cpu_capacity() {
        let mut history = CpuHistory::default();
        let at = Instant::now();
        let session = MachineId::new_v4();
        for n in 0..=(CPU_INTERVALS + 4) as u64 {
            history.observe(Some(CpuReading {
                at: at + Duration::from_secs(n * 2),
                session,
                ns: n * 1_000_000_000,
                cpus: 2,
            }));
        }
        assert_eq!(history.percent.len(), CPU_INTERVALS);
        assert!(history.percent.iter().all(|&value| value == 25));
        history.observe(Some(CpuReading {
            at: at + Duration::from_secs(60),
            session: MachineId::new_v4(),
            ns: 0,
            cpus: 2,
        }));
        assert!(history.percent.is_empty());
        history.observe(None);
        assert!(history.previous.is_none());
    }

    #[test]
    fn clearing_list_cpu_ignores_a_batch_started_before_the_option_was_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(Some(dir.path().join("library.json"))).unwrap();
        let id = MachineId::new_v4();
        let (tx, rx) = mpsc::channel();
        let mut list = ListCpu { pending: Some(rx), wanted: HashSet::from([id]), ..Default::default() };
        list.clear();
        tx.send(vec![(id, Some(CpuReading { at: Instant::now(), session: id, ns: 42, cpus: 1 }))]).unwrap();
        list.last_started = Some(Instant::now());
        list.sample(&Context::default(), &manager, HashSet::from([id]), Duration::from_secs(3));
        assert!(!list.history.contains_key(&id));
    }

    #[test]
    fn byte_units_follow_binary_thresholds() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(1048576), "1.0 MiB");
        assert_eq!(bytes(1 << 30), "1.0 GiB");
        assert_eq!(bytes(1 << 40), "1.0 TiB");
    }

    #[test]
    fn host_and_guest_memory_lines_stay_separate() {
        let mut sample = Activity {
            state: "running".into(),
            cpus: 2,
            vcpu_time_ns: None,
            vcpu_session: None,
            disk_session: None,
            memory_bytes: 2 << 30,
            host_rss_bytes: None,
            balloon_bytes: None,
            guest_available_bytes: None,
            nat: true,
            optical_media: false,
            read_bytes: 0,
            written_bytes: 0,
            remote_display: None,
        };
        assert_eq!((host_memory(&sample), guest_memory(&sample)), (None, None));
        sample.host_rss_bytes = Some(512 << 20);
        assert_eq!(host_memory(&sample).as_deref(), Some("512.0 MiB resident on host   ·   2048 MiB configured"));
        assert_eq!(guest_memory(&sample), None);
        sample.balloon_bytes = Some(1 << 30);
        sample.guest_available_bytes = Some(700 << 20);
        assert_eq!(
            guest_memory(&sample).as_deref(),
            Some("1024 of 2048 MiB in the guest   ·   700 MiB available inside")
        );
    }

    #[test]
    fn a_slower_interval_delays_the_next_sample_without_restarting_history() {
        let last = Instant::now();
        let now = last + Duration::from_secs(3);
        let default = boxcraft_engine::ActivityInterval::ThreeSeconds.duration();
        let slower = boxcraft_engine::ActivityInterval::TenSeconds.duration();
        assert_eq!(next_sample_in(None, now, slower), Duration::ZERO);
        assert_eq!(next_sample_in(Some(last), now, default), Duration::ZERO);
        assert_eq!(next_sample_in(Some(last), now, slower), slower - default);
        assert_eq!(next_sample_in(Some(last), last + slower, slower), Duration::ZERO);
    }

    #[test]
    fn old_inbox_cannot_populate_reopened_details() {
        let (tx, rx) = mpsc::channel();
        let mut meter = Meter { pending: Some(rx), ..Default::default() };
        meter.receive();
        assert!(meter.pending.is_some());
        meter = Meter::default();
        assert!(tx.send(Sample::Activity(Instant::now(), None)).is_err());
        assert!(meter.last.is_none());
    }
}

#[cfg(test)]
#[test]
fn guest_memory_history_uses_only_available_readings_from_the_current_running_session() {
    let session = MachineId::new_v4();
    let mut sample = Activity {
        state: "running".into(),
        cpus: 2,
        vcpu_time_ns: None,
        vcpu_session: None,
        disk_session: Some(session),
        memory_bytes: 2 << 30,
        host_rss_bytes: Some(512 << 20),
        balloon_bytes: Some(1 << 30),
        guest_available_bytes: None,
        nat: true,
        optical_media: false,
        read_bytes: 0,
        written_bytes: 0,
        remote_display: None,
    };
    let (tx, rx) = mpsc::channel();
    let mut meter = Meter { pending: Some(rx), ..Default::default() };
    let mut deliver = |sample: &Activity| {
        tx.send(Sample::Activity(Instant::now(), Some(sample.clone()))).unwrap();
        meter.receive();
        meter.memory().iter().copied().collect::<Vec<_>>()
    };

    assert!(deliver(&sample).is_empty(), "host RSS and balloon target are not available guest RAM");
    for value in 0..(MEMORY_SAMPLES as u64 + 3) {
        sample.guest_available_bytes = Some(value << 20);
        assert_eq!(deliver(&sample).last(), Some(&(value << 20)));
    }
    assert_eq!(deliver(&sample).len(), MEMORY_SAMPLES);
    sample.guest_available_bytes = None;
    assert!(deliver(&sample).is_empty(), "do not connect samples across a missing reading");
    sample.guest_available_bytes = Some(0);
    assert_eq!(deliver(&sample), [0], "an actual zero reading is valid");
    sample.state = "paused".into();
    assert!(deliver(&sample).is_empty());
    sample.state = "running".into();
    assert_eq!(deliver(&sample), [0]);
    sample.disk_session = Some(MachineId::new_v4());
    sample.guest_available_bytes = Some(610 << 20);
    assert_eq!(deliver(&sample), [610 << 20]);
}
