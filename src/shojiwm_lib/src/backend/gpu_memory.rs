//! When GPU memory the compositor keeps between frames can go back.
//!
//! Effect caches and window copies are kept so an unchanged scene costs
//! nothing to draw again. Kept for windows and layers an output no longer
//! draws (another workspace, everything under a fullscreen window), they hold
//! video memory a fullscreen game needs, and NVIDIA refuses the swapchain's
//! buffers once it runs out.

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt,
    time::{Duration, Instant},
};

use smithay::backend::allocator::Fourcc;

/// How long a cache an output stopped drawing is kept, so a workspace flicked
/// away and back does not recompute it.
pub const IDLE_GRACE: Duration = Duration::from_secs(3);

/// How long an output scans a client buffer out directly before what it only
/// needs for compositing is freed.
pub const SCANOUT_HOLD: Duration = Duration::from_secs(1);

/// The most buffers smithay's swapchain holds (its `SLOT_CAP`, not exported).
pub const SWAPCHAIN_SLOTS: u64 = 4;

/// What a drawn cache belongs to, so it can be found again to free it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheOwner {
    /// A window's backdrop: its key in the decoration's `backdrop_cache`.
    WindowBackdrop {
        window_id: String,
        cache_key: String,
    },
    /// A layer's backdrop: its key in `layer_backdrop_cache`.
    LayerBackdrop { cache_key: String },
    /// A framebuffer backdrop's blur targets: its key in the decoration's
    /// `shader_cache`.
    EffectState {
        window_id: String,
        state_key: String,
    },
    /// A window's close-animation copy in `live_window_snapshots`.
    CloseSnapshot { window_id: String },
    /// A layer's framebuffer backdrop blur targets: its key in
    /// `layer_framebuffer_effect_states`. A layer that stays mapped with
    /// nothing to blur (a closed card's empty region) would keep them.
    LayerEffectState { state_key: String },
}

#[derive(Debug, Clone, Copy)]
struct OutputFrame {
    frame: u64,
    at: Instant,
}

#[derive(Debug)]
struct Use {
    owner: CacheOwner,
    output: String,
    frame: u64,
    at: Instant,
}

/// Which frame of which output last drew each cache, by cache key.
///
/// A cache is idle once its output has built a frame without it: an output
/// that builds no frames at all (nothing changed on it) keeps everything it
/// showed last.
#[derive(Debug, Default)]
pub struct DrawLedger {
    outputs: HashMap<String, OutputFrame>,
    uses: HashMap<String, Use>,
}

impl DrawLedger {
    /// `output` starts building a frame; what it draws is stamped with it.
    pub fn begin_frame(&mut self, output: &str, now: Instant) {
        match self.outputs.get_mut(output) {
            Some(frame) => {
                frame.frame += 1;
                frame.at = now;
            }
            None => {
                self.outputs
                    .insert(output.to_owned(), OutputFrame { frame: 1, at: now });
            }
        }
    }

    /// The cache `key` was drawn in `output`'s current frame.
    pub fn drawn(&mut self, key: &str, output: &str, owner: impl FnOnce() -> CacheOwner) {
        let Some(frame) = self.outputs.get(output).copied() else {
            return;
        };
        match self.uses.get_mut(key) {
            Some(entry) => {
                entry.frame = frame.frame;
                entry.at = frame.at;
                if entry.output != output {
                    output.clone_into(&mut entry.output);
                }
            }
            None => {
                self.uses.insert(
                    key.to_owned(),
                    Use {
                        owner: owner(),
                        output: output.to_owned(),
                        frame: frame.frame,
                        at: frame.at,
                    },
                );
            }
        }
    }

    /// Takes every cache its output has built a frame without, last drawn at
    /// least `grace` before `now`; with `only`, just that output's.
    pub fn take_idle(
        &mut self,
        now: Instant,
        grace: Duration,
        only: Option<&str>,
    ) -> Vec<(String, CacheOwner)> {
        let outputs = &self.outputs;
        let idle = self
            .uses
            .iter()
            .filter(|(_, entry)| {
                only.is_none_or(|output| entry.output == output)
                    && outputs
                        .get(&entry.output)
                        .is_none_or(|frame| frame.frame > entry.frame)
                    && now.saturating_duration_since(entry.at) >= grace
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        idle.into_iter()
            .filter_map(|key| {
                let entry = self.uses.remove(&key)?;
                Some((key, entry.owner))
            })
            .collect()
    }

    /// `output` was disconnected or retired: it builds no frame that could leave
    /// what it drew last out, so that goes idle now. Its frame count is kept, as
    /// an output connected again at once under the same name stamps on from it.
    pub fn forget_output(&mut self, output: &str) {
        for entry in self.uses.values_mut() {
            if entry.output == output {
                entry.frame = 0;
            }
        }
    }

    /// The caches last drawn on `output`.
    pub fn on_output<'a>(
        &'a self,
        output: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a CacheOwner)> + 'a {
        self.uses
            .iter()
            .filter(move |(_, entry)| entry.output == output)
            .map(|(key, entry)| (key.as_str(), &entry.owner))
    }
}

thread_local! {
    static LEDGER: RefCell<DrawLedger> = RefCell::new(DrawLedger::default());
}

pub fn begin_output_frame(output: &str) {
    LEDGER.with(|ledger| ledger.borrow_mut().begin_frame(output, Instant::now()));
}

pub fn note_drawn(key: &str, output: &str, owner: impl FnOnce() -> CacheOwner) {
    LEDGER.with(|ledger| ledger.borrow_mut().drawn(key, output, owner));
}

pub fn take_idle(now: Instant, grace: Duration, only: Option<&str>) -> Vec<(String, CacheOwner)> {
    LEDGER.with(|ledger| ledger.borrow_mut().take_idle(now, grace, only))
}

pub fn forget_output(output: &str) {
    LEDGER.with(|ledger| ledger.borrow_mut().forget_output(output));
}

pub fn with_ledger<R>(f: impl FnOnce(&DrawLedger) -> R) -> R {
    LEDGER.with(|ledger| f(&ledger.borrow()))
}

/// How long an output has scanned a client buffer out directly.
#[derive(Debug, Default)]
pub struct ScanoutHold {
    since: Option<Instant>,
    released: bool,
}

impl ScanoutHold {
    /// Records a frame; true once per unbroken run of direct scanout, when it
    /// has lasted [`SCANOUT_HOLD`]. A composited frame starts the count over,
    /// so a toast over a game frees nothing until the game has had the plane
    /// for that long again.
    pub fn frame(&mut self, primary_scanout: bool, now: Instant) -> bool {
        if !primary_scanout {
            *self = Self::default();
            return false;
        }
        let since = *self.since.get_or_insert(now);
        if self.released || now.saturating_duration_since(since) < SCANOUT_HOLD {
            return false;
        }
        self.released = true;
        true
    }
}

/// An output whose swapchain could not allocate a buffer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AllocationRetry {
    #[default]
    Clear,
    /// Caches are being freed for the retry that follows at once.
    Purging,
    /// The next frame retries.
    Retrying,
    /// Waiting for the backoff timer.
    BackingOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationFailure {
    /// The first failure: free what is not on screen, then retry at once.
    Purge,
    /// The retry failed too: arm the backoff timer.
    Backoff,
    /// A purge or the timer is already pending.
    Pending,
}

impl AllocationRetry {
    pub fn failed(&mut self) -> AllocationFailure {
        match self {
            Self::Clear => {
                *self = Self::Purging;
                AllocationFailure::Purge
            }
            Self::Retrying => {
                *self = Self::BackingOff;
                AllocationFailure::Backoff
            }
            Self::Purging | Self::BackingOff => AllocationFailure::Pending,
        }
    }

    pub fn purged(&mut self) {
        if *self == Self::Purging {
            *self = Self::Retrying;
        }
    }

    pub fn timer_fired(&mut self) {
        if *self == Self::BackingOff {
            *self = Self::Retrying;
        }
    }

    pub fn succeeded(&mut self) {
        *self = Self::Clear;
    }

    /// Every redraw would allocate again: commits and cursor moves would
    /// retry at their own rate instead of the timer's.
    pub fn blocks_redraw(self) -> bool {
        matches!(self, Self::Purging | Self::BackingOff)
    }
}

static CROSS_GPU_COPY_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A client buffer's copy for another GPU (`tty::foreign_buffer`) now holds `bytes`.
pub fn cross_gpu_copy_made(bytes: u64) {
    CROSS_GPU_COPY_BYTES.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
}

pub fn cross_gpu_copy_freed(bytes: u64) {
    CROSS_GPU_COPY_BYTES.fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
}

pub fn cross_gpu_copy_bytes() -> u64 {
    CROSS_GPU_COPY_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn bytes_per_pixel(format: Option<Fourcc>) -> u64 {
    match format {
        Some(
            Fourcc::Abgr16161616f
            | Fourcc::Argb16161616f
            | Fourcc::Xbgr16161616f
            | Fourcc::Xrgb16161616f,
        ) => 8,
        _ => 4,
    }
}

pub fn texture_bytes(width: i32, height: i32, format: Option<Fourcc>) -> u64 {
    u64::from(width.max(0).unsigned_abs())
        * u64::from(height.max(0).unsigned_abs())
        * bytes_per_pixel(format)
}

/// Estimated bytes one output holds, from sizes and formats.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OutputMemory {
    pub name: String,
    pub swapchain_buffers: u64,
    pub swapchain_bytes: u64,
    pub blur_entries: u64,
    pub blur_bytes: u64,
}

/// Estimated GPU memory the compositor holds. Close and scale copies belong
/// to windows and motion-blur copies to the GL context, so those are totals.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MemoryReport {
    pub outputs: Vec<OutputMemory>,
    pub snapshot_bytes: u64,
    pub motion_blur_bytes: u64,
    /// Client buffers copied for the GPU of the output they show on, both GPUs' sides.
    pub cross_gpu_copy_bytes: u64,
}

impl MemoryReport {
    pub fn total_bytes(&self) -> u64 {
        self.outputs
            .iter()
            .map(|output| output.swapchain_bytes + output.blur_bytes)
            .sum::<u64>()
            + self.snapshot_bytes
            + self.motion_blur_bytes
            + self.cross_gpu_copy_bytes
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

impl fmt::Display for MemoryReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for output in &self.outputs {
            write!(
                f,
                "{}: swapchain {}x {:.1} MiB, blur {} entries {:.1} MiB; ",
                output.name,
                output.swapchain_buffers,
                mib(output.swapchain_bytes),
                output.blur_entries,
                mib(output.blur_bytes),
            )?;
        }
        write!(
            f,
            "snapshots {:.1} MiB, motion blur {:.1} MiB, cross-GPU copies {:.1} MiB, total {:.1} MiB",
            mib(self.snapshot_bytes),
            mib(self.motion_blur_bytes),
            mib(self.cross_gpu_copy_bytes),
            mib(self.total_bytes()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str) -> CacheOwner {
        CacheOwner::WindowBackdrop {
            window_id: id.into(),
            cache_key: format!("blur@DP-1#{id}"),
        }
    }

    fn keys(taken: &[(String, CacheOwner)]) -> Vec<&str> {
        let mut keys = taken
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn a_cache_drawn_in_the_latest_frame_stays_however_old() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.drawn("a", "DP-1", || window("a"));
        // Nothing changed on the output for a minute: no frame was built.
        let later = start + Duration::from_secs(60);
        assert!(ledger.take_idle(later, IDLE_GRACE, None).is_empty());
    }

    #[test]
    fn a_cache_left_out_of_a_frame_goes_after_the_grace() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.drawn("a", "DP-1", || window("a"));
        ledger.drawn("b", "DP-1", || window("b"));
        ledger.begin_frame("DP-1", start + Duration::from_millis(16));
        ledger.drawn("b", "DP-1", || window("b"));

        let early = start + IDLE_GRACE - Duration::from_millis(1);
        assert!(ledger.take_idle(early, IDLE_GRACE, None).is_empty());
        let taken = ledger.take_idle(start + IDLE_GRACE, IDLE_GRACE, None);
        assert_eq!(keys(&taken), ["a"]);
        assert_eq!(taken[0].1, window("a"));
        // Taken once.
        assert!(
            ledger
                .take_idle(start + IDLE_GRACE * 2, IDLE_GRACE, None)
                .is_empty()
        );
    }

    #[test]
    fn a_disconnected_output_leaves_its_caches_idle_and_a_reconnect_draws_them_again() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        for _ in 0..5 {
            ledger.begin_frame("DP-1", start);
        }
        ledger.drawn("gone", "DP-1", || window("gone"));
        ledger.drawn("back", "DP-1", || window("back"));
        ledger.forget_output("DP-1");
        // Connected again at once: its next frame draws one of them.
        ledger.begin_frame("DP-1", start + Duration::from_millis(16));
        ledger.drawn("back", "DP-1", || window("back"));
        let taken = ledger.take_idle(start + IDLE_GRACE * 2, IDLE_GRACE, None);
        assert_eq!(keys(&taken), ["gone"]);
    }

    #[test]
    fn a_disconnected_output_that_never_comes_back_frees_what_it_drew() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("HDMI-A-1", start);
        ledger.drawn("a", "HDMI-A-1", || window("a"));
        assert!(ledger.take_idle(start + IDLE_GRACE, IDLE_GRACE, None).is_empty());
        ledger.forget_output("HDMI-A-1");
        assert_eq!(
            keys(&ledger.take_idle(start + IDLE_GRACE, IDLE_GRACE, None)),
            ["a"]
        );
    }

    #[test]
    fn a_workspace_flicked_back_inside_the_grace_keeps_its_caches() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.drawn("a", "DP-1", || window("a"));
        ledger.begin_frame("DP-1", start + Duration::from_millis(500));
        ledger.begin_frame("DP-1", start + Duration::from_secs(1));
        ledger.drawn("a", "DP-1", || window("a"));
        ledger.begin_frame("DP-1", start + Duration::from_secs(2));
        // Last drawn a second in, so its grace runs from there.
        let at = start + Duration::from_secs(1) + IDLE_GRACE - Duration::from_millis(1);
        assert!(ledger.take_idle(at, IDLE_GRACE, None).is_empty());
        let at = start + Duration::from_secs(1) + IDLE_GRACE;
        assert_eq!(keys(&ledger.take_idle(at, IDLE_GRACE, None)), ["a"]);
    }

    #[test]
    fn each_output_judges_its_own_caches() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.begin_frame("DP-2", start);
        ledger.drawn("on-1", "DP-1", || window("on-1"));
        ledger.drawn("on-2", "DP-2", || window("on-2"));
        // DP-2 keeps drawing frames; DP-1 is idle.
        for step in 1..10 {
            ledger.begin_frame("DP-2", start + Duration::from_millis(step * 4));
        }
        let taken = ledger.take_idle(start + IDLE_GRACE, IDLE_GRACE, None);
        assert_eq!(keys(&taken), ["on-2"]);
    }

    #[test]
    fn a_window_moved_to_another_output_follows_it() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.drawn("close", "DP-1", || CacheOwner::CloseSnapshot {
            window_id: "w".into(),
        });
        ledger.begin_frame("DP-2", start + Duration::from_millis(10));
        ledger.drawn("close", "DP-2", || unreachable!("already known"));
        ledger.begin_frame("DP-1", start + Duration::from_millis(20));
        let at = start + IDLE_GRACE * 2;
        assert!(ledger.take_idle(at, IDLE_GRACE, None).is_empty());
        assert_eq!(ledger.on_output("DP-2").count(), 1);
        assert_eq!(ledger.on_output("DP-1").count(), 0);
    }

    #[test]
    fn a_purge_of_one_output_ignores_the_grace_and_the_others() {
        let start = Instant::now();
        let mut ledger = DrawLedger::default();
        ledger.begin_frame("DP-1", start);
        ledger.begin_frame("DP-2", start);
        ledger.drawn("game", "DP-1", || window("game"));
        ledger.drawn("hidden", "DP-1", || window("hidden"));
        ledger.drawn("other", "DP-2", || window("other"));
        ledger.begin_frame("DP-1", start + Duration::from_millis(4));
        ledger.drawn("game", "DP-1", || window("game"));
        ledger.begin_frame("DP-2", start + Duration::from_millis(4));

        let now = start + Duration::from_millis(5);
        let taken = ledger.take_idle(now, Duration::ZERO, Some("DP-1"));
        assert_eq!(keys(&taken), ["hidden"]);
        let taken = ledger.take_idle(now, Duration::ZERO, None);
        assert_eq!(keys(&taken), ["other"]);
    }

    #[test]
    fn nothing_is_stamped_for_an_output_that_never_began_a_frame() {
        let mut ledger = DrawLedger::default();
        ledger.drawn("a", "DP-1", || window("a"));
        assert_eq!(ledger.on_output("DP-1").count(), 0);
    }

    #[test]
    fn scanout_frees_once_it_has_held_and_again_only_after_another_hold() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut hold = ScanoutHold::default();
        assert!(!hold.frame(true, start));
        assert!(!hold.frame(true, ms(999)));
        assert!(hold.frame(true, ms(1000)));
        assert!(!hold.frame(true, ms(1004)));
        assert!(!hold.frame(true, ms(5000)));
        // A toast composites for a few frames.
        assert!(!hold.frame(false, ms(5004)));
        assert!(!hold.frame(false, ms(5034)));
        assert!(!hold.frame(true, ms(5038)));
        assert!(!hold.frame(true, ms(6037)));
        assert!(hold.frame(true, ms(6038)));
    }

    #[test]
    fn a_short_break_in_scanout_frees_nothing() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut hold = ScanoutHold::default();
        assert!(!hold.frame(true, start));
        assert!(!hold.frame(true, ms(600)));
        assert!(!hold.frame(false, ms(630)));
        assert!(!hold.frame(true, ms(660)));
        assert!(!hold.frame(true, ms(1200)));
    }

    #[test]
    fn an_allocation_failure_purges_first_then_backs_off() {
        let mut retry = AllocationRetry::default();
        assert!(!retry.blocks_redraw());
        assert_eq!(retry.failed(), AllocationFailure::Purge);
        assert!(retry.blocks_redraw());
        assert_eq!(retry.failed(), AllocationFailure::Pending);
        retry.purged();
        assert!(!retry.blocks_redraw());
        assert_eq!(retry.failed(), AllocationFailure::Backoff);
        assert!(retry.blocks_redraw());
        assert_eq!(retry.failed(), AllocationFailure::Pending);
        retry.timer_fired();
        assert!(!retry.blocks_redraw());
        // Still failing: back off again without another purge.
        assert_eq!(retry.failed(), AllocationFailure::Backoff);
        retry.timer_fired();
        retry.succeeded();
        assert_eq!(retry, AllocationRetry::Clear);
        assert_eq!(retry.failed(), AllocationFailure::Purge);
    }

    #[test]
    fn a_stray_timer_or_purge_does_not_unblock_another_state() {
        let mut retry = AllocationRetry::Purging;
        retry.timer_fired();
        assert_eq!(retry, AllocationRetry::Purging);
        let mut retry = AllocationRetry::BackingOff;
        retry.purged();
        assert_eq!(retry, AllocationRetry::BackingOff);
    }

    #[test]
    fn the_report_adds_up() {
        let report = MemoryReport {
            outputs: vec![OutputMemory {
                name: "DP-1".into(),
                swapchain_buffers: 4,
                swapchain_bytes: texture_bytes(2560, 1440, Some(Fourcc::Xrgb8888)) * 4,
                blur_entries: 1,
                blur_bytes: texture_bytes(100, 100, Some(Fourcc::Abgr16161616f)),
            }],
            snapshot_bytes: 10,
            motion_blur_bytes: 20,
            cross_gpu_copy_bytes: 40,
        };
        assert_eq!(report.total_bytes(), 2560 * 1440 * 16 + 100 * 100 * 8 + 70);
        assert!(report.to_string().contains("DP-1: swapchain 4x 56.2 MiB"));
    }
}
