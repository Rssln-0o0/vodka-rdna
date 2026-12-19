//! Host pipelines are made by workers, from the start on: every pipeline
//! the list of an earlier run names ([`listed`], `super::created`) and
//! every one the title creates is queued at once. Startup workers continue
//! until the queue drains ([`startup_active`]), with the count
//! across the top of the picture ([`progress`]). Translating a shader and
//! the host driver's compile take from milliseconds to seconds each, and
//! the title draws with any of its 84,000 pipelines with no word before:
//! made at the first draw, each held the title's thread for its making
//! (one run: 1,050 first uses in 19 minutes of driving, 809 made by
//! title threads).
//!
//! A draw or dispatch whose pipeline is still not made (a first run has no
//! list, and the title creates its second batch 23 s before its world)
//! asks for it ahead of the queue and waits ([`ready`]).
//!
//! A graphics pipeline made before any draw asked for it is released as
//! soon as it is made ([`Pending::make`]): what its making leaves is its
//! cached blob on disk (`super::blobs`), compiled if the host had none or
//! refused the one it had, and the first draw with it makes it again from
//! that blob, in milliseconds, on the thread that asks ([`claim`]). Kept
//! alive, each of the 95,000 held its own cache of the driver's code and
//! its SPIR-V in the host's memory for the whole run (11.7 GB resident in
//! one run, the size of the blobs on disk), for the few thousand a
//! session draws with.
//!
//! A compute pipeline is kept from its making on, as the title holds its
//! own: it creates each of its few thousand before its world. They are the
//! slowest to make again from a blob, a thread that dispatches with one not
//! made makes it itself, and a dispatch dropped meanwhile loses what later
//! passes and frames read ([`Pending::lasting`]).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// Startup preload priority tiers for graphics pipelines kept resident in RAM.
const TIER_NONE: u8 = 0;
/// Previously drawn in an earlier session (`drawn-pipelines.txt`), bake, or cull.
const TIER_DRAWN: u8 = 1;
/// Depth-only shadow casters (`graphics_no_depth` with `NumRenderTargets == 0`).
const TIER_NO_DEPTH_SHADOW: u8 = 2;
/// Remaining non-depth-tested graphics pipelines (lighting, post-FX, UI, decals).
const TIER_NO_DEPTH_OTHER: u8 = 3;

/// `LARP_PRELOAD_NO_DEPTH` policy for keeping non-async graphics pipelines
/// resident in RAM during startup to eliminate mid-gameplay draw stalls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreloadNoDepthMode {
    /// Default on native Windows: preload previously drawn/bake/cull pipelines
    /// plus all `rts == 0` depth-only shadow-caster `graphics_no_depth` PSOs
    /// (~18k PSOs, ~15 s startup, ~600 MB RAM), stopping unseen preloads if
    /// RAM/commit headroom drops below the safety floor.
    Auto,
    /// Preload `drawn` + all `graphics_no_depth` (~73k PSOs, ~2 min startup)
    /// guarded by the 4 GiB RAM floor (`force` lowers floor to 1.5 GiB).
    All,
    /// Preload `drawn` + all `graphics_no_depth` down to an emergency 1.5 GiB floor.
    Force,
    /// Preload only previously drawn, bake, and cull pipelines (default on Wine).
    Drawn,
    /// Legacy behavior: only compute pipelines stay resident at startup.
    Off,
}

fn parse_preload_no_depth_mode(val: Option<&str>, on_wine: bool) -> PreloadNoDepthMode {
    let default = if on_wine {
        PreloadNoDepthMode::Drawn
    } else {
        PreloadNoDepthMode::Auto
    };
    let Some(raw) = val else {
        return default;
    };
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return default;
    }
    match s.as_str() {
        "auto" | "1" | "on" | "true" | "yes" | "shadows" | "shadow" | "rts0" => {
            PreloadNoDepthMode::Auto
        }
        "all" => PreloadNoDepthMode::All,
        "force" => PreloadNoDepthMode::Force,
        "drawn" | "used" => PreloadNoDepthMode::Drawn,
        "0" | "off" | "false" | "no" => PreloadNoDepthMode::Off,
        _ => {
            tracing::warn!(
                value = raw,
                "LARP_PRELOAD_NO_DEPTH: unrecognized value (expected auto, shadows, all, force, drawn, or off); using default"
            );
            default
        }
    }
}

fn preload_no_depth_mode() -> PreloadNoDepthMode {
    static MODE: OnceLock<PreloadNoDepthMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let env = std::env::var("LARP_PRELOAD_NO_DEPTH").ok();
        let mode = parse_preload_no_depth_mode(env.as_deref(), crate::host::on_wine());
        tracing::info!(?mode, "pipelines: graphics_no_depth startup preload mode");
        mode
    })
}

/// Minimum free physical RAM and Windows commit headroom required to keep
/// unseen `graphics_no_depth` PSOs resident in RAM (4 GiB in `Auto`, 1.5 GiB
/// in `All`; `drawn`/bake/cull use 2 GiB in `Auto`/`Shadows`/`Drawn`).
const PRELOAD_UNSEEN_FLOOR_BYTES: u64 = 4 << 30;
const PRELOAD_DRAWN_FLOOR_BYTES: u64 = 2 << 30;
const PRELOAD_ALL_FLOOR_BYTES: u64 = 1536 << 20;

fn preload_floor_for(mode: PreloadNoDepthMode, tier: u8) -> Option<u64> {
    match (mode, tier) {
        (PreloadNoDepthMode::Off, _) | (_, TIER_NONE) => None,
        (PreloadNoDepthMode::Drawn, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::Drawn, _) => None,
        (PreloadNoDepthMode::Auto, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::Auto, TIER_NO_DEPTH_SHADOW) => Some(PRELOAD_UNSEEN_FLOOR_BYTES),
        (PreloadNoDepthMode::Auto, _) => None,
        (PreloadNoDepthMode::All, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::All, TIER_NO_DEPTH_SHADOW | TIER_NO_DEPTH_OTHER) => {
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        }
        (PreloadNoDepthMode::Force, TIER_DRAWN | TIER_NO_DEPTH_SHADOW | TIER_NO_DEPTH_OTHER) => {
            Some(PRELOAD_ALL_FLOOR_BYTES)
        }
        _ => None,
    }
}

fn headroom_allows_preload(headroom: Option<(u64, u64)>, floor: u64) -> bool {
    match headroom {
        Some((commit, phys)) => commit >= floor && phys >= floor,
        None => true,
    }
}

/// The card's use, in tenths of its budget, past which no more pipelines
/// are kept at startup: the rest load on demand. Each kept host pipeline's
/// code lies in the card's memory in no pool (`crate::cardmem`'s summary),
/// and the RAM floors above never see it. `drawn-pipelines.txt` grows with
/// every session, so a warm start kept thousands more than the first
/// (`drawn_preloads` 12 on one start, 3,804 after a 2.5 h session) before
/// the world loaded. They took the room the world's copies are placed in
/// (`cardmem::may_place`, under four fifths), which went to the PC's
/// memory instead. With frame generation's context on top, an 8-12 GB card
/// was removed (0x887A0006) on the warm start only. Six tenths leaves the
/// copies a fifth of the budget under their own cap.
const PRELOAD_CARD_TENTHS: u64 = 6;

/// Whether the card's `(budget, used)` leaves room to keep another
/// preloaded pipeline ([`PRELOAD_CARD_TENTHS`]). With no figures, it does.
fn card_allows_preload(card: Option<(u64, u64)>) -> bool {
    match card {
        Some((budget, used)) => used <= budget / 10 * PRELOAD_CARD_TENTHS,
        None => true,
    }
}

// Tequila's optional broader retention, with the same physical and commit
// safeguards as normal preloading. Quad variants are substantially more
// expensive, so only the explicit "all" mode includes them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retention { Default, Base, All }

fn retention(raw: &str) -> Retention {
    match raw.trim().to_ascii_lowercase().as_str() {
        "base" => Retention::Base,
        "all" | "1" | "on" => Retention::All,
        _ => Retention::Default,
    }
}

fn extra_retention(variant: bool) -> bool {
    static MODE: OnceLock<Retention> = OnceLock::new();
    let mode = *MODE.get_or_init(|| retention(&std::env::var("LARP_KEEP_GRAPHICS_PIPELINES").unwrap_or_default()));
    if mode == Retention::Default || (variant && mode != Retention::All) {
        return false;
    }
    static EXHAUSTED: AtomicBool = AtomicBool::new(false);
    if EXHAUSTED.load(Ordering::Relaxed) { return false; }
    if !avail_memory_headroom().is_some_and(|(commit, physical)| commit.min(physical) >= PRELOAD_UNSEEN_FLOOR_BYTES) {
        if !EXHAUSTED.swap(true, Ordering::Relaxed) {
            tracing::info!("pipelines: stopped extra graphics retention at the 4 GiB memory floor");
        }
        return false;
    }
    true
}

static PRELOAD_RAM_CHECKS: AtomicU64 = AtomicU64::new(0);
static PRELOAD_UNSEEN_EXHAUSTED: AtomicBool = AtomicBool::new(false);
static PRELOAD_DRAWN_EXHAUSTED: AtomicBool = AtomicBool::new(false);
static PRELOAD_RAM_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// The card's memory, not RAM, stopped the preload ([`card_allows_preload`]).
static PRELOAD_CARD_STOPPED: AtomicBool = AtomicBool::new(false);

fn preload_allowed_for(tier: u8) -> bool {
    let mode = preload_no_depth_mode();
    let Some(floor) = preload_floor_for(mode, tier) else {
        return false;
    };
    let exhausted = if tier == TIER_DRAWN {
        &PRELOAD_DRAWN_EXHAUSTED
    } else {
        &PRELOAD_UNSEEN_EXHAUSTED
    };
    if exhausted.load(Ordering::Relaxed) {
        PRELOAD_RAM_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    const SAMPLE_STRIDE: u64 = 32;
    if PRELOAD_RAM_CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(SAMPLE_STRIDE) {
        let headroom = avail_memory_headroom();
        if !headroom_allows_preload(headroom, floor) {
            if !exhausted.swap(true, Ordering::Relaxed) {
                let (commit_mb, phys_mb) = headroom.map_or((0, 0), |(c, p)| (c >> 20, p >> 20));
                tracing::info!(
                    tier,
                    floor_mb = floor >> 20,
                    avail_commit_mb = commit_mb,
                    avail_phys_mb = phys_mb,
                    "pipelines: RAM headroom reached preload safety floor; remaining unseen graphics_no_depth PSOs will load on demand"
                );
            }
            PRELOAD_RAM_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let card = crate::cardmem::figures().map(|f| (f.budget, f.used));
        if !card_allows_preload(card) {
            PRELOAD_CARD_STOPPED.store(true, Ordering::Relaxed);
            if !exhausted.swap(true, Ordering::Relaxed) {
                let (budget_mb, used_mb) = card.map_or((0, 0), |(b, u)| (b >> 20, u >> 20));
                tracing::info!(
                    tier,
                    card_used_mb = used_mb,
                    card_budget_mb = budget_mb,
                    ceiling_mb = (budget_mb / 10) * PRELOAD_CARD_TENTHS,
                    "pipelines: card memory reached the preload ceiling; the remaining preloads load on demand"
                );
            }
            PRELOAD_RAM_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    true
}

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Startup preload tier ([`TIER_NONE`]..=[`TIER_NO_DEPTH_OTHER`]).
    preload_tier: AtomicU8,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state).
    key: String,
    /// The frame a draw or dispatch first asked for it in ([`first_ask`]).
    asked: AtomicU64,
    /// It was made with nothing asking for it and released
    /// ([`Pending::make`]): the title's creation of it queues it no more
    /// ([`queue`]), the first draw or dispatch with it does.
    warmed: AtomicBool,
    /// Draws and dispatches dropped while it was being made: how many, the
    /// first and the last frame ([`note_dropped`]).
    #[cfg(feature = "diagnostics")]
    dropped: Mutex<Option<(u64, u64, u64)>>,
    /// The quad mask variant of this one's pipeline ([`Pending::quad_of`]),
    /// made with its graphics state.
    base: Option<Arc<Pending>>,
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let key = key_of(shaders.iter().map(|s| (s.stage, s.hash.as_str())), graphics.as_deref());
        let is_compute = matches!(shaders.as_slice(), [only] if only.stage == "compute");
        let tier = if is_compute {
            TIER_NONE
        } else if shaders
            .iter()
            .any(|s| s.cull || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str()))
        {
            TIER_DRAWN
        } else if graphics
            .as_deref()
            .is_some_and(GraphicsState::is_depth_tested_geometry)
        {
            TIER_NONE
        } else if graphics
            .as_deref()
            .is_some_and(|g| g.targets.NumRenderTargets == 0)
        {
            TIER_NO_DEPTH_SHADOW
        } else {
            TIER_NO_DEPTH_OTHER
        };
        Pending {
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            preload_tier: AtomicU8::new(tier),
            made: OnceLock::new(),
            key,
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            base: None,
        }
    }

    /// What the quad mask variant of `base`'s host pipeline is made from
    /// (`super::quad_pipeline`): the same shaders and graphics state, and a key
    /// of its own.
    pub(crate) fn quad_of(base: &Arc<Pending>) -> Pending {
        Pending {
            shaders: base.shaders.clone(),
            graphics: None,
            queue_state: AtomicU8::new(NOT_QUEUED),
            preload_tier: AtomicU8::new(TIER_NONE),
            made: OnceLock::new(),
            key: quad_key(&base.key),
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            base: Some(base.clone()),
        }
    }

    fn preload_tier(&self) -> u8 {
        self.preload_tier.load(Ordering::Relaxed)
    }

    fn mark_preload_drawn(&self) {
        if !self.computes() {
            self.preload_tier.store(TIER_DRAWN, Ordering::Relaxed);
        }
    }

    fn should_preload_keep(&self) -> bool {
        if self.computes() {
            return false;
        }
        let tier = self.preload_tier();
        (tier != TIER_NONE && preload_allowed_for(tier))
            || (self.asked.load(Ordering::Relaxed) == u64::MAX && extra_retention(self.base.is_some()))
    }

    /// What identifies it across runs ([`key_of`]).
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// Makes the host pipeline, and keeps it if it is a compute pipeline,
    /// if a draw has asked for it or if it cannot be made (which is kept
    /// as the answer); a graphics pipeline nothing has asked for is
    /// released, its blob on disk, and stands as not queued again. That
    /// choice is made under the queue's lock, where a first ask queues it
    /// ([`start`]): an ask before the choice is seen by it, and one after
    /// finds the pipeline not queued.
    fn make(&self) {
        if self.made.get().is_some() {
            return;
        }
        let _traced = Traced::begin(&self.key, &self.shaders);
        let host = || match &self.base {
            _ if crashes_amd(&self.shaders) => {
                tracing::info!(pipeline = %self.key, "pipeline: left out, its shader crashes AMD's compiler (LARP_AMD_GLASS_PREPASS=1 makes it)");
                None
            }
            None => HostPipeline::new(&self.shaders, self.graphics.as_deref(), false),
            Some(base) => {
                let made = HostPipeline::new(&self.shaders, base.graphics.as_deref(), true);
                if let Some(p) = &made {
                    tracing::debug!(shaders = ?self.shaders, pixel_stage_added = p.quad_stage, "quad mask variant: made");
                    #[cfg(feature = "diagnostics")]
                    crate::draw::quad_variant_made(p.quad_stage);
                }
                made
            }
        };
        // A graphics pipeline nothing has asked for is made only for its
        // blob (released below), so not at all when its blob is there
        // already (`super::blobs::unless_on_disk` or `super::manifest`): at a
        // start after the first, the listed ones with a blob on disk are passed
        // over undescribed (no shader translation, no root signature).
        // Non-async (`graphics_no_depth`, bake, cull) and previously drawn
        // pipelines bypass warming (`keep_preload`) so their host PSOs are
        // loaded from disk blobs into RAM at startup, eliminating multi-second
        // mid-gameplay draw-thread stalls.
        let keep_preload = self.should_preload_keep();
        let warming = !self.computes() && !keep_preload && self.asked.load(Ordering::Relaxed) == u64::MAX;
        let expected = if warming { super::manifest::expected(&self.key) } else { None };
        let decision = super::manifest::warm_decision(
            super::manifest::mode(),
            warming,
            expected.is_some(),
            expected.as_deref().is_some_and(super::blobs::on_disk),
        );
        let skip = decision == super::manifest::Warm::Skip;
        let warmed = warm_or_make(
            skip,
            || {
                forget_described();
                let (made, passed) = super::blobs::unless_on_disk(warming, host);
                let name = super::blobs::take_last_name();
                let checked = match (decision, expected.as_deref()) {
                    (super::manifest::Warm::Verify, Some(expected)) => {
                        super::manifest::verified(&self.key, expected, name.as_deref())
                    }
                    _ => true,
                };
                if made.is_some() || passed {
                    super::manifest::note(&self.key, name, super::samplers::take_run_own());
                } else if !checked {
                    super::manifest::forget(&self.key);
                }
                (made, passed)
            },
            || self.release_if_unasked(),
            || {
                forget_described();
                let made = host();
                if made.is_some() {
                    let name = super::blobs::take_last_name();
                    super::manifest::note(&self.key, name, super::samplers::take_run_own());
                }
                made
            },
        );
        let (passed_over, skipped) = passed_over_counted(skip, warmed.is_none());
        if passed_over {
            super::blobs::PASSED_OVER.fetch_add(1, Ordering::Relaxed);
        }
        if skipped {
            super::manifest::SKIPPED.fetch_add(1, Ordering::Relaxed);
        }
        let Some(made) = warmed else {
            notify_done();
            return;
        };
        let compute = made.is_some() && self.computes();
        let keep = made.is_none() || compute || keep_preload || {
            let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
            if !asked {
                self.warmed.store(true, Ordering::Relaxed);
                self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
            }
            asked
        };
        if keep {
            let kept = if compute {
                &KEPT_COMPUTE
            } else if keep_preload && self.asked.load(Ordering::Relaxed) == u64::MAX {
                &KEPT_PRELOADED
            } else {
                &KEPT_FOR_DRAWS
            };
            kept.fetch_add(u64::from(made.is_some()), Ordering::Relaxed);
            let _ = self.made.set(made);
            // Full fence before reading `DONE_WAITERS` in `notify_done` so a waiter
            // that increments `DONE_WAITERS` before re-checking `self.made.get()`
            // can never miss a wakeup.
            std::sync::atomic::fence(Ordering::SeqCst);
        } else {
            RELEASED.fetch_add(1, Ordering::Relaxed);
            drop(made);
        }
        notify_done();
        #[cfg(feature = "diagnostics")]
        if let Some((count, first, last)) = self.dropped.lock().unwrap_or_else(|e| e.into_inner()).take() {
            tracing::debug!(
                count,
                first,
                last,
                shaders = %self.named(),
                "pipeline: made after draws or dispatches with it were dropped while it was being made"
            );
        }
    }

    /// Whether it is a compute pipeline.
    fn computes(&self) -> bool {
        matches!(self.shaders.as_slice(), [only] if only.stage == "compute")
    }

    /// Releases a passed-over warming pipeline if no draw asked for it
    /// meanwhile; returns `true` when released.
    fn release_if_unasked(&self) -> bool {
        let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
        if !asked {
            self.warmed.store(true, Ordering::Relaxed);
            self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
        }
        !asked
    }

    /// What the host driver compiles for it, one key per shader ([`Queue::pop`]):
    /// the shared container (never freed), and the low bit for a quad mask
    /// variant's pixel stage, which is a program of its own.
    fn stage_keys(&self) -> impl Iterator<Item = usize> + '_ {
        let quad = self.base.is_some();
        self.shaders
            .iter()
            .map(move |s| Arc::as_ptr(s) as usize | usize::from(quad && s.stage == "pixel"))
    }

    /// Whether what a draw or dispatch with it would have written can be
    /// lost for good when it is dropped ([`wait_lasting`]): a dispatch's
    /// results are read by later passes and frames, and the title's
    /// decoration bake draws its characters' skin once, while it loads.
    fn lasting(&self) -> bool {
        self.computes()
            || self.shaders.iter().any(|s| crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str()))
            // The title's shadows: a far cascade is drawn once and kept, so a skipped caster
            // stays missing (SousaTrashBin/larp 908203b, `LARP_SHADOW_WAIT`).
            || (self.shaders.iter().any(|s| s.shadow) && crate::cullfirst::shadow_wait())
    }

    /// Graphics state of this pipeline, following `base` for quad-mask
    /// variants whose state lives on the base pipeline.
    fn graphics_state(&self) -> Option<&GraphicsState> {
        self.graphics
            .as_deref()
            .or_else(|| self.base.as_deref().and_then(|b| b.graphics.as_deref()))
    }

    /// Whether this pipeline is a non-lasting depth-tested world geometry,
    /// depth-only/shadow, or quad-mask geometry pipeline that can compile
    /// asynchronously without stalling the frame.
    fn is_async_geometry(&self) -> bool {
        !self.lasting()
            && self
                .graphics_state()
                .is_some_and(GraphicsState::is_depth_tested_geometry)
    }

    /// Its shaders with the title's names for them, from their containers
    /// (diagnostics).
    #[cfg(feature = "diagnostics")]
    fn named(&self) -> String {
        let named: Vec<String> = self
            .shaders
            .iter()
            .map(|s| format!("{} {} {}", s.stage, s.hash, entry_name(&s.container).unwrap_or("?")))
            .collect();
        named.join(", ")
    }
}

/// What identifies a title pipeline across runs: its shaders, by stage and
/// container hash, and all its graphics state holds.
pub(crate) fn key_of<'a>(shaders: impl Iterator<Item = (&'a str, &'a str)>, graphics: Option<&GraphicsState>) -> String {
    let mut key = blake3::Hasher::new();
    for (stage, hash) in shaders {
        key.update(stage.as_bytes());
        key.update(hash.as_bytes());
    }
    key.update(graphics.map(GraphicsState::describe).unwrap_or_default().as_bytes());
    key.finalize().to_hex()[..32].to_owned()
}

/// The host pipeline [`Pending::make`] ends with for a pipeline, or `None`
/// if it was passed over for its blob and released ([`Pending::release_if_unasked`]).
fn warm_or_make<P>(
    skip: bool,
    describe: impl FnOnce() -> (Option<P>, bool),
    release: impl FnOnce() -> bool,
    make: impl FnOnce() -> Option<P>,
) -> Option<Option<P>> {
    let (made, passed) = if skip { (None, true) } else { describe() };
    if passed {
        if release() {
            return None;
        }
        return Some(make());
    }
    Some(made)
}

/// Which counters a pipeline [`warm_or_make`] passed over adds to:
/// `super::blobs::PASSED_OVER`, and `super::manifest::SKIPPED` when the warm
/// manifest passed it over (`skip`). Neither unless it was `released`.
fn passed_over_counted(skip: bool, released: bool) -> (bool, bool) {
    (released, released && skip)
}

/// Forgets what this thread's last description left for the warm manifest
/// before [`Pending::make`] describes a pipeline.
fn forget_described() {
    let _ = super::blobs::take_last_name();
    let _ = super::samplers::take_run_own();
}

/// The title's name of a shader (`PS_<name>_<hash>_Wrapped`), as its
/// container holds it (diagnostics).
#[cfg(feature = "diagnostics")]
fn entry_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let end = container.windows(END.len()).position(|w| w == END)? + END.len();
    let start = container[..end]
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |i| i + 1);
    std::str::from_utf8(&container[start..end]).ok()
}

/// A draw or dispatch with `p` was dropped while it was being made
/// (diagnostics): its first such drop is said at once, with the shaders'
/// names; how many there were, and in which frames, when it is made. (The
/// frame lines' counts of drops by reason cover one second in five.)
#[cfg(feature = "diagnostics")]
pub(crate) fn note_dropped(p: &Pending) {
    let frame = crate::frame::current();
    let mut dropped = p.dropped.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((count, _, last)) = dropped.as_mut() {
        *count += 1;
        *last = frame;
        return;
    }
    *dropped = Some((1, frame, frame));
    drop(dropped);
    tracing::debug!(
        frame,
        lasting = p.lasting(),
        shaders = %p.named(),
        "pipeline: a draw or dispatch dropped while it is being made (the first with this pipeline)"
    );
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// Graphics pipelines kept for the draws that asked for them, graphics
/// pipelines preloaded into RAM at startup (`graphics_no_depth` + previously
/// drawn), compute pipelines (all kept), and the graphics pipelines released
/// as soon as made because nothing had asked ([`Pending::make`]).
static KEPT_FOR_DRAWS: AtomicU64 = AtomicU64::new(0);
static KEPT_PRELOADED: AtomicU64 = AtomicU64::new(0);
static KEPT_COMPUTE: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
/// Active waiters sleeping on [`DONE`], updated with `SeqCst` so
/// [`notify_done`] skips locking [`DONE`] when 0 without losing a wakeup (`#4037`).
static DONE_WAITERS: AtomicUsize = AtomicUsize::new(0);

struct DoneWaiter;
impl DoneWaiter {
    fn enter() -> Self {
        DONE_WAITERS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for DoneWaiter {
    fn drop(&mut self) {
        DONE_WAITERS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn notify_done() {
    if DONE_WAITERS.load(Ordering::SeqCst) != 0 {
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Waiting allowed per title frame, over all threads.
const WAIT_BUDGET: Duration = Duration::from_millis(500);

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// Non-blocking peek: returns the host pipeline only if already compiled,
/// without queuing, waiting, or advancing drop/quad tracking.
pub(crate) fn peek(p: &Arc<Pending>) -> Option<&HostPipeline> {
    p.made.get().and_then(Option::as_ref)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if let Some(made) = p.made.get() {
        if p.asked.load(Ordering::Relaxed) == u64::MAX {
            let frame = crate::frame::current();
            if p.asked.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                if !p.computes() {
                    super::created::note_drawn(&p.key);
                }
                if let Some(base) = &p.base {
                    // The next start makes the variant with its pipeline ([`listed`]).
                    super::created::note_quad(&base.key);
                }
            }
        }
        return made.as_ref();
    }
    let frame = crate::frame::current();
    if p.asked.load(Ordering::Relaxed) == u64::MAX
        && p.asked.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        if !p.computes() {
            super::created::note_drawn(&p.key);
        }
        if let Some(base) = &p.base {
            // The next start makes the variant with its pipeline ([`listed`]).
            super::created::note_quad(&base.key);
        }
    }
    start(p, REQUESTED);
    if p.shaders.iter().any(|shader| shader.cull) {
        wait_for(p, frame);
    } else if waits_for_all() {
        // Non-lasting quad mask variants seamlessly fall back to their base
        // pipeline (`draw::State::quad_pipeline`) while workers finish building
        // them (#1640), eliminating multi-second title-thread stalls.
        let skip_quad = p.base.is_some() && !p.lasting() && !quad_variant_waits();
        if !skip_quad && (!p.is_async_geometry() || wait_all_graphics()) {
            wait_for(p, frame);
        }
    } else {
        wait(p, frame);
        if p.made.get().is_none() && p.lasting() && p.asked.load(Ordering::Relaxed) == frame {
            wait_lasting(p, frame);
        }
    }
    p.made.get()?.as_ref()
}

/// `LARP_WAIT_PIPELINES=1` forces synchronous waits even on depth-tested world
/// geometry and shadow PSOs (useful for deterministic benchmarks or debugging).
fn wait_all_graphics() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_WAIT_PIPELINES").is_some_and(|v| v == "1"))
}

/// `LARP_QUAD_VARIANT_WAIT=1` restores synchronous waiting on non-lasting quad
/// mask PSO variants (#1640). Off by default so draws fall back to the base PSO
/// while background workers compile unseen variants.
fn quad_variant_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("LARP_QUAD_VARIANT_WAIT").is_some_and(|v| v == "1");
        if on {
            tracing::info!("pipelines: draws wait for their quad mask variant being made (LARP_QUAD_VARIANT_WAIT)");
        }
        on
    })
}

/// Whether a draw or dispatch whose pipeline is being made waits for it,
/// however long that takes: nothing is dropped for a pipeline that is
/// being made. On where the title's watchdog can be fed
/// ([`feed_watchdog_at`]: this build of the title); otherwise the frame's
/// budget ([`wait`]) and the waits past it ([`wait_lasting`]).
///
/// Two cold runs dropped the first frames of work the title
/// sets up once and then carries from frame to frame (hair strands, the
/// sky's and the lights' caches), and stayed wrong minutes after every
/// pipeline was made (hair broken, the scene darker); a warm run,
/// same build, dropped almost nothing and was right. A warm run's late
/// pipeline is rare (18 first drops in all of it) and costs one load or
/// compile (a tenth of a second mostly; graphics ones are made on the
/// waiting thread), so it is waited for too.
fn waits_for_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = HEARTBEAT.load(Ordering::Relaxed) != 0;
        tracing::info!(
            on,
            "pipelines: draws and dispatches wait for every pipeline being made, however long (where the title's \
             watchdog is fed)"
        );
        on
    })
}

/// The title's watchdog heartbeat (0: not known for this build).
static HEARTBEAT: AtomicUsize = AtomicUsize::new(0);

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`).
pub(crate) fn feed_watchdog_at(at: usize) {
    HEARTBEAT.store(at, Ordering::Relaxed);
    feeder();
}

/// Whether the watchdog is fed for the whole run and not only while a title
/// thread waits for a pipeline: with GPU-based validation on
/// (`LARP_D3D12_GBV` with the debug layer; `crate::host`). Validation
/// patches every shader, a pipeline's first use then takes a third of a
/// second to a second with no title thread in [`wait_for`], and the
/// world's first frame outlasts the watchdog's 30 seconds (one run
/// was ended by the watchdog). A frame's time under validation
/// says nothing the watchdog should judge.
fn feeds_always() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_D3D12_DEBUG").is_some()
            && std::env::var_os("LARP_D3D12_GBV").is_some()
    })
}

/// Title threads waiting in [`wait_for`] now.
static IN_WAIT: AtomicU64 = AtomicU64::new(0);

/// A stretch of time in which title threads waited for pipelines
/// ([`wait_for`]), from the first wait to the last one's end with less
/// than a second between waits.
struct Episode {
    began: Instant,
    frame: u64,
    /// Library loads and compiles so far when it began, and those made by
    /// title threads ([`MADE_HERE`]).
    made: u64,
    here: u64,
    waits: u64,
    longest: Duration,
    /// When the last wait ended (`None` while one is under way).
    ended: Option<Instant>,
    /// When it was last said while under way ([`tell_episode`]).
    told: Option<Instant>,
}

static EPISODE: Mutex<Option<Episode>> = Mutex::new(None);

/// Library loads and compiles so far.
fn made_so_far() -> u64 {
    super::blobs::MADE.load(Ordering::Relaxed) + super::blobs::LOADED.load(Ordering::Relaxed)
}

/// Episodes under a second, and their milliseconds (said in the
/// "host pipelines: all made" line).
static SHORT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` until it is made: on this thread if no worker has taken
/// it, else until the worker is done. The watchdog is fed meanwhile
/// ([`feeder`]).
///
/// A compute pipeline is made here too, not put at the front of the queue
/// for a worker: in one cold run a thread that waited hid the title's next
/// dispatch, so one pipeline was made at a time (240 compute
/// pipelines, one or two in flight, 7 of the 8 workers idle). With every
/// pipeline queued at creation ([`created`]) the workers are all busy, and
/// a pipeline put at the front waited for one of them to come free; made
/// here, the title's next need is a compiler of its own beside the
/// workers. (The budgeted waits leave compute to the workers: a compile
/// can take many seconds, and those waits can end.)
fn wait_for(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait until made");
    feeder();
    if IN_WAIT.fetch_add(1, Ordering::Relaxed) == 0 {
        let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
        match episode.as_mut() {
            Some(e) => e.ended = None,
            None => {
                *episode = Some(Episode {
                    began: Instant::now(),
                    frame,
                    made: made_so_far(),
                    here: MADE_HERE.load(Ordering::Relaxed),
                    waits: 0,
                    longest: Duration::ZERO,
                    ended: None,
                    told: None,
                })
            }
        }
    }
    let started = Instant::now();
    let made_here_flag = claim(p);
    if made_here_flag {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineMake, frame);
        make_here(p);
    } else if p.made.get().is_none() {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineWait, frame);
        let _waiter = DoneWaiter::enter();
        let (lock, done) = &DONE;
        let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut said = Duration::from_secs(60);
        while p.made.get().is_none() {
            held = done.wait_timeout(held, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            if started.elapsed() >= said {
                said *= 2;
                tracing::warn!(
                    s = started.elapsed().as_secs(),
                    being_made = waiting(),
                    shaders = ?p.shaders,
                    "pipeline: a draw or dispatch is still waiting for it"
                );
            }
        }
    }
    let waited = started.elapsed();
    crate::host::note_hitch_us(crate::host::HITCH_PSO_WAIT, waited.as_micros() as u64);
    if waited >= Duration::from_millis(50) {
        let kind = if p.computes() {
            "compute"
        } else if p.lasting() {
            "bake"
        } else if p
            .graphics_state()
            .is_some_and(GraphicsState::is_depth_tested_geometry)
        {
            "graphics_depth"
        } else {
            "graphics_no_depth"
        };
        let rts = p
            .graphics_state()
            .map_or(0, |g| g.targets.NumRenderTargets);
        tracing::info!(
            ms = waited.as_millis() as u64,
            kind,
            rts,
            made_here = made_here_flag,
            frame,
            being_made = waiting(),
            shaders = ?p.shaders,
            "pipeline: stall on draw/dispatch"
        );
    }
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = episode.as_mut() {
        e.waits += 1;
        e.longest = e.longest.max(waited);
        if IN_WAIT.fetch_sub(1, Ordering::Relaxed) == 1 {
            e.ended = Some(Instant::now());
        }
    } else {
        IN_WAIT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Ends the episode if no wait is under way and the last ended a second
/// ago or more: said in a line if it took a second or more.
fn end_episode() {
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_ref() else { return };
    let Some(ended) = e.ended else { return };
    if IN_WAIT.load(Ordering::Relaxed) != 0 || ended.elapsed() < Duration::from_secs(1) {
        return;
    }
    let took = ended.duration_since(e.began);
    if took >= Duration::from_secs(1) {
        tracing::debug!(
            frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
            first_frame = e.frame,
            s = format_args!("{:.1}", took.as_secs_f64()),
            pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
            waits = e.waits,
            longest_s = format_args!("{:.1}", e.longest.as_secs_f64()),
            still_being_made = waiting(),
            "pipelines: title threads waited for pipelines being made"
        );
    } else {
        SHORT[0].fetch_add(1, Ordering::Relaxed);
        SHORT[1].fetch_add(took.as_millis() as u64, Ordering::Relaxed);
    }
    *episode = None;
}

/// Says an episode under way every 30 s (its end is said by
/// [`end_episode`]; in one run it never ended, and no single wait reached
/// the minute that [`wait_for`] warns at): how long so far, the pipelines
/// made meanwhile (by anyone: loaded or compiled), and who is making what.
fn tell_episode() {
    const EVERY: Duration = Duration::from_secs(30);
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_mut() else { return };
    if e.told.unwrap_or(e.began).elapsed() < EVERY {
        return;
    }
    e.told = Some(Instant::now());
    let workers = WORKERS.load(Ordering::Relaxed);
    let busy = BUSY.load(Ordering::Relaxed);
    tracing::debug!(
        s = e.began.elapsed().as_secs(),
        first_frame = e.frame,
        frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
        pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
        made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
        waits_ended = e.waits,
        title_threads_waiting = IN_WAIT.load(Ordering::Relaxed),
        title_threads_making = HERE_NOW.load(Ordering::Relaxed),
        workers_making = busy,
        workers_idle = workers.saturating_sub(busy),
        being_made = waiting(),
        "pipelines: title threads are waiting for pipelines being made (every 30 s while it lasts)"
    );
}

/// Starts, once, the thread that feeds the title's watchdog twice a second
/// while pipelines are queued or being made ([`WAITING`]) or a title thread
/// waits for one, or all the time ([`feeds_always`]) (its heartbeat changes,
/// as when the title advances: the watchdog ends the title after 30 seconds
/// without a change), and ends the wait episodes ([`end_episode`]).
///
/// While the queue is not empty, and not only while a title thread waits
/// in here: at its start the title maps its memory pool for some hundred
/// frames' worth of time without ending a frame, in no call of ours, and
/// that stretch grows with what the workers compile beside it (2.3 s with
/// every pipeline loaded from its blob in one run; with the blobs refused
/// and compiled anew, 88 s in another, and three more were ended by
/// the watchdog 30 s into it with no wait of ours under way).
fn feeder() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("larp-watchdog-feed".into()).spawn(|| {
            let mut fed = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let at = HEARTBEAT.load(Ordering::Relaxed);
                if at != 0
                    && (WAITING.load(Ordering::Relaxed) != 0
                        || IN_WAIT.load(Ordering::Relaxed) != 0
                        || AT_PHASES.load(Ordering::Relaxed)
                        || feeds_always())
                {
                    // SAFETY: the heartbeat of this build of the title
                    // (`larp_loader::watchdog_heartbeat`), an aligned
                    // 8-byte value in its mapped data; the title only
                    // stores times there and compares them.
                    unsafe { (*(at as *const AtomicU64)).fetch_add(1, Ordering::Relaxed) };
                    FEEDS.fetch_add(1, Ordering::Relaxed);
                    if !fed {
                        fed = true;
                        if feeds_always() {
                            tracing::info!("title's watchdog: fed for the whole run (GPU-based validation is on)");
                        } else {
                            tracing::info!("title's watchdog: fed while pipelines are being made");
                        }
                    }
                }
                end_episode();
                tell_episode();
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "title's watchdog: no thread to feed it");
        }
    });
}

/// Times the watchdog was fed ([`feeder`]).
static FEEDS: AtomicU64 = AtomicU64::new(0);

/// The waits past the frame's budget ([`wait_lasting`]) go only to work
/// the title asks for once (as first made they did not):
///
/// - Only in the frame a pipeline is first asked for. A program the title
///   runs every frame asks again in the next one and loses one frame's
///   output; one it runs once has no next frame. At world entry in one cold run
///   753 pipelines' lasting work and 562 others
///   were dropped in one frame; "made after drops" showed most of them
///   running every frame (CS_ComputeImposterTransform: 16,294 dispatches
///   dropped over 54 frames), and 15 of the 17 waits were lost, at
///   4 s a frame, until the 60 s the run had were gone.
/// - The pipeline waited for goes to the front of the queue: it waited
///   behind the 1,145 asked for before it, which a 4 s wait cannot outlast.
/// - In place of 60 s per run: waits bank a quarter of the time that
///   passes, up to this, so later once-work (a character baked as it
///   streams in) still finds some, and frames are held for no more than a
///   quarter of any long stretch.
const LASTING_BANK: Duration = Duration::from_secs(8);

/// Puts `p`, asked for and not taken by a worker yet, at the front of the queue.
fn bump(p: &Arc<Pending>) {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if p.queue_state.load(Ordering::Relaxed) == REQUESTED {
        // The entry further back is passed over once a worker has taken it.
        queue.requested.push_front(p.clone());
    }
}

/// A draw or dispatch keeps what it would write when its pipeline is still
/// being made:
///
/// - A graphics pipeline no worker has taken yet is made by the title's
///   thread that waits for it, within the frame's wait ([`wait`]), not
///   behind the queued ones. In one run the workers were
///   at the compute programs a change had made new (1,757 queued), and the
///   decoration bake's first draw (`PS_BakeDecorations`) waited
///   its 500 ms for one of them to come free and was dropped: its pipeline
///   was made 0.8 s after its first bind, the driver's part in 11 ms.
///   Graphics pipelines took a driver at most 2.1 s in those runs
///   (90% under 0.45 s); compute pipelines up to 14 s (90% under 2.6 s),
///   and are left to the workers.
/// - A draw or dispatch whose loss lasts ([`Pending::lasting`]) waits on
///   past the frame's wait ([`wait_lasting`]).
///
/// Takes `p` from the queue for the calling thread to make, if it is queued
/// and no worker has taken it ([`Queue::pop`] passes it over then); whether
/// it did.
fn claim(p: &Pending) -> bool {
    let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let state = p.queue_state.load(Ordering::Relaxed);
    if state != QUEUED && state != REQUESTED {
        return false;
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    true
}

/// Makes `p` on this thread ([`claim`]ed): counted as a worker counts it,
/// and the last one made says the queue ran out as a worker would (in one run
/// title threads made the last ones of world entry, and the "all
/// made" line after it never came).
fn make_here(p: &Pending) {
    HERE_NOW.fetch_add(1, Ordering::Relaxed);
    p.make();
    HERE_NOW.fetch_sub(1, Ordering::Relaxed);
    MADE_HERE.fetch_add(1, Ordering::Relaxed);
    finished();
}

/// Pipelines made by the title's threads that waited for them ([`claim`]).
static MADE_HERE: AtomicU64 = AtomicU64::new(0);
/// Title threads making a pipeline now ([`make_here`]), workers making one
/// now, and workers started ([`workers`]).
static HERE_NOW: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicU64 = AtomicU64::new(0);
static WORKERS: AtomicU64 = AtomicU64::new(0);

/// Pipelines being made now, by workers and by title threads.
pub(crate) fn making_now() -> u64 {
    BUSY.load(Ordering::Relaxed) + HERE_NOW.load(Ordering::Relaxed)
}

/// What all of a frame's waits past its budget may take ([`wait_lasting`]).
const LASTING_FRAME: Duration = Duration::from_secs(4);

/// Waits on for `p` after the frame's budget ([`wait`]) when what its draw
/// or dispatch writes would be lost for good: up to [`LASTING_FRAME`] for
/// all of a frame's such waits together, and what is banked
/// ([`LASTING_BANK`]), so no frame is held anywhere near the title's watchdog (about 30 s
/// without its main thread advancing, `larp-loader` `hooks`). A compute
/// pipeline is waited for, not made here: one can take a driver many
/// seconds, and a wait can end.
fn wait_lasting(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait past the frame's budget");
    /// The frame `frame_spent` is of; what was taken of it; what is
    /// banked ([`LASTING_BANK`]) and when that was last counted.
    struct Spent {
        frame: u64,
        frame_spent: Duration,
        bank: Option<(Duration, Instant)>,
    }
    static SPENT: Mutex<Spent> = Mutex::new(Spent {
        frame: u64::MAX,
        frame_spent: Duration::ZERO,
        bank: None,
    });
    let left = {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame != frame {
            (spent.frame, spent.frame_spent) = (frame, Duration::ZERO);
        }
        let now = Instant::now();
        let (banked, at) = spent.bank.unwrap_or((LASTING_BANK, now));
        let room = (banked + now.duration_since(at) / 4).min(LASTING_BANK);
        spent.bank = Some((room, now));
        let left = LASTING_FRAME.saturating_sub(spent.frame_spent).min(room);
        spent.frame_spent += left;
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = banked.saturating_sub(left);
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    if !p.computes() && claim(p) {
        make_here(p);
    } else {
        bump(p);
        until_made(p, left);
    }
    let waited = started.elapsed().min(left);
    {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame == frame {
            spent.frame_spent = spent.frame_spent.saturating_sub(left - waited);
        }
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = (*banked + (left - waited)).min(LASTING_BANK);
        }
    }
    let kept = p.made.get().is_some();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::debug!(
            frame,
            ms = waited.as_millis() as u64,
            kept,
            "pipeline: a draw or dispatch whose loss would last waited for it past the frame's budget (the first)"
        );
    });
    KEPT[usize::from(!kept)].fetch_add(1, Ordering::Relaxed);
    KEPT_MS.fetch_add(waited.as_millis() as u64, Ordering::Relaxed);
}

/// Waits past the frames' budgets ([`wait_lasting`]) that ended with the
/// pipeline made, and those that did not; and their milliseconds.
static KEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static KEPT_MS: AtomicU64 = AtomicU64::new(0);

/// Waits until `p` is made or `left` has passed.
fn until_made(p: &Pending, left: Duration) {
    if p.made.get().is_some() {
        return;
    }
    let started = Instant::now();
    let _waiter = DoneWaiter::enter();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The key of the quad mask variant of the pipeline with `key`.
fn quad_key(key: &str) -> String {
    blake3::hash(format!("{key} quad mask").as_bytes()).to_hex()[..32].to_owned()
}

/// Title pipelines by key: the title's creation of one the list named
/// gets the one queued or made already, and so does a second creation of
/// the same.
static SHARED: Mutex<Option<HashMap<String, Arc<Pending>>>> = Mutex::new(None);

/// The one pipeline with `p`'s key.
pub(crate) fn shared(p: Pending) -> Arc<Pending> {
    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    shared.get_or_insert_with(HashMap::new).entry(p.key.clone()).or_insert_with(|| Arc::new(p)).clone()
}

/// Hands `p` to the workers unless it is queued or made, or one of its
/// shaders is skipped (`LARP_SKIP_PIPELINES`).
fn queue(p: &Arc<Pending>) {
    // One made and released already has its blob: its first draw makes it.
    if p.warmed.load(Ordering::Relaxed) {
        return;
    }
    if super::skipped_shader(&p.shaders).is_none() && !p.shaders.is_empty() {
        start(p, QUEUED);
    }
}

/// Lazy mode skips replay of the full creation list. Still prepare the
/// pipelines a cutscene cannot afford to wait on during its first shots.
fn lazy_pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_LAZY_PIPELINES")
            .is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true"))
    })
}

/// Share one snapshot with the list reader. A title creation can win the
/// race with listed() and put a pipeline on the workers' queue first.
/// Mark it *before* either path can warm and discard a previously used PSO.
fn prior_draws() -> &'static HashSet<String> {
    static DRAWN: OnceLock<HashSet<String>> = OnceLock::new();
    DRAWN.get_or_init(super::created::drawn)
}

fn preload_on_creation(lazy: bool, compute: bool, tier: u8) -> bool {
    !lazy || compute || tier == TIER_DRAWN
}

/// Compute dispatches are synchronous. Deferring them to their first
/// dispatch can cost seconds of the opening sequence while its clock runs.
/// In lazy mode use the title's own two creation batches, with the usual
/// input hold and render-phase fence, without replaying every permutation.
pub(crate) fn created(p: Pending) -> Arc<Pending> {
    static START: std::sync::Once = std::sync::Once::new();
    let lazy = lazy_pipelines();
    START.call_once(|| {
        if lazy {
            set_worker_phase(&HOLD, true);
            LISTED_QUEUED.store(true, Ordering::Relaxed);
            tracing::info!(drawn = prior_draws().len(), "pipelines: selective startup for lazy compilation");
            progress();
        } else {
            listed();
        }
    });
    CREATED[usize::from(p.computes())].fetch_add(1, Ordering::Relaxed);
    let p = shared(p);
    if !p.computes() && prior_draws().contains(p.key()) {
        p.mark_preload_drawn();
    }
    if preload_on_creation(lazy, p.computes(), p.preload_tier()) {
        queue(&p);
    }
    if lazy && !p.computes() {
        static QUADS: OnceLock<HashSet<String>> = OnceLock::new();
        if QUADS.get_or_init(super::created::quads).contains(p.key()) {
            let q = shared(Pending::quad_of(&p));
            q.mark_preload_drawn();
            queue(&q);
        }
    }
    p
}

/// Queues every pipeline the list of earlier runs names
/// (`super::created`), on a thread of its own, and starts the progress
/// ([`progress`]). The title creates its first pipelines in its first
/// seconds, before its menu; from then the workers have the whole set, the
/// second batch included, which the title itself creates only when its
/// world loads.
///
/// With each listed pipeline the quad mask variant ([`Pending::quad_of`])
/// if it draws to a target set a variant was drawn with. The title sets a
/// quad sample mask for the fading draws of its G-buffer draw lists, LOD
/// cross-fades and entity alpha, and one title pipeline serves its masked
/// and unmasked draws:
/// which pipelines fade is said only at the draw, but a creation
/// says what it draws to. In one run 382 of the 451 pipelines with a
/// variant drew to the two six-target sets, which 6,924 of the listed
/// creations do.
fn listed() {
    set_worker_phase(&HOLD, true);
    let spawned = std::thread::Builder::new().name("larp-pipelines-listed".into()).spawn(|| {
        let began = Instant::now();
        // Before any listed pipeline is queued: those it names with a blob on
        // disk are passed over undescribed (`Pending::make`).
        super::manifest::load();
        let list = super::created::list();
        let containers = super::created::containers();
        let with_variant = super::created::quads();
        let drawn_keys = prior_draws();
        let target_sets: HashSet<String> = list
            .iter()
            .filter(|listed| with_variant.contains(&listed.key()))
            .filter_map(|listed| Some(listed.graphics()?.target_set()))
            .collect();
        let [mut queued, mut variants, mut without_shader, mut drawn_marked] = [0u64; 4];
        for listed in &list {
            let shaders: Option<Vec<Arc<Shader>>> = listed
                .shaders
                .iter()
                .map(|(stage, hash)| containers.get(hash).map(|container| super::shader(stage, container)))
                .collect();
            let Some(shaders) = shaders else {
                without_shader += 1;
                continue;
            };
            let graphics = listed.graphics();
            let variant = graphics.as_ref().is_some_and(|g| target_sets.contains(&g.target_set()));
            let p = shared(Pending::new(shaders, graphics));
            if drawn_keys.contains(p.key()) {
                p.mark_preload_drawn();
                drawn_marked += 1;
            }
            queue(&p);
            queued += 1;
            if variant {
                let q = shared(Pending::quad_of(&p));
                if drawn_keys.contains(q.key()) {
                    q.mark_preload_drawn();
                    drawn_marked += 1;
                }
                queue(&q);
                variants += 1;
            }
        }
        tracing::info!(
            listed = list.len(),
            queued,
            quad_mask_variants = variants,
            drawn_preloads = drawn_marked,
            their_target_sets = target_sets.len(),
            without_a_stored_shader = without_shader,
            ms = began.elapsed().as_millis() as u64,
            "pipelines: those of the title's creations in earlier runs are queued"
        );
        LISTED_QUEUED.store(true, Ordering::Relaxed);
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread to queue the listed ones");
        LISTED_QUEUED.store(true, Ordering::Relaxed);
    }
    progress();
}

/// Whether [`listed`] has queued all it had.
static LISTED_QUEUED: AtomicBool = AtomicBool::new(false);

/// Initial compilation stays in burst mode through the first uninterrupted
/// empty interval, including when the player has already pressed Start.
static HOLD: AtomicBool = AtomicBool::new(false);

pub(super) fn startup_active() -> bool {
    HOLD.load(Ordering::Relaxed)
}

const HOLD_EMPTY: Duration = Duration::from_secs(3);

/// Whether the title stands in [`wait_until_all_made`] (its watchdog is
/// fed meanwhile, [`feeder`]).
static AT_PHASES: AtomicBool = AtomicBool::new(false);

/// Returns when no pipeline is queued or being made: called on the
/// title's thread where the title itself waits for all its pipeline jobs,
/// at the end of the routine that builds its render phases
/// (`frame_render_phases_create`).
/// That routine's constructors create the
/// title's second batch, some 23,500 pipelines, after the start is
/// pressed, and then wait with no limit for the console's compiles; here
/// a creation returns at once, so that wait is over at once and the world
/// started 23 s later with the batch still being made. In a run whose
/// list named the batch ([`listed`]) the queue is empty by then, and this
/// returns at once; in a first run the title stands on its loading screen
/// until the batch is made, the count at the top ([`progress`]).
pub fn wait_until_all_made() {
    let began = Instant::now();
    let waiting = WAITING.load(Ordering::Relaxed);
    feeder();
    set_worker_phase(&AT_PHASES, true);
    sync_driver_compiler_priority(true);
    while WAITING.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    set_worker_phase(&AT_PHASES, false);
    sync_driver_compiler_priority(false);
    super::shed_dxil();
    tracing::info!(
        queued_at_its_start = waiting,
        ms = began.elapsed().as_millis() as u64,
        "pipelines: the title's render phases are built, it was held until every queued pipeline was made"
    );
}

/// Pipelines made of those ever queued (by workers and by title threads).
static FINISHED: AtomicU64 = AtomicU64::new(0);

/// One left the queue made.
fn finished() {
    FINISHED.fetch_add(1, Ordering::Relaxed);
    if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
        say_drained();
    }
}

/// `LARP_HIDE_PIPELINE_BANNER`: hides the top-of-screen "Compiling pipelines"
/// progress banner while keeping startup holding and background compilation intact.
fn hide_pipeline_banner() -> bool {
    static HIDE: OnceLock<bool> = OnceLock::new();
    *HIDE.get_or_init(|| {
        std::env::var("LARP_HIDE_PIPELINE_BANNER").ok().is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
        })
    })
}

/// Starts the thread that shows the queue's progress across the top of
/// the picture while pipelines are being made, a bar and "made / of" for
/// the batch since the queue was last empty (while the title is held, and
/// later for a batch of [`SHOWN_FROM`] or more), and that ends the hold.
fn progress() {
    /// A batch smaller than this after the hold is not shown: a handful
    /// made in play would flash the bar.
    const SHOWN_FROM: u64 = 10;
    let banner = std::env::var("LARP_PIPELINE_BANNER").unwrap_or_default().trim().to_ascii_lowercase();
    let hide_banner = hide_pipeline_banner() || matches!(banner.as_str(), "off" | "0");
    let startup_only = banner == "startup";
    let spawned = std::thread::Builder::new().name("larp-pipelines-progress".into()).spawn(move || {
        // What was finished when the batch began, and since when the queue is empty.
        let mut batch_from = FINISHED.load(Ordering::Relaxed);
        let mut empty_since: Option<Instant> = None;
        let mut shown: Option<(u64, u64)> = None;
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let waiting = WAITING.load(Ordering::Relaxed);
            let made = FINISHED.load(Ordering::Relaxed).saturating_sub(batch_from);
            let of = made + waiting;
            let hold = HOLD.load(Ordering::Relaxed);
            if waiting == 0 {
                let since = *empty_since.get_or_insert_with(Instant::now);
                if hold && LISTED_QUEUED.load(Ordering::Relaxed) && since.elapsed() >= HOLD_EMPTY {
                    set_worker_phase(&HOLD, false);
                    sync_driver_compiler_priority(false);
                    tracing::info!(
                        made,
                        skipped_with_blob = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
                        manifest_skipped = super::manifest::SKIPPED.load(Ordering::Relaxed),
                        kept_compute = KEPT_COMPUTE.load(Ordering::Relaxed),
                        kept_preloaded = KEPT_PRELOADED.load(Ordering::Relaxed),
                        preload_ram_skipped = PRELOAD_RAM_SKIPPED.load(Ordering::Relaxed),
                        preload_card_stopped = PRELOAD_CARD_STOPPED.load(Ordering::Relaxed),
                        "pipelines: every queued one is made, the title gets its input"
                    );
                    super::shed_dxil();
                }
                if !HOLD.load(Ordering::Relaxed) {
                    batch_from = FINISHED.load(Ordering::Relaxed);
                    if shown.take().is_some() {
                        crate::overlay::hide_top();
                    }
                    continue;
                }
            } else {
                empty_since = None;
            }
            let visible = !hide_banner && (hold || (!startup_only && of >= SHOWN_FROM));
            if visible && shown != Some((made, of)) {
                shown = Some((made, of));
                crate::overlay::show_at_top(progress_panel(made, of));
            } else if !visible && shown.take().is_some() {
                crate::overlay::hide_top();
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread for their progress, the title is not held at its menu");
        set_worker_phase(&HOLD, false);
    }
}

/// The progress panel: the count, and a bar under it.
fn progress_panel(made: u64, of: u64) -> crate::overlay::Panel {
    use crate::overlay::{Band, Panel, Row, Span, Tone};
    const COLUMNS: u16 = 40;
    let count = format!("{made} / {of}");
    let filled = if of == 0 { u16::MAX } else { (made * u64::from(u16::MAX) / of) as u16 };
    Panel {
        columns: COLUMNS,
        rows: vec![
            Row {
                band: Band::Plain,
                spans: vec![
                    Span { column: 0, text: "Compiling pipelines".into(), tone: Tone::Text },
                    Span { column: COLUMNS - count.len() as u16, text: count, tone: Tone::Value },
                ],
            },
            Row {
                band: Band::Meter { parts: vec![(filled, crate::overlay::accent_rgb())], mark: None, thick: 4 },
                spans: Vec::new(),
            },
        ],
    }
}

/// Title pipelines created (with shaders): graphics and mesh, compute.
static CREATED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` while frame `frame` has budget left ([`WAIT_BUDGET`]).
///
/// The frame's budget is one for all threads together: a thread that
/// waits takes what is left of it and gives back what it did not use.
/// Counted only when a wait had ended, the budget was one per thread: each
/// of the title's five recording threads began its first wait of a frame
/// with nothing counted yet and waited the whole half second, 2.5 s of
/// waiting in every frame in which pipelines were being made (several runs:
/// "2504 ms waiting for pipelines" in each such frame).
fn wait(p: &Pending, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait in the frame's budget");
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now).
    static SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));
    let left = {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = WAIT_BUDGET.saturating_sub(spent.1);
        spent.1 += left;
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    // (A graphics pipeline takes a driver well under the budget mostly;
    // one made here can take longer, and the frame's budget is spent then.)
    if !p.computes() && claim(p) {
        make_here(p);
    } else {
        until_made(p, left);
    }
    let waited = started.elapsed().min(left);
    {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            spent.1 = spent.1.saturating_sub(left - waited);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

/// Where a pipeline stands with the makers.
const NOT_QUEUED: u8 = 0;
/// Listed, or created by the title, and asked for by nothing yet.
const QUEUED: u8 = 1;
/// A draw or dispatch asks for it now ([`ready`]): ahead of the queued.
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How far into the graphics lane [`Queue::pop`] looks for a pipeline
/// whose new shaders no other worker is compiling: a material's variants
/// run to more than 64 in the world's load.
const GRAPHICS_SCAN: usize = 256;

struct Queue {
    bulk_limit: BulkLimit,
    /// Compute pipelines, made ahead of the graphics variants: the slowest
    /// to make start with every worker free, not as the last few.
    compute_queued: VecDeque<Arc<Pending>>,
    /// Previously drawn, bake, and cull graphics pipelines (highest graphics
    /// preload priority).
    preload_drawn: VecDeque<Arc<Pending>>,
    /// Depth-only shadow casters (`graphics_no_depth`, `rts == 0`).
    preload_shadows: VecDeque<Arc<Pending>>,
    /// Remaining non-depth-tested graphics pipelines (`graphics_no_depth`).
    preload_other: VecDeque<Arc<Pending>>,
    queued: VecDeque<Arc<Pending>>,
    requested: VecDeque<Arc<Pending>>,
    /// Every shader a popped pipeline had ([`Pending::stage_keys`]): the
    /// first pipeline with one has the driver compile it.
    started: BTreeSet<usize>,
    /// Of those, the ones the first pipeline is still being made with, and
    /// by which worker: until that worker pops again ([`Queue::done`]).
    compiling: Vec<(usize, usize)>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            bulk_limit: BulkLimit::Full,
            compute_queued: VecDeque::new(),
            preload_drawn: VecDeque::new(),
            preload_shadows: VecDeque::new(),
            preload_other: VecDeque::new(),
            queued: VecDeque::new(),
            requested: VecDeque::new(),
            started: BTreeSet::new(),
            compiling: Vec::new(),
        }
    }

    fn has_bulk_work(&self) -> bool {
        !self.requested.is_empty()
            || !self.compute_queued.is_empty()
            || !self.preload_drawn.is_empty()
            || !self.preload_shadows.is_empty()
            || !self.preload_other.is_empty()
            || !self.queued.is_empty()
    }

    // Called under QUEUE immediately before claiming work, including after a wakeup.
    fn pause_for_memory(
        &mut self,
        worker: usize,
        available: Option<(u64, u64)>,
        policy: MemoryThrottle,
    ) -> bool {
        if worker == 0 || !self.has_bulk_work() {
            return false;
        }
        let next = self.bulk_limit.update(available, policy);
        if next != self.bulk_limit {
            self.bulk_limit = next;
            if let Some((commit, phys)) = available
                && next != BulkLimit::Full
            {
                static WARNED: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
                if !WARNED[usize::from(next == BulkLimit::Critical)].swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        avail_commit_mb = commit >> 20,
                        avail_phys_mb = phys >> 20,
                        workers = next.slots(usize::MAX),
                        "host pipeline workers: low Windows memory headroom, throttling bulk compile"
                    );
                }
            }
        }
        worker >= next.slots(usize::MAX)
    }

    /// Worker `worker` made what it popped last.
    fn done(&mut self, worker: usize) {
        self.compiling.retain(|&(w, _)| w != worker);
    }

    /// Queues a pipeline, or puts a queued one among those asked for.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if p.computes() {
            self.compute_queued.push_back(p.clone());
        } else {
            match p.preload_tier() {
                TIER_DRAWN => self.preload_drawn.push_back(p.clone()),
                TIER_NO_DEPTH_SHADOW => self.preload_shadows.push_back(p.clone()),
                TIER_NO_DEPTH_OTHER => self.preload_other.push_back(p.clone()),
                _ => self.queued.push_back(p.clone()),
            }
        }
        Some(prev == NOT_QUEUED)
    }

    fn pop_requested(&mut self, worker: usize) -> Option<Arc<Pending>> {
        self.done(worker);
        let p = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED)?;
        for key in p.stage_keys() {
            if self.started.insert(key) {
                self.compiling.push((worker, key));
            }
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    fn pop(&mut self, worker: usize) -> Option<Arc<Pending>> {
        self.done(worker);
        // A requested entry can have been claimed by a title thread ([`claim`]).
        let requested = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED);
        // Compute pipelines ahead of graphics preloads (drawn -> rts=0 shadows
        // -> other graphics_no_depth -> async depth-tested geometry), using
        // lookahead to avoid compiling the same brand-new shader on two workers.
        let p = requested
            .or_else(|| {
                std::iter::from_fn(|| self.compute_queued.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == QUEUED)
            })
            .or_else(|| Self::pop_from_graphics(&mut self.preload_drawn, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.preload_shadows, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.preload_other, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.queued, &self.compiling))?;
        for key in p.stage_keys() {
            if self.started.insert(key) {
                self.compiling.push((worker, key));
            }
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    /// The first queued graphics pipeline in `lane` none of whose shaders
    /// another worker is compiling for the first time, within [`GRAPHICS_SCAN`]
    /// of the front; else the front one (larpcity/larp#4434: -14% cold CPU).
    fn pop_from_graphics(
        lane: &mut VecDeque<Arc<Pending>>,
        compiling: &[(usize, usize)],
    ) -> Option<Arc<Pending>> {
        while lane.front().is_some_and(|p| p.queue_state.load(Ordering::Relaxed) != QUEUED) {
            lane.pop_front();
        }
        let at = if compiling.is_empty() {
            0
        } else {
            lane.iter()
                .take(GRAPHICS_SCAN)
                .position(|p| {
                    p.queue_state.load(Ordering::Relaxed) == QUEUED
                        && !p.stage_keys().any(|k| compiling.iter().any(|&(_, c)| c == k))
                })
                .unwrap_or(0)
        };
        lane.remove(at)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();
// Enqueuing each PSO wakes AVAILABLE. Memory waiters only need a timeout
// or a phase change, otherwise a large batch wakes them for every push.
static MEMORY_CHANGED: Condvar = Condvar::new();

fn set_worker_phase(flag: &AtomicBool, active: bool) {
    // Must be called without QUEUE held: this function acquires it.
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    flag.store(active, Ordering::Relaxed);
    if !bulk_building() {
        queue.bulk_limit = BulkLimit::Full;
    }
    MEMORY_CHANGED.notify_all();
    AVAILABLE.notify_all();
}

/// Queues `p`, or puts it ahead of the queued for a draw that asks. Queue
/// changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    // An ask looks under the lock ([`Queue::push`]): a worker may be about
    // to release the pipeline it is making ([`Pending::make`]).
    if priority != REQUESTED && p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // Every waiter: in play a worker past the in-world caps takes nothing
        // ([`next`]), and one woken alone would leave the work to sleepers.
        AVAILABLE.notify_all();
    }
}

/// How many pipeline workers may run concurrently during active gameplay
/// (`!bulk_building()`): by the CPU's compute ([`larp_core::cpu::Tuning::in_world`];
/// MiniXS #501 — 2 on a 6C/12T Zen 3; `(logical / 6).clamp(1, 3)` on an unknown
/// CPU), overrideable via `LARP_IN_WORLD_PIPELINE_WORKERS`.
fn in_world_worker_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        let default = larp_core::cpu::tuning().in_world;
        let cap = std::env::var("LARP_IN_WORLD_PIPELINE_WORKERS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.max(1))
            .unwrap_or(default);
        tracing::info!(in_world_cap = cap, logical, "host pipeline workers: in-world concurrency cap");
        cap
    })
}

fn in_world_requested_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| larp_core::cpu::tuning().in_world_requested.max(in_world_worker_cap()))
}

/// Whether burst worker `index` leaves once the startup menu hold ends
/// (`index >= steady && !holding`).
fn leaves(index: usize, steady: usize, holding: bool) -> bool {
    index >= steady && !holding
}

fn next(worker: usize, steady: usize) -> Option<Arc<Pending>> {
    let policy = memory_throttle();
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let cap = in_world_worker_cap();
    let req_cap = in_world_requested_cap();
    loop {
        if leaves(worker, steady, startup_active()) {
            queue.done(worker);
            return None;
        }
        // MiniXS #501: during gameplay (!bulk_building()), cap background QUEUED
        // workers to `in_world_worker_cap()` (2 on 6C/12T), while letting up to
        // `req_cap` (4 on 6C/12T) drain on-screen REQUESTED pipelines quickly.
        if policy != MemoryThrottle::Disabled && bulk_building() && worker != 0 && queue.has_bulk_work() {
            drop(queue);
            let available = cached_memory_headroom();
            queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if bulk_building() && queue.pause_for_memory(worker, available, policy) {
                queue.done(worker);
                queue = MEMORY_CHANGED
                    .wait_timeout(queue, Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
        }
        let bulk = bulk_building();
        let popped = if bulk || worker < cap {
            queue.pop(worker)
        } else if worker < req_cap {
            queue.pop_requested(worker)
        } else {
            None
        };
        if let Some(p) = popped {
            return Some(p);
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

#[repr(C)]
struct MemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

fn memory_status() -> Option<MemoryStatusEx> {
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut mem = MemoryStatusEx {
        dw_length: size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: valid initialized MEMORYSTATUSEX with dw_length == 64.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem)
}

/// Installed physical RAM in GiB (rounded down), or `None` if unavailable.
fn total_ram_gib() -> Option<u64> {
    memory_status().filter(|m| m.ull_total_phys > 0).map(|m| m.ull_total_phys >> 30)
}

/// `LARP_PIPELINE_TRACE=<file>`: a line as each pipeline's making begins and one as it ends,
/// written through at once. After a crash of the driver's compiler, the pipelines that began
/// and did not end are the ones it may have crashed on.
struct Traced<'a>(Option<(&'static std::fs::File, &'a str)>);

impl<'a> Traced<'a> {
    fn begin(key: &'a str, shaders: &[Arc<Shader>]) -> Traced<'a> {
        static FILE: OnceLock<Option<std::fs::File>> = OnceLock::new();
        let file = FILE.get_or_init(|| {
            std::env::var_os("LARP_PIPELINE_TRACE").and_then(|path| std::fs::File::create(path).ok())
        });
        if let Some(mut file) = file.as_ref() {
            use std::io::Write;
            let _ = file.write_all(format!("begin {key} {:?} {shaders:?}\n", std::thread::current().id()).as_bytes());
        }
        Traced(file.as_ref().map(|file| (file, key)))
    }
}

impl Drop for Traced<'_> {
    fn drop(&mut self) {
        if let Some((mut file, key)) = self.0 {
            use std::io::Write;
            let _ = file.write_all(format!("end {key}\n").as_bytes());
        }
    }
}

/// Whether the program `hash` (a [`Shader`]'s, its first 16 hex digits) is the breakable-glass
/// alpha prepass on an AMD card that leaves it out: `amdxc64` crashes compiling it on RX 9000
/// (from larpcity/larp) and on RDNA 2 / RX 6000 (issues #41, #47), so it is left out there and
/// on AMD cards not known to compile it.
/// RX 7000 / RDNA 3 cards ([`GLASS_SAFE`]) make it: an RX 7900 XTX compiled and ran it,
/// and without it car glass drew black or flickered (issues #23, #24, #25).
/// `LARP_AMD_GLASS_PREPASS=1` makes it on every card, `=0` leaves it out on every AMD card.
/// Also what an offline warm leaves out.
pub(crate) fn left_out_on_amd(hash: &str) -> bool {
    static ASKED: OnceLock<Option<bool>> = OnceLock::new();
    if !larp_shader::emit::host_is_amd() || !hash.eq_ignore_ascii_case("cad3ecfdcdcf2a7d") {
        return false;
    }
    let asked = *ASKED.get_or_init(|| match std::env::var("LARP_AMD_GLASS_PREPASS").ok().as_deref().map(str::trim) {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    });
    !asked.unwrap_or_else(|| GLASS_SAFE.load(std::sync::atomic::Ordering::Relaxed))
}

/// The host is an RX 7000 / RDNA 3 card (set from its device id at device creation,
/// [`set_glass_safe_device`]), whose compiler makes the glass prepass.
static GLASS_SAFE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records whether the AMD host's `device` id is an RDNA 3 discrete card
/// (`0x7440`-`0x74FF` plus RX 7600M XT `0x73F0`: Navi 31-33). RDNA 2 (`0x73A0`-`0x743F`)
/// faults in `amdxc64` on `cad3ecfdcdcf2a7d` (#41, #47).
pub fn set_glass_safe_device(device: u32) {
    GLASS_SAFE.store(glass_safe_device(device), std::sync::atomic::Ordering::Relaxed);
}

fn glass_safe_device(device: u32) -> bool {
    device == 0x73F0 || matches!(device, 0x7440..=0x74FF)
}

/// Whether one of `shaders` is left out on an AMD card ([`left_out_on_amd`]).
fn crashes_amd(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| left_out_on_amd(&s.hash))
}

/// The most pipeline workers a PC's physical memory lets compile concurrently
/// (~400–600 MB driver working set each; 32 GiB capped at 8 so PCs with
/// background apps open do not exhaust physical RAM and thrash the pagefile, #239).
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 8,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

/// Steady worker count: the CPU's ([`larp_core::cpu::Tuning::compile_steady`],
/// three quarters of logical processors on an unknown CPU), capped by RAM.
fn default_workers_for(cpu: &larp_core::cpu::Tuning, ram_gib: Option<u64>) -> usize {
    cpu.compile_steady.min(memory_cap(ram_gib)).max(2)
}

/// Startup menu-hold burst worker count: every logical processor (capped at
/// 24 and by RAM) while the title waits at its menu; extra workers past
/// `steady` exit once the hold ends (`larpcity/larp`).
fn hold_workers_for(cpu: &larp_core::cpu::Tuning, ram_gib: Option<u64>) -> usize {
    cpu.compile_burst.min(memory_cap(ram_gib)).max(default_workers_for(cpu, ram_gib))
}

/// How many workers make pipelines: returns `(steady, while_held)`.
/// `LARP_PIPELINE_WORKERS` (or `LARP_PRELOAD_THREADS` / `LARP_PRELOAD_CPU`:
/// `low`, `medium`, `high`, `max`, or a number) overrides both counts.
fn worker_count() -> (usize, usize) {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    let ram_gib = total_ram_gib();
    let env_val = std::env::var("LARP_PIPELINE_WORKERS")
        .or_else(|_| std::env::var("LARP_PRELOAD_THREADS"))
        .or_else(|_| std::env::var("LARP_PRELOAD_CPU"))
        .ok();
    let asked = match env_val.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => Some((logical / 4).max(1)),
        Some("medium" | "med") => Some((logical / 2).max(2)),
        Some("high") => Some((logical * 3 / 4).clamp(2, 24)),
        Some("max" | "full") => Some(logical.clamp(2, 32)),
        Some(n) => n.parse::<usize>().ok().map(|v| v.clamp(1, 32)),
        None => None,
    };
    let (mut steady, mut while_held) = match asked {
        Some(n) => (n, n),
        None => {
            let cpu = larp_core::cpu::tuning();
            (default_workers_for(&cpu, ram_gib), hold_workers_for(&cpu, ram_gib))
        }
    };
    // AMD's compiler (`amdxc64`) crashed with more at once (larp #208).
    if asked.is_none() && larp_shader::emit::host_is_amd() {
        (steady, while_held) = (steady.min(8), while_held.min(8));
    }
    let workers = std::env::var("LARP_IN_WORLD_PIPELINE_WORKERS")
        .ok().and_then(|n| n.trim().parse::<usize>().ok())
        .map_or(steady, |n| n.clamp(1, while_held.max(1)));
    tracing::info!(workers, while_held, logical, ram_gib = ?ram_gib, "host pipeline workers: started");
    (workers, while_held)
}

/// Tightest of Windows virtual commit headroom (`ullAvailPageFile`) and
/// physical free RAM (`ullAvailPhys`): monitoring both prevents high-core
/// compile bursts from exhausting physical RAM and disk-thrashing a System
/// Managed pagefile while virtual commit still looks healthy (#239).
pub(super) fn avail_memory_headroom() -> Option<(u64, u64)> {
    memory_status().map(|m| (m.ull_avail_page_file, m.ull_avail_phys))
}

const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct MemorySample {
    sampled_at: Option<Instant>,
    available: Option<(u64, u64)>,
}

impl MemorySample {
    fn get_or_refresh(
        &mut self,
        now: Instant,
        sample: impl FnOnce() -> Option<(u64, u64)>,
    ) -> Option<(u64, u64)> {
        if self.sampled_at.is_none_or(|at| now.duration_since(at) >= MEMORY_SAMPLE_INTERVAL) {
            self.sampled_at = Some(now);
            self.available = sample();
        }
        self.available
    }
}

// Called with QUEUE released; sampling Windows memory status must not stall draw threads.
fn cached_memory_headroom() -> Option<(u64, u64)> {
    static SAMPLE: OnceLock<Mutex<MemorySample>> = OnceLock::new();
    SAMPLE
        .get_or_init(|| Mutex::new(MemorySample::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_refresh(Instant::now(), avail_memory_headroom)
}

// Staged admission adapted from skuza-oss/vodka v0.7.0 (ad61e457).
const CRITICAL_BYTES: u64 = 1 << 30;
const COMMIT_LOW_BYTES: u64 = 2 << 30;
const RESUME_BYTES: u64 = 3 << 30;
const THROTTLED_WORKERS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoryThrottle {
    Disabled,
    Legacy,
    Staged,
}

fn parse_memory_throttle(value: Option<&str>) -> MemoryThrottle {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("0" | "off" | "false" | "no" | "none" | "disabled") => MemoryThrottle::Disabled,
        Some("legacy") => MemoryThrottle::Legacy,
        _ => MemoryThrottle::Staged,
    }
}

fn memory_throttle() -> MemoryThrottle {
    static POLICY: OnceLock<MemoryThrottle> = OnceLock::new();
    *POLICY.get_or_init(|| {
        let value = std::env::var("LARP_PIPELINE_MEMORY_THROTTLE").ok();
        let policy = parse_memory_throttle(value.as_deref());
        tracing::info!(?policy, "host pipeline memory throttle");
        policy
    })
}

// #244: two workers still exhausted physical memory. Limit new starts
// without suspending a job after it has already left the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkLimit {
    Full,
    Low,
    Critical,
}

impl BulkLimit {
    fn update(self, available: Option<(u64, u64)>, policy: MemoryThrottle) -> Self {
        let headroom = match (policy, available) {
            (MemoryThrottle::Disabled, _) => return Self::Full,
            (_, Some((commit, phys))) => Some(commit.min(phys)),
            (_, None) => None,
        };
        if policy == MemoryThrottle::Legacy {
            return match headroom {
                Some(n)
                    if n < COMMIT_LOW_BYTES || (self != Self::Full && n < RESUME_BYTES) =>
                {
                    Self::Low
                }
                _ => Self::Full,
            };
        }
        match headroom {
            Some(n) if n < CRITICAL_BYTES || (self == Self::Critical && n < COMMIT_LOW_BYTES) => Self::Critical,
            Some(n) if n < COMMIT_LOW_BYTES || (self != Self::Full && n < RESUME_BYTES) => Self::Low,
            _ => Self::Full,
        }
    }

    fn slots(self, max_threads: usize) -> usize {
        let max = max_threads.max(1);
        match self {
            Self::Full => max,
            Self::Low => max.min(THROTTLED_WORKERS),
            Self::Critical => 1,
        }
    }
}

/// The offline pool polls before each admission. Use the same entry thresholds
/// as the live queue, without carrying hysteresis between independent runs.
fn effective_compile_slots_for(
    max_threads: usize,
    available: Option<(u64, u64)>,
    policy: MemoryThrottle,
) -> usize {
    // Before staged throttling, offline preparation checked commit only.
    let available = if policy == MemoryThrottle::Legacy {
        available.map(|(commit, _)| (commit, commit))
    } else {
        available
    };
    BulkLimit::Full.update(available, policy).slots(max_threads)
}

pub(crate) fn effective_compile_slots(max_threads: usize, available: Option<(u64, u64)>) -> usize {
    effective_compile_slots_for(max_threads, available, memory_throttle())
}

/// Whether bulk startup/loading pipeline compilation is active (menu hold or
/// render-phase wait, before gameplay). During bulk builds workers run at
/// normal priority so Alt-Tabbing to another app (like a browser) does not
/// starve or EcoQoS-throttle compilation; during gameplay they drop back to
/// below-normal so stray compiles never preempt title render/audio threads.
/// The blob writers follow it too (`super::blobs`).
pub(super) fn bulk_building() -> bool {
    HOLD.load(Ordering::Relaxed) || AT_PHASES.load(Ordering::Relaxed)
}

/// Keeps a pipeline worker (or a blob writer, `super::blobs`) at
/// `THREAD_PRIORITY_NORMAL` during bulk startup /
/// loading builds (`bulk == true`) and `THREAD_PRIORITY_BELOW_NORMAL` during
/// gameplay (`bulk == false`), avoiding redundant syscalls in steady state.
pub(super) fn sync_worker_priority(bulk: bool, current_bulk: &mut Option<bool>) {
    if *current_bulk == Some(bulk) {
        return;
    }
    *current_bulk = Some(bulk);
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        let prio = if bulk { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_BELOW_NORMAL };
        let _ = SetThreadPriority(GetCurrentThread(), prio);
    }
    crate::host::background_thread(!bulk);
}

/// Opt-in driver shader compiler thread throttling (`LARP_THROTTLE_NV_COMPILER=1`).
/// Disabled by default: lowering `"D3D Background Thread 0..N"` below `NORMAL`
/// causes multi-second priority-inversion stalls whenever `larp-list-*` waits
/// synchronously inside `CreateGraphicsPipelineState`.
fn sync_driver_compiler_priority(bulk: bool) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("LARP_THROTTLE_NV_COMPILER")
            .is_ok_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("on"))
    }) {
        return;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use std::collections::HashMap;
        use std::ffi::c_void;
        use std::sync::atomic::AtomicU64;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
            Thread32Next,
        };
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
        use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, OpenThread, SetThreadPriority,
            THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
            THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_LIMITED_INFORMATION,
        };

        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn NtQueryInformationThread(
                thread: *mut c_void,
                class: u32,
                info: *mut c_void,
                len: u32,
                ret_len: *mut u32,
            ) -> i32;
        }

        #[link(name = "kernelbase", kind = "raw-dylib")]
        unsafe extern "system" {
            fn GetThreadDescription(thread: *mut c_void, description: *mut *mut u16) -> i32;
        }

        // Throttle periodic sweeps to at most once every 5s when the state didn't change.
        static LAST_STATE: AtomicU8 = AtomicU8::new(u8::MAX);
        static LAST_SWEEP_MS: AtomicU64 = AtomicU64::new(0);
        static LAST_CHANGED: AtomicUsize = AtomicUsize::new(0);
        static START: OnceLock<Instant> = OnceLock::new();
        let now_ms = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
        let want_state = u8::from(bulk);
        let prev_state = LAST_STATE.load(Ordering::Relaxed);
        let prev_ms = LAST_SWEEP_MS.load(Ordering::Relaxed);
        if prev_state == want_state && now_ms.saturating_sub(prev_ms) < 5_000 {
            return;
        }
        LAST_SWEEP_MS.store(now_ms, Ordering::Relaxed);
        LAST_STATE.store(want_state, Ordering::Relaxed);

        let module_range = |name: &std::ffi::CStr| -> Option<(usize, usize)> {
            // SAFETY: querying module bounds in our own process.
            unsafe {
                let h = GetModuleHandleA(name.as_ptr().cast());
                if h.is_null() {
                    return None;
                }
                let mut mi: MODULEINFO = std::mem::zeroed();
                if K32GetModuleInformation(
                    GetCurrentProcess(),
                    h,
                    &mut mi,
                    size_of::<MODULEINFO>() as u32,
                ) == 0
                {
                    return None;
                }
                let base = mi.lpBaseOfDll as usize;
                Some((base, base.saturating_add(mi.SizeOfImage as usize)))
            }
        };

        let nvcomp = module_range(c"nvgpucomp64.dll");
        let nvwgf = module_range(c"nvwgf2umx.dll");

        // Enumerate all threads belonging to our own process via ToolHelp32.
        let me = unsafe { GetCurrentProcessId() };
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return;
        }
        let mut tids: Vec<u32> = Vec::with_capacity(128);
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        if unsafe { Thread32First(snap, &mut entry) } != 0 {
            loop {
                if entry.th32OwnerProcessID == me && entry.th32ThreadID != 0 {
                    tids.push(entry.th32ThreadID);
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                if unsafe { Thread32Next(snap, &mut entry) } == 0 {
                    break;
                }
            }
        }
        unsafe { CloseHandle(snap) };

        // UTF-16 prefix for "D3D Background Thread" (D3D12Core.dll background shader compiler pool).
        const D3D_BG_PREFIX: &[u16] = &[
            b'D' as u16, b'3' as u16, b'D' as u16, b' ' as u16,
            b'B' as u16, b'a' as u16, b'c' as u16, b'k' as u16,
            b'g' as u16, b'r' as u16, b'o' as u16, b'u' as u16,
            b'n' as u16, b'd' as u16, b' ' as u16, b'T' as u16,
            b'h' as u16, b'r' as u16, b'e' as u16, b'a' as u16,
            b'd' as u16,
        ];

        // Inspect thread descriptions ("D3D Background Thread *") and Win32 start addresses.
        const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;
        let mut direct_targets: Vec<u32> = Vec::new();
        let mut d3d_bg_count = 0usize;
        let mut nvwgf_by_start: HashMap<usize, Vec<u32>> = HashMap::new();
        for tid in tids {
            // SAFETY: querying description and start address of a thread in our own process.
            let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
            if h.is_null() {
                continue;
            }
            let mut desc_ptr: *mut u16 = std::ptr::null_mut();
            let mut matched_desc = false;
            if unsafe { GetThreadDescription(h, &mut desc_ptr) } >= 0 && !desc_ptr.is_null() {
                // SAFETY: GetThreadDescription returns a NUL-terminated UTF-16 string.
                unsafe {
                    let mut len = 0usize;
                    while len < D3D_BG_PREFIX.len() && *desc_ptr.add(len) != 0 {
                        len += 1;
                    }
                    if len == D3D_BG_PREFIX.len()
                        && std::slice::from_raw_parts(desc_ptr, len) == D3D_BG_PREFIX
                    {
                        matched_desc = true;
                    }
                    LocalFree(desc_ptr.cast());
                }
            }
            if matched_desc {
                unsafe { CloseHandle(h) };
                direct_targets.push(tid);
                d3d_bg_count += 1;
                continue;
            }
            let mut start_addr = 0usize;
            let st = unsafe {
                NtQueryInformationThread(
                    h,
                    THREAD_QUERY_SET_WIN32_START_ADDRESS,
                    (&raw mut start_addr).cast(),
                    size_of::<usize>() as u32,
                    std::ptr::null_mut(),
                )
            };
            unsafe { CloseHandle(h) };
            if st < 0 || start_addr == 0 {
                continue;
            }
            if nvcomp.is_some_and(|(lo, hi)| start_addr >= lo && start_addr < hi) {
                direct_targets.push(tid);
            } else if nvwgf.is_some_and(|(lo, hi)| start_addr >= lo && start_addr < hi) {
                nvwgf_by_start.entry(start_addr).or_default().push(tid);
            }
        }
        for (_addr, group) in nvwgf_by_start {
            if group.len() >= 3 {
                direct_targets.extend(group);
            }
        }
        if direct_targets.is_empty() {
            return;
        }
        static IN_WORLD_PRIO: OnceLock<i32> = OnceLock::new();
        let in_world_prio = *IN_WORLD_PRIO.get_or_init(|| {
            std::env::var("LARP_NV_COMPILER_PRIO")
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .map(|p| p.clamp(-15, 0))
                .unwrap_or(THREAD_PRIORITY_BELOW_NORMAL)
        });
        let target_prio = if bulk { THREAD_PRIORITY_NORMAL } else { in_world_prio };
        let mut changed = 0usize;
        for tid in direct_targets {
            let h = unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, tid) };
            if !h.is_null() {
                if unsafe { SetThreadPriority(h, target_prio) } != 0 {
                    changed += 1;
                }
                unsafe { CloseHandle(h) };
            }
        }
        let prev_changed = LAST_CHANGED.swap(changed, Ordering::Relaxed);
        if changed > 0 && (prev_state != want_state || prev_changed != changed) {
            tracing::info!(
                threads = changed,
                d3d_bg = d3d_bg_count,
                bulk,
                priority = target_prio,
                "D3D12/NVIDIA driver shader compiler pool priority adjusted"
            );
        }
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let (steady, while_held) = worker_count();
        // Keep worker zero available even if an earlier spawn failed.
        let mut started = 0;
        for _ in 0..while_held {
            let i = started;
            let spawned = std::thread::Builder::new()
                .name(format!("larp-pipelines-{i}"))
                .spawn(move || {
                    crate::host::disable_thread_power_throttling();
                    // Its blobs wait for room in the writers' queue; a
                    // title thread's do not (`super::blobs::queue`).
                    super::blobs::waits_for_room();
                    let mut current_bulk = None;
                    sync_worker_priority(bulk_building(), &mut current_bulk);
                    loop {
                        if leaves(i, steady, startup_active()) {
                            QUEUE.lock().unwrap_or_else(|e| e.into_inner()).done(i);
                            WORKERS.fetch_sub(1, Ordering::Relaxed);
                            return;
                        }
                        let bulk = bulk_building();
                        sync_worker_priority(bulk, &mut current_bulk);
                        if !bulk {
                            sync_driver_compiler_priority(false);
                        }
                        let asked = Instant::now();
                        let Some(p) = next(i, steady) else {
                            WORKERS.fetch_sub(1, Ordering::Relaxed);
                            return;
                        };
                        let began = Instant::now();
                        BUSY.fetch_add(1, Ordering::Relaxed);
                        p.make();
                        BUSY.fetch_sub(1, Ordering::Relaxed);
                        let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
                        WORKER_NS[0].fetch_add(ns(began - asked), Ordering::Relaxed);
                        WORKER_NS[1].fetch_add(ns(began.elapsed()), Ordering::Relaxed);
                        finished();
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "host pipeline workers: one not started");
            } else {
                WORKERS.fetch_add(1, Ordering::Relaxed);
                started += 1;
                running = true;
            }
        }
        running
    })
}

/// The workers' time since the start, in ns: waiting for a pipeline to
/// make, and making them (of which the translations' and the host's are
/// `TRANSLATION_NS` and the blobs' counts). Read by [`say_drained`].
static WORKER_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: the "host pipelines: all made" line, after
/// a batch of 10 or more.
fn say_drained() {
    use super::blobs::{LOADED, MADE};
    let peak = PEAK.swap(0, Ordering::Relaxed);
    if peak >= 10 {
        super::shed_dxil();
        tracing::debug!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed),
            kept_for_draws = KEPT_FOR_DRAWS.load(Ordering::Relaxed),
            kept_preloaded = KEPT_PRELOADED.load(Ordering::Relaxed),
            preload_ram_skipped = PRELOAD_RAM_SKIPPED.load(Ordering::Relaxed),
            kept_compute = KEPT_COMPUTE.load(Ordering::Relaxed),
            released_unasked = RELEASED.load(Ordering::Relaxed),
            not_made_blob_on_disk = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
            manifest_skipped = super::manifest::SKIPPED.load(Ordering::Relaxed),
            lasting_waits_kept = KEPT[0].load(Ordering::Relaxed),
            lasting_waits_lost = KEPT[1].load(Ordering::Relaxed),
            lasting_wait_ms = KEPT_MS.load(Ordering::Relaxed),
            created_graphics = CREATED[0].load(Ordering::Relaxed),
            created_compute = CREATED[1].load(Ordering::Relaxed),
            short_wait_episodes = SHORT[0].load(Ordering::Relaxed),
            short_wait_episode_ms = SHORT[1].load(Ordering::Relaxed),
            watchdog_feeds = FEEDS.load(Ordering::Relaxed),
            resident_gb = format_args!("{:.1}", crate::host::private_resident() as f64 / 1e9),
            workers_waiting_s = WORKER_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            workers_making_s = WORKER_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            translating_s = super::TRANSLATION_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            waiting_for_translations_s =
                super::TRANSLATION_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            "host pipelines: all made"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn selective_startup_keeps_blocking_dispatches_and_draw_history() {
        assert!(preload_on_creation(true, true, TIER_NONE));
        assert!(preload_on_creation(true, false, TIER_DRAWN));
        for tier in [TIER_NONE, TIER_NO_DEPTH_SHADOW, TIER_NO_DEPTH_OTHER] {
            assert!(!preload_on_creation(true, false, tier));
            assert!(preload_on_creation(false, false, tier));
        }
    }

    #[test]
    fn broad_graphics_retention_requires_an_explicit_request() {
        for raw in ["", "auto", "off", "0", "unknown"] {
            assert!(retention(raw) == Retention::Default);
        }
        assert!(retention(" BASE ") == Retention::Base);
        assert!(retention("all") == Retention::All);
    }

    #[test]
    fn bulk_limits_recover_in_stages_without_parking_the_last_worker() {
        let mut limit = BulkLimit::Full;
        for (bytes, count) in [
            (COMMIT_LOW_BYTES, 8),
            (COMMIT_LOW_BYTES - 1, 2),
            (CRITICAL_BYTES - 1, 1),
            (COMMIT_LOW_BYTES - 1, 1),
            (COMMIT_LOW_BYTES, 2),
            (RESUME_BYTES - 1, 2),
            (RESUME_BYTES, 8),
        ] {
            limit = limit.update(Some((bytes, bytes)), MemoryThrottle::Staged);
            assert_eq!(limit.slots(8), count);
        }
        assert_eq!(BulkLimit::Critical.update(None, MemoryThrottle::Staged), BulkLimit::Full);
        assert_eq!(
            BulkLimit::Full.update(Some((COMMIT_LOW_BYTES - 1, 8 * GIB)), MemoryThrottle::Legacy),
            BulkLimit::Low
        );
        assert_eq!(
            BulkLimit::Low.update(Some((RESUME_BYTES - 1, 8 * GIB)), MemoryThrottle::Legacy),
            BulkLimit::Low
        );
        assert_eq!(
            BulkLimit::Low.update(Some((RESUME_BYTES, 8 * GIB)), MemoryThrottle::Legacy),
            BulkLimit::Full
        );
        assert_eq!(
            BulkLimit::Critical.update(Some((0, 0)), MemoryThrottle::Disabled),
            BulkLimit::Full
        );
    }

    #[test]
    fn legacy_live_bulk_limits_respect_both_memory_limits() {
        let full = BulkLimit::Full;
        for (commit, phys) in [(8 * GIB, 0), (0, 8 * GIB)] {
            let low = full.update(Some((commit, phys)), MemoryThrottle::Legacy);
            assert_eq!(low, BulkLimit::Low);
            assert_eq!(low.slots(8), 2);
            assert_eq!(low.update(Some((8 * GIB, RESUME_BYTES - 1)), MemoryThrottle::Legacy), BulkLimit::Low);
            assert_eq!(low.update(Some((RESUME_BYTES - 1, 8 * GIB)), MemoryThrottle::Legacy), BulkLimit::Low);
            assert_eq!(low.update(Some((RESUME_BYTES, RESUME_BYTES)), MemoryThrottle::Legacy), BulkLimit::Full);
        }
    }

    #[test]
    fn bulk_workers_recheck_headroom_before_claiming_the_only_job() {
        for (commit, phys) in [(8 * GIB, 842 << 20), (296 << 20, 8 * GIB)] {
            let mut queue = Queue::new();
            let p = Arc::new(Pending::new(Vec::new(), None));
            assert!(!queue.pause_for_memory(2, None, MemoryThrottle::Staged));
            assert_eq!(queue.push(&p, QUEUED), Some(true));
            assert!(queue.pause_for_memory(1, Some((commit, phys)), MemoryThrottle::Staged));
            assert_eq!(p.queue_state.load(Ordering::Relaxed), QUEUED);
            assert!(queue.pause_for_memory(2, Some((8 * GIB, COMMIT_LOW_BYTES)), MemoryThrottle::Staged));
            assert!(!queue.pause_for_memory(0, None, MemoryThrottle::Staged));
            assert!(Arc::ptr_eq(&queue.pop(0).unwrap(), &p));
        }
    }

    #[test]
    fn offline_compile_slots_follow_the_bulk_throttle() {
        // Not known, or at the throttle's line and over: every thread.
        assert_eq!(effective_compile_slots_for(24, None, MemoryThrottle::Staged), 24);
        assert_eq!(effective_compile_slots_for(24, Some((64 * GIB, 64 * GIB)), MemoryThrottle::Staged), 24);
        assert_eq!(
            effective_compile_slots_for(24, Some((COMMIT_LOW_BYTES, COMMIT_LOW_BYTES)), MemoryThrottle::Staged),
            24
        );
        // Under it: as many as a throttled run keeps compiling.
        assert_eq!(
            effective_compile_slots_for(24, Some((COMMIT_LOW_BYTES - 1, 8 * GIB)), MemoryThrottle::Staged),
            THROTTLED_WORKERS
        );
        assert_eq!(effective_compile_slots_for(24, Some((GIB, GIB)), MemoryThrottle::Staged), THROTTLED_WORKERS);
        assert_eq!(effective_compile_slots_for(24, Some((GIB - 1, GIB)), MemoryThrottle::Staged), 1);
        assert_eq!(effective_compile_slots_for(24, Some((0, 0)), MemoryThrottle::Staged), 1);
        assert_eq!(
            effective_compile_slots_for(24, Some((8 * GIB, GIB - 1)), MemoryThrottle::Legacy),
            24,
            "legacy mode ignores physical-only pressure"
        );
        assert_eq!(
            effective_compile_slots_for(24, Some((COMMIT_LOW_BYTES - 1, 8 * GIB)), MemoryThrottle::Legacy),
            THROTTLED_WORKERS
        );
        assert_eq!(effective_compile_slots_for(24, Some((0, 0)), MemoryThrottle::Disabled), 24);
        // Never more than asked, never none.
        assert_eq!(effective_compile_slots_for(1, Some((0, 0)), MemoryThrottle::Staged), 1);
        assert_eq!(effective_compile_slots_for(0, None, MemoryThrottle::Staged), 1);
        assert_eq!(effective_compile_slots_for(0, Some((0, 0)), MemoryThrottle::Staged), 1);
    }

    #[test]
    fn memory_throttle_switch_accepts_off_and_legacy_modes() {
        assert_eq!(parse_memory_throttle(None), MemoryThrottle::Staged);
        assert_eq!(parse_memory_throttle(Some("0")), MemoryThrottle::Disabled);
        assert_eq!(parse_memory_throttle(Some(" OFF ")), MemoryThrottle::Disabled);
        assert_eq!(parse_memory_throttle(Some("legacy")), MemoryThrottle::Legacy);
        for value in ["no", "none", "disabled"] {
            assert_eq!(parse_memory_throttle(Some(value)), MemoryThrottle::Disabled);
        }
    }

    #[test]
    fn memory_status_samples_are_cached_for_one_hundred_milliseconds() {
        let now = Instant::now();
        let mut sample = MemorySample::default();
        let mut calls = 0;
        assert_eq!(
            sample.get_or_refresh(now, || {
                calls += 1;
                Some((1, 2))
            }),
            Some((1, 2))
        );
        assert_eq!(
            sample.get_or_refresh(now + Duration::from_millis(99), || {
                calls += 1;
                Some((3, 4))
            }),
            Some((1, 2))
        );
        assert_eq!(calls, 1);
        assert_eq!(
            sample.get_or_refresh(now + MEMORY_SAMPLE_INTERVAL, || {
                calls += 1;
                Some((3, 4))
            }),
            Some((3, 4))
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn glass_prepass_is_made_on_rdna3_only() {
        assert!(glass_safe_device(0x744C)); // RX 7900 XTX (Navi 31)
        assert!(glass_safe_device(0x747E)); // RX 7800 XT (Navi 32)
        assert!(glass_safe_device(0x7480)); // RX 7600 (Navi 33)
        assert!(glass_safe_device(0x73F0)); // RX 7600M XT (Navi 33)
        assert!(!glass_safe_device(0x73BF)); // RX 6800/6900 XT (Navi 21, #47)
        assert!(!glass_safe_device(0x73DF)); // RX 6700 XT (Navi 22, #41)
        assert!(!glass_safe_device(0x743F)); // RX 6500 XT (Navi 24)
        assert!(!glass_safe_device(0x7550)); // RX 9070 XT (RDNA 4)
        assert!(!glass_safe_device(0x7590)); // RX 9060 XT (RDNA 4)
    }

    #[test]
    fn worker_counts_scale_with_cpu_and_ram() {
        let generic = larp_core::cpu::Tuning::generic;
        // 16 GB PCs cap at 4 workers even on high-core CPUs.
        assert_eq!(default_workers_for(&generic(16), Some(15)), 4);
        assert_eq!(hold_workers_for(&generic(16), Some(15)), 4);
        // 32 GB, 12-thread PC: capped at 8 workers (both steady and hold) to avoid RAM exhaustion (#239).
        assert_eq!(default_workers_for(&generic(12), Some(31)), 8);
        assert_eq!(hold_workers_for(&generic(12), Some(31)), 8);
        // 64 GB, 16-thread PC: 12 steady, 16 during startup menu hold.
        assert_eq!(default_workers_for(&generic(16), Some(63)), 12);
        assert_eq!(hold_workers_for(&generic(16), Some(63)), 16);
        // 128 GB, 32-thread PC: 24 steady and 24 hold.
        assert_eq!(default_workers_for(&generic(32), Some(127)), 24);
        assert_eq!(hold_workers_for(&generic(32), Some(127)), 24);
        // A tuned 8P+8E hybrid (24 threads) on 64 GB: 16 by RAM both ways.
        let hybrid = larp_core::cpu::Tuning { compile_steady: 20, compile_burst: 24, in_world: 4, in_world_requested: 4, offline: 24 };
        assert_eq!(default_workers_for(&hybrid, Some(63)), 16);
        assert_eq!(hold_workers_for(&hybrid, Some(127)), 24);
        // Burst workers only exit once menu hold ends.
        assert!(!leaves(15, 12, true));
        assert!(leaves(15, 12, false));
        assert!(!leaves(11, 12, false));
    }

    #[test]
    fn preload_no_depth_mode_parsing_and_ram_floors() {
        assert_eq!(parse_preload_no_depth_mode(None, false), PreloadNoDepthMode::Auto);
        assert_eq!(parse_preload_no_depth_mode(None, true), PreloadNoDepthMode::Drawn);
        assert_eq!(parse_preload_no_depth_mode(Some("all"), true), PreloadNoDepthMode::All);
        assert_eq!(parse_preload_no_depth_mode(Some("force"), false), PreloadNoDepthMode::Force);
        assert_eq!(parse_preload_no_depth_mode(Some("shadows"), false), PreloadNoDepthMode::Auto);
        assert_eq!(parse_preload_no_depth_mode(Some("drawn"), false), PreloadNoDepthMode::Drawn);
        assert_eq!(parse_preload_no_depth_mode(Some("0"), false), PreloadNoDepthMode::Off);
        assert_eq!(parse_preload_no_depth_mode(Some("off"), false), PreloadNoDepthMode::Off);

        // Auto preloads drawn and rts=0 shadow casters, skipping unseen non-shadow and graphics_depth.
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Auto, TIER_NONE), None);
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Auto, TIER_DRAWN),
            Some(PRELOAD_DRAWN_FLOOR_BYTES)
        );
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Auto, TIER_NO_DEPTH_SHADOW),
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        );
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Auto, TIER_NO_DEPTH_OTHER), None);

        // All includes TIER_NO_DEPTH_OTHER at 4 GiB floor; Force lowers floor to 1.5 GiB.
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::All, TIER_NO_DEPTH_OTHER),
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        );
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Force, TIER_NO_DEPTH_OTHER),
            Some(PRELOAD_ALL_FLOOR_BYTES)
        );

        // Drawn skips both unseen tiers; Off skips all.
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Drawn, TIER_NO_DEPTH_SHADOW), None);
        assert!(preload_floor_for(PreloadNoDepthMode::Drawn, TIER_DRAWN).is_some());
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Off, TIER_DRAWN), None);

        // RAM headroom check enforces both commit and physical free RAM floors.
        assert!(headroom_allows_preload(Some((8 * GIB, 8 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(!headroom_allows_preload(Some((3 * GIB, 8 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(!headroom_allows_preload(Some((8 * GIB, 3 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(headroom_allows_preload(None, PRELOAD_UNSEEN_FLOOR_BYTES));
    }

    #[test]
    fn preloads_stop_at_six_tenths_of_the_card_budget() {
        // An 8 GB card's budget, as the system gives it.
        let budget = 71 * GIB / 10;
        let ceiling = budget / 10 * PRELOAD_CARD_TENTHS;
        assert!(card_allows_preload(Some((budget, 2 * GIB))));
        assert!(card_allows_preload(Some((budget, ceiling))));
        assert!(!card_allows_preload(Some((budget, ceiling + 1))));
        assert!(!card_allows_preload(Some((budget, budget))));
        // The world's copies keep a fifth of the budget under their own cap.
        assert_eq!(budget / 10 * 8 - ceiling, budget / 10 * 2);
        assert!(card_allows_preload(None), "no figures: the RAM floors alone decide");
    }
}
