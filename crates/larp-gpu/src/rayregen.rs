//! AMD FSR Ray Regeneration: the FidelityFX denoiser
//! (`amd_fidelityfx_denoiser_dx12.dll`, FSR SDK 2.4.0, Ray Regeneration
//! 1.2.1), the AMD counterpart of DLSS Ray Reconstruction ([`crate::rr`]).
//!
//! Asked for by `settings.ini` `ray_regeneration = on` (the launcher's and the menu's switch) or `LARP_RAYREGEN=1`. The library sits beside the FidelityFX
//! loader in `LARP_FSR_PATH` and is reached through the same five calls
//! ([`crate::ffx`]); its descriptions are those of the SDK's
//! `denoisers/include/ffx_denoiser.h`.
//!
//! It runs on RDNA 4 (Radeon RX 9000) and later only: every one of its
//! programs is built on FP8 matrix instructions (`wmma_fp8`), which earlier
//! cards do not have. On other devices the loader does not list it (seen on
//! an RX 7900 XTX: no versions, and a context's creation answers "no
//! provider"), and the library itself refuses them ("Device is not
//! supported for provider."). [`prepare`] makes one small context to learn
//! whether this device is one it runs on, and destroys it.
//!
//! Unlike DLSS Ray Reconstruction it neither upscales nor takes the
//! composed colour: it denoises each lighting signal at render resolution,
//! before the title composes it. Here the signal is the title's ray-traced
//! reflections (its indirect specular), taken where its own denoiser ends
//! ([`after_resolve`], at the reflection temporal resolve [`RESOLVE`]), as
//! a capture of that chain showed it (render 2560x1440, reflections traced
//! at half resolution):
//! - the spatial filter's full-resolution output, the resolve's `t1+13`
//!   (`R11G11B10`): the radiance, the albedo not multiplied in (what the
//!   denoiser asks, `denoising.md` 5.1.1);
//! - the half-resolution hit distance in metres, the spatial filter's
//!   `t1+7` (`R32_FLOAT`, [`note_hit_distance`]);
//! - the resolve's `t1+9` (`R16_FLOAT`): the signed linear depth, view z in
//!   metres (negative ahead of the camera), 10000 for the sky; given as the
//!   denoiser's linear depth, the sky outside [`DEPTH_BOUNDS`] passed
//!   through;
//! - the resolve's `t0+66` (`R16G16_FLOAT`): the motion vectors, the
//!   upscaler's ([`note_upscale`] gives their scale);
//! - the resolve's output `t1+16` (`R32_UINT`, `RGB9E5`): its denoised
//!   radiance, the history its next frame reads and what the composition
//!   takes. The denoiser's output is written there in place of the title's
//!   ([`pass`]).
//!
//! The albedo, specular albedo and normals with roughness are the guides
//! of DLSS Ray Reconstruction, made from the title's G-buffer
//! ([`crate::rr::denoiser_guides`]); the camera is the view the temporal
//! resolve's constants hold ([`crate::rr::view`]) and the projection made
//! from the upscaler's field of view and planes.
//!
//! Not seen on a card that runs it (none was at hand when this was
//! written): whether the motion vectors' sign and the projection are the
//! ones the denoiser wants. `LARP_RAYREGEN_MV_SCALE=x,y` overrides the
//! motion vectors' scale.

mod pass;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::ffx::{self, Header};
use crate::host::HostList;

/// Description types (`ffx_denoiser.h`: `FFX_API_EFFECT_ID_DENOISER` is
/// `0x0005_0000`, its sub ids are `FFX_API_MAKE_EFFECT_SUB_ID`).
pub const CREATE_DENOISER: u64 = 0x0005_0001;
pub const QUERY_DENOISER_GPU_MEMORY: u64 = 0x0005_0082;

/// `FFX_DENOISER_VERSION`: the header version the descriptions' layout is
/// from, `(major << 22) | (minor << 12) | patch`, 1.2.1.
pub const VERSION: u32 = (1 << 22) | (2 << 12) | 1;

/// `FfxApiDenoiserSignalFlags`.
pub const SIGNAL_INDIRECT_SPECULAR: u32 = 1 << 5;

/// `ffxCreateContextDescDenoiser`.
#[repr(C)]
struct CreateDenoiser {
    header: Header,
    version: u32,
    max_render: [u32; 2],
    signal_flags: u32,
    checkerboard_signal_flags: u32,
    flags: u32,
}

/// `FfxApiEffectMemoryUsage`.
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    _aliasable: u64,
}

/// `ffxQueryDescDenoiserGetGPUMemoryUsage`.
#[repr(C)]
struct QueryGpuMemory {
    header: Header,
    device: *mut c_void,
    max_render: [u32; 2],
    signal_flags: u32,
    checkerboard_signal_flags: u32,
    flags: u32,
    usage: *mut MemoryUsage,
}

const _: () = {
    assert!(std::mem::size_of::<CreateDenoiser>() == 40);
    assert!(std::mem::offset_of!(CreateDenoiser, max_render) == 20);
    assert!(std::mem::offset_of!(CreateDenoiser, flags) == 36);
    assert!(std::mem::offset_of!(QueryGpuMemory, max_render) == 24);
    assert!(std::mem::offset_of!(QueryGpuMemory, usage) == 48);
    assert!(std::mem::size_of::<QueryGpuMemory>() == 56);
};

/// The denoiser's library, beside the FidelityFX loader.
const LIBRARY: &str = "amd_fidelityfx_denoiser_dx12.dll";
const NEEDS: &str = "FSR Ray Regeneration needs an AMD Radeon RX 9000 (RDNA 4) or later";

/// The probe's context size: as small as the runtime takes, to learn
/// whether the device is refused without allocating for a screen.
const PROBE_SIZE: [u32; 2] = [64, 64];

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

/// The menu's choice (`settings.ini` `ray_regeneration`): 0 unset (the
/// environment's), 1 off, 2 on.
static ASKED_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The menu's choice, live: `None` its default (`LARP_RAYREGEN`). Turned
/// off, the context and textures go once the lists naming them have run;
/// turned on again, the denoiser starts from an empty history.
pub fn ask(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    ASKED_OVERRIDE.store(code, Relaxed);
    if !asked() {
        pass::release_targets();
        *RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Whether Ray Regeneration is asked for: the menu's choice, else
/// `LARP_RAYREGEN=1`.
pub fn asked() -> bool {
    match ASKED_OVERRIDE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            static ASKED: OnceLock<bool> = OnceLock::new();
            *ASKED.get_or_init(|| env_on("LARP_RAYREGEN"))
        }
    }
}

/// How it stands, for the menu.
pub fn status() -> String {
    match PREPARED.get() {
        Some(Err(why)) => return format!("Unavailable: {why}."),
        None => return "Not checked yet.".to_owned(),
        Some(Ok(_)) => {}
    }
    if GIVEN_UP.load(Relaxed) {
        return "Stopped after the runtime refused it; the title's own denoiser is used.".to_owned();
    }
    if !asked() {
        return "Off (the title's own reflection denoiser).".to_owned();
    }
    match DENOISED.load(Relaxed) {
        0 => "On (waiting for ray-traced reflections; needs FSR upscaling).".to_owned(),
        n => format!("Active ({n} frames denoised, {} kept the title's).", SKIPPED.load(Relaxed)),
    }
}

static PREPARED: OnceLock<Result<String, String>> = OnceLock::new();

/// Loads the FidelityFX runtime ([`ffx::prepare`]) and finds whether it has
/// a denoiser this device runs: Ok, the line to print; Err, why not. Asked
/// once; later calls return the first answer.
pub fn prepare() -> Result<String, String> {
    PREPARED.get_or_init(probe).clone()
}

/// [`prepare`] answered Ok.
pub fn ready() -> bool {
    PREPARED.get().is_some_and(Result::is_ok)
}

fn probe() -> Result<String, String> {
    ffx::prepare().map_err(|why| format!("AMD's FidelityFX runtime is not there: {why}"))?;
    if ffx::device_removed() {
        return Err("the host device is removed".to_owned());
    }
    let api = ffx::api().ok_or("AMD's FidelityFX runtime is not loaded")?;
    // The loader lists a denoiser only where its library is and the device
    // is one it runs on: on an RX 7900 XTX, with the library there, the list
    // is empty. Which of the two is told by the file.
    let library = std::env::var("LARP_FSR_PATH")
        .map(|folder| std::path::Path::new(folder.trim()).join(LIBRARY))
        .ok()
        .filter(|path| path.is_file());
    let versions = ffx::versions(CREATE_DENOISER);
    let Some((_, newest)) = versions.first() else {
        return Err(match library {
            Some(_) => format!("{LIBRARY} does not run on this device; {NEEDS}"),
            None => format!("no {LIBRARY} beside the FidelityFX loader in LARP_FSR_PATH"),
        });
    };
    let mut backend = ffx::backend().ok_or("no host D3D12 device")?;
    let mut create = CreateDenoiser {
        header: Header::new(CREATE_DENOISER),
        version: VERSION,
        max_render: PROBE_SIZE,
        signal_flags: SIGNAL_INDIRECT_SPECULAR,
        checkerboard_signal_flags: 0,
        flags: 0,
    };
    create.header.next = &mut backend.header;
    let mut context: ffx::Context = std::ptr::null_mut();
    // SAFETY: a chain of descriptions of the SDK's layout (asserted above),
    // alive for the call; no allocator (the runtime's own).
    let made = unsafe { (api.create)(&mut context, &mut create.header, std::ptr::null()) };
    if made != ffx::OK || context.is_null() {
        return Err(format!("{newest} refused this device ({}); {NEEDS}", code_name(made)));
    }
    let provider = ffx::provider(&mut context).unwrap_or_else(|| newest.clone());
    // SAFETY: the context made above, not used after.
    let destroyed = unsafe { (api.destroy)(&mut context, std::ptr::null()) };
    if destroyed != ffx::OK {
        tracing::warn!(code = destroyed, "FSR Ray Regeneration: the probe context was not destroyed");
    }
    let memory = match gpu_memory([3840, 2160]) {
        Some(bytes) => format!("; {} MiB at 3840x2160", bytes.div_ceil(1 << 20)),
        None => String::new(),
    };
    Ok(format!("{provider} runs on this device{memory}; it denoises the ray-traced reflections"))
}

/// The card memory a context of this render size would take, as the
/// runtime expects it before one is made.
fn gpu_memory(max_render: [u32; 2]) -> Option<u64> {
    let api = ffx::api()?;
    let backend = ffx::backend()?;
    let mut usage = MemoryUsage::default();
    let mut q = QueryGpuMemory {
        header: Header::new(QUERY_DENOISER_GPU_MEMORY),
        device: backend.device,
        max_render,
        signal_flags: SIGNAL_INDIRECT_SPECULAR,
        checkerboard_signal_flags: 0,
        flags: 0,
        usage: &mut usage,
    };
    // SAFETY: the query with no context, of the SDK's layout; it writes `usage`.
    (unsafe { (api.query)(std::ptr::null_mut(), &mut q.header) } == ffx::OK).then_some(usage.total)
}

// ----------------------------------------------------------------------------
// Denoising the reflections

/// The title's temporal resolve of its opaque reflections: where its own
/// denoiser ends, and Ray Regeneration takes over.
pub(crate) const RESOLVE: &str = "71883e40620a567a";
/// The reflections' spatial filter: its `t1+7` is the half-resolution hit
/// distance.
pub(crate) const FILTER: &str = "63381c3250b287fa";

const DISPATCH_DENOISER: u64 = 0x0005_0041;
const DISPATCH_INDIRECT_SPECULAR: u64 = 0x0005_0048;
/// `FfxApiDispatchDenoiserFlags`.
const DISPATCH_RESET: u32 = 1 << 0;
const DISPATCH_NON_ENCODED_ALBEDO: u32 = 1 << 1;

/// The absolute linear depths denoised; the sky (10000 in the title's
/// linear depth) is passed through.
pub(crate) const DEPTH_BOUNDS: [f32; 2] = [0.0, 9990.0];
/// A note older than this many frames is not used.
const FRESH_FRAMES: u64 = 4;
/// Refusals of the runtime in a row after which it is not asked again.
const GIVE_UP_AFTER: u64 = 30;

/// `FfxApiDenoiserSignal`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Signal {
    input: ffx::Resource,
    output: ffx::Resource,
    checkerboard_origin: u32,
}

/// `ffxDispatchDescDenoiserIndirectSpecular`.
#[repr(C)]
struct DispatchSignal {
    header: Header,
    signal: Signal,
}

/// `ffxDispatchDescDenoiser`.
#[repr(C)]
struct DispatchDenoiser {
    header: Header,
    command_list: *mut c_void,
    linear_depth: ffx::Resource,
    motion_vectors: ffx::Resource,
    normals: ffx::Resource,
    specular_albedo: ffx::Resource,
    diffuse_albedo: ffx::Resource,
    motion_vector_scale: [f32; 3],
    jitter: [f32; 2],
    camera_position_delta: [f32; 3],
    view: [f32; 16],
    projection: [f32; 16],
    linear_depth_bounds: [f32; 2],
    render: [u32; 2],
    frame_index: u32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<Signal>() == 104);
    assert!(std::mem::size_of::<DispatchSignal>() == 120);
    assert!(std::mem::offset_of!(DispatchDenoiser, linear_depth) == 24);
    assert!(std::mem::offset_of!(DispatchDenoiser, diffuse_albedo) == 216);
    assert!(std::mem::offset_of!(DispatchDenoiser, motion_vector_scale) == 264);
    assert!(std::mem::offset_of!(DispatchDenoiser, jitter) == 276);
    assert!(std::mem::offset_of!(DispatchDenoiser, camera_position_delta) == 284);
    assert!(std::mem::offset_of!(DispatchDenoiser, view) == 296);
    assert!(std::mem::offset_of!(DispatchDenoiser, projection) == 360);
    assert!(std::mem::offset_of!(DispatchDenoiser, linear_depth_bounds) == 424);
    assert!(std::mem::offset_of!(DispatchDenoiser, render) == 432);
    assert!(std::mem::offset_of!(DispatchDenoiser, frame_index) == 440);
    assert!(std::mem::size_of::<DispatchDenoiser>() == 448);
};

static GIVEN_UP: AtomicBool = AtomicBool::new(false);
static FAILED_IN_A_ROW: AtomicU64 = AtomicU64::new(0);
static DENOISED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Ray Regeneration denoises this run's reflections: asked for, the device
/// runs it ([`prepare`] answered Ok), and the runtime has not refused it
/// too often.
pub fn active() -> bool {
    asked() && ready() && !GIVEN_UP.load(Relaxed)
}

fn give_up(why: &str) {
    if !GIVEN_UP.swap(true, Relaxed) {
        tracing::warn!("FSR Ray Regeneration: {why}; the title's own reflection denoiser is used for the rest of the run");
        pass::release_targets();
        *RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// A frame whose reflections Ray Regeneration did not denoise: the title's
/// own result stays. Said when the reason changes.
fn skipped(why: &str) {
    SKIPPED.fetch_add(1, Relaxed);
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        tracing::warn!(
            denoised = DENOISED.load(Relaxed),
            skipped = SKIPPED.load(Relaxed),
            "FSR Ray Regeneration: {why}; the title's own denoised reflections are kept this frame"
        );
        why.clone_into(&mut last);
    }
}

/// The camera of the title's upscaler dispatch ([`crate::fsr`]): the
/// reflections are resolved before it in a frame, so the last one's is
/// used.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Upscale {
    pub render: [u32; 2],
    pub jitter: [f32; 2],
    pub vectors_scale: [f32; 2],
    pub planes: [f32; 2],
    pub fov: f32,
    pub reset: bool,
    pub depth_inverted: bool,
    /// The title's motion vectors' texture.
    pub vectors: usize,
}

static UPSCALE: Mutex<Option<(Upscale, u64)>> = Mutex::new(None);
static HIT: Mutex<Option<(usize, u64)>> = Mutex::new(None);

pub(crate) fn note_upscale(upscale: Upscale) {
    if active() {
        *UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = Some((upscale, crate::queue::presented() + 1));
    }
}

/// The spatial filter's half-resolution hit distance ([`FILTER`]'s `t1+7`).
pub(crate) fn note_hit_distance(resource: usize) {
    *HIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((resource, crate::queue::presented() + 1));
}

/// The title textures the temporal resolve ([`RESOLVE`]) names, by their
/// title addresses (module comment).
pub(crate) struct Title {
    pub radiance: Option<usize>,
    pub depth: Option<usize>,
    pub motion: Option<usize>,
    pub history: Option<usize>,
}

/// The denoiser's context. Destroyed when the last share goes: this
/// module's, and each host list's that recorded a dispatch of it, let go
/// once the list has run.
struct Runtime {
    context: Mutex<ffx::Context>,
    size: [u32; 2],
}

// SAFETY: the runtime's handle, used under its lock.
unsafe impl Send for Runtime {}
// SAFETY: as above.
unsafe impl Sync for Runtime {}

impl Drop for Runtime {
    fn drop(&mut self) {
        let Some(api) = ffx::api() else { return };
        let context = self.context.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: a context the runtime made, used by nothing still to run.
        let result = unsafe { (api.destroy)(context, std::ptr::null()) };
        if result != ffx::OK {
            tracing::warn!(result, "FSR Ray Regeneration: a context could not be destroyed");
        }
    }
}

static RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);

/// The context for `size`, made where there is none of that size; and
/// whether it is new (its history empty).
fn context(size: [u32; 2]) -> Result<(Arc<Runtime>, bool), String> {
    let mut held = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = held.as_ref().filter(|r| r.size == size) {
        return Ok((r.clone(), false));
    }
    // The old size's goes first.
    *held = None;
    let api = ffx::api().ok_or("no FidelityFX runtime")?;
    let mut backend = ffx::backend().ok_or("no host device")?;
    let mut create = CreateDenoiser {
        header: Header::new(CREATE_DENOISER),
        version: VERSION,
        max_render: size,
        signal_flags: SIGNAL_INDIRECT_SPECULAR,
        checkerboard_signal_flags: 0,
        flags: 0,
    };
    create.header.next = &mut backend.header;
    let mut context: ffx::Context = std::ptr::null_mut();
    // SAFETY: a chain of descriptions of the SDK's layout, alive for the call.
    let made = unsafe { (api.create)(&mut context, &mut create.header, std::ptr::null()) };
    if made != ffx::OK || context.is_null() {
        let why = format!("the runtime refused a {}x{} context ({})", size[0], size[1], code_name(made));
        give_up(&why);
        return Err(why);
    }
    tracing::info!(
        size = format_args!("{}x{}", size[0], size[1]),
        runs = ffx::provider(&mut context).as_deref().unwrap_or("?"),
        "FSR Ray Regeneration: context made"
    );
    let r = Arc::new(Runtime { context: Mutex::new(context), size });
    *held = Some(r.clone());
    Ok((r, true))
}

/// A title texture's host texture, pinned for the recording and kept by
/// `list`; `write`: it is written (unordered access) rather than read.
fn host_texture(
    list: &HostList,
    address: Option<usize>,
    name: &str,
    format: u32,
    held: &mut Vec<crate::resource::Held>,
    write: bool,
) -> Result<ID3D12Resource, String> {
    let address = address.ok_or_else(|| format!("{name}: no texture in its slot"))?;
    let pinned = crate::resource::held_texture(address).ok_or_else(|| format!("{name}: texture released"))?;
    let this = pinned.get();
    held.push(pinned);
    let texture = if write { crate::dlss::output_resource(list, this) } else { crate::dlss::input_resource(list, this) }
        .ok_or_else(|| format!("{name}: no host copy"))?;
    // SAFETY: a live resource.
    let own = unsafe { texture.GetDesc() }.Format.0 as u32;
    if own != format {
        return Err(format!("{name} is of format {own}, not {format}: not the chain this was written for"));
    }
    list.keep(texture);
    Ok(texture.clone())
}

/// After the title's [`RESOLVE`] is recorded into `list`: Ray Regeneration
/// denoises the reflection radiance and writes it into the resolve's
/// output. Whether anything was recorded (the list's pipeline, root
/// signature and heaps are then ours, and the caller sets the title's
/// again).
pub(crate) fn after_resolve(list: &HostList, title: &Title) -> bool {
    let mut touched = false;
    match record(list, title, &mut touched) {
        Ok(()) => {
            FAILED_IN_A_ROW.store(0, Relaxed);
            let n = DENOISED.fetch_add(1, Relaxed) + 1;
            if n == 1 {
                tracing::info!("FSR Ray Regeneration: the first frame's reflections denoised");
            }
        }
        Err(why) => skipped(&why),
    }
    touched
}

fn record(list: &HostList, title: &Title, touched: &mut bool) -> Result<(), String> {
    let api = ffx::api().ok_or("no FidelityFX runtime")?;
    let now = crate::queue::presented() + 1;
    let noted = *UPSCALE.lock().unwrap_or_else(|e| e.into_inner());
    let (upscale, seen) = noted.ok_or("the upscaler's camera not yet seen (FSR is not the upscaler?)")?;
    if now.saturating_sub(seen) > FRESH_FRAMES {
        return Err(format!("the upscaler has not run in the last {FRESH_FRAMES} frames"));
    }
    let view = crate::rr::view().ok_or("the temporal resolve's camera not read")?;

    // From here commands go into the list (copies of aliased inputs, the
    // guides' conversion, our passes).
    *touched = true;
    let mut held = Vec::new();
    let history = host_texture(list, title.history, "reflection history", 42, &mut held, true)?;
    // SAFETY: a live resource.
    let desc = unsafe { history.GetDesc() };
    let render = [desc.Width as u32, desc.Height];
    let radiance = host_texture(list, title.radiance, "reflection radiance", 26, &mut held, false)?;
    let depth = host_texture(list, title.depth, "linear depth", 54, &mut held, false)?;
    let motion = host_texture(list, title.motion, "motion vectors", 34, &mut held, false)?;
    for (name, t) in [("reflection radiance", &radiance), ("linear depth", &depth), ("motion vectors", &motion)] {
        // SAFETY: a live resource.
        let d = unsafe { t.GetDesc() };
        if [d.Width as u32, d.Height] != render {
            return Err(format!("{name} is {}x{}, the history {}x{}", d.Width, d.Height, render[0], render[1]));
        }
    }
    if title.motion != Some(upscale.vectors) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                "FSR Ray Regeneration: the temporal resolve's motion vectors are not the upscaler's; their scale is \
                 taken from the upscaler all the same (said once)"
            );
        }
    }
    let noted_hit = *HIT.lock().unwrap_or_else(|e| e.into_inner());
    let hit = noted_hit
        .filter(|(_, frame)| now.saturating_sub(*frame) <= FRESH_FRAMES)
        .and_then(|(res, _)| host_texture(list, Some(res), "hit distance", 41, &mut held, false).ok());

    let (albedo, specular, guide_normals) = crate::rr::denoiser_guides(list, render)?;
    let targets = pass::targets(render)?;
    pass::pack(list, &targets, &pass::PackInputs { radiance: &radiance, hit: hit.as_ref(), normals: &guide_normals })?;

    let (runtime, new) = context(render)?;
    let reset = new || upscale.reset || frame_gap(now);
    let read = |t: &ID3D12Resource| ffx::resource(t, ffx::STATE_PIXEL_COMPUTE_READ);
    let mut signal = DispatchSignal {
        header: Header::new(DISPATCH_INDIRECT_SPECULAR),
        signal: Signal {
            input: read(&targets.signal),
            output: ffx::resource(&targets.denoised, ffx::STATE_UNORDERED_ACCESS),
            checkerboard_origin: 0,
        },
    };
    let mut d = DispatchDenoiser {
        header: Header::new(DISPATCH_DENOISER),
        command_list: list.list.as_raw(),
        linear_depth: read(&depth),
        motion_vectors: read(&motion),
        normals: read(&targets.normals),
        specular_albedo: read(&specular),
        diffuse_albedo: read(&albedo),
        motion_vector_scale: mv_scale(&upscale),
        jitter: upscale.jitter,
        camera_position_delta: position_delta(view.position, reset),
        view: flat(&view.world_to_view),
        projection: projection(upscale.fov, render[0] as f32 / render[1] as f32, upscale.planes, upscale.depth_inverted),
        linear_depth_bounds: DEPTH_BOUNDS,
        render,
        frame_index: next_frame_index(),
        flags: DISPATCH_NON_ENCODED_ALBEDO | if reset { DISPATCH_RESET } else { 0 },
    };
    d.header.next = &mut signal.header;
    let [to_uav, to_srv] = crate::barriers::srv_to_uav_around(&targets.denoised);
    crate::barriers::record_textures(&list.list, &[to_uav]);
    let result = {
        let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the runtime's context, an open host list, live resources
        // and a chain of descriptions alive for the call.
        unsafe { (api.dispatch)(&mut *context, &d.header) }
    };
    crate::barriers::record_textures(&list.list, &[to_srv]);
    // The list's run needs the context: destroyed only after it.
    list.hold(Box::new(runtime));
    if result != ffx::OK {
        if FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= GIVE_UP_AFTER {
            give_up(&format!("{GIVE_UP_AFTER} dispatches in a row refused"));
        }
        return Err(format!("the runtime refused the dispatch ({})", code_name(result)));
    }
    pass::encode(list, &targets, &history)?;
    drop(held);
    Ok(())
}

/// Whether a frame went by with no dispatch (a menu, a loading screen):
/// the denoiser's history is then stale.
fn frame_gap(now: u64) -> bool {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let last = LAST.swap(now, Relaxed);
    last == 0 || now > last + 1
}

fn next_frame_index() -> u32 {
    static FRAME: AtomicU32 = AtomicU32::new(0);
    FRAME.fetch_add(1, Relaxed)
}

/// `PreviousPosition - CurrentPosition`; none at a reset.
fn position_delta(position: [f32; 3], reset: bool) -> [f32; 3] {
    static LAST: Mutex<Option<[f32; 3]>> = Mutex::new(None);
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(position);
    match last {
        Some(p) if !reset => [p[0] - position[0], p[1] - position[1], p[2] - position[2]],
        _ => [0.0; 3],
    }
}

/// The motion vectors' scale into `PreviousUV - CurrentUV`: the upscaler's
/// scale takes them to pixels of motion towards the previous frame (FSR's
/// convention), divided by the render size. `LARP_RAYREGEN_MV_SCALE=x,y`
/// overrides it. The depth delta is 0: the title's vectors have none.
fn mv_scale(upscale: &Upscale) -> [f32; 3] {
    static ASKED: OnceLock<Option<[f32; 2]>> = OnceLock::new();
    let asked = ASKED.get_or_init(|| {
        let raw = std::env::var("LARP_RAYREGEN_MV_SCALE").ok()?;
        let v: Vec<f32> = raw.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        let ok = v.len() == 2 && v.iter().all(|x| x.is_finite());
        if !ok {
            tracing::warn!("LARP_RAYREGEN_MV_SCALE: {raw:?} is not x,y; the upscaler's scale is used");
        }
        ok.then(|| [v[0], v[1]])
    });
    let [x, y] = asked.unwrap_or_else(|| {
        let per = |i: usize| if upscale.render[i] > 0 { upscale.vectors_scale[i] / upscale.render[i] as f32 } else { 0.0 };
        [per(0), per(1)]
    });
    [x, y, 0.0]
}

fn flat(m: &[[f32; 4]; 4]) -> [f32; 16] {
    std::array::from_fn(|i| m[i / 4][i % 4])
}

/// The unjittered view-to-projection matrix, row-major for row vectors,
/// of a camera looking down -z (the title's: its linear depth is negative
/// ahead), from the vertical field of view in radians, the aspect and the
/// planes (an infinite far plane where the far one is past 1e7 or not
/// finite); `inverted`: depth 1 at the near plane.
fn projection(fov: f32, aspect: f32, planes: [f32; 2], inverted: bool) -> [f32; 16] {
    let ys = 1.0 / (fov * 0.5).tan();
    let xs = ys / aspect;
    let (n, f) = (planes[0].min(planes[1]), planes[0].max(planes[1]));
    let infinite = !f.is_finite() || f > 1e7;
    let (m22, m32) = match (inverted, infinite) {
        (false, false) => (f / (n - f), n * f / (n - f)),
        (false, true) => (-1.0, -n),
        (true, false) => (n / (f - n), n * f / (f - n)),
        (true, true) => (0.0, n),
    };
    [xs, 0.0, 0.0, 0.0, 0.0, ys, 0.0, 0.0, 0.0, 0.0, m22, -1.0, 0.0, 0.0, m32, 0.0]
}

/// `FfxApiReturnCodes` by name.
fn code_name(code: u32) -> String {
    match code {
        ffx::OK => "ok".to_owned(),
        ffx::ERROR => "error".to_owned(),
        ffx::UNKNOWN_DESCTYPE => "unknown description type".to_owned(),
        3 => "runtime error".to_owned(),
        4 => "no provider".to_owned(),
        ffx::PARAMETER => "bad parameter".to_owned(),
        other => format!("code {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_1_2_1() {
        assert_eq!(VERSION >> 22, 1);
        assert_eq!((VERSION >> 12) & 0x3ff, 2);
        assert_eq!(VERSION & 0xfff, 1);
    }

    /// `[x, y, z, 1] * m`, divided by w: the depth of a view-space point.
    fn depth_of(m: &[f32; 16], z: f32) -> f32 {
        let p = [0.0, 0.0, z, 1.0];
        let col = |c: usize| (0..4).map(|r| p[r] * m[r * 4 + c]).sum::<f32>();
        col(2) / col(3)
    }

    #[test]
    fn projection_puts_the_planes_at_depth_0_and_1() {
        let m = projection(1.0, 16.0 / 9.0, [0.1, 1000.0], false);
        assert!(depth_of(&m, -0.1).abs() < 1e-5);
        assert!((depth_of(&m, -1000.0) - 1.0).abs() < 1e-4);
        let r = projection(1.0, 16.0 / 9.0, [1000.0, 0.1], true);
        assert!((depth_of(&r, -0.1) - 1.0).abs() < 1e-5, "inverted: near at 1, planes in either order");
        assert!(depth_of(&r, -1000.0).abs() < 1e-4);
        let inf = projection(1.0, 1.0, [0.1, f32::MAX], true);
        assert!((depth_of(&inf, -0.1) - 1.0).abs() < 1e-5);
        assert!(depth_of(&inf, -1e9) < 1e-6);
    }

    #[test]
    fn projection_scales_by_the_vertical_field_of_view_and_aspect() {
        let m = projection(std::f32::consts::FRAC_PI_2, 2.0, [0.1, 100.0], false);
        assert!((m[5] - 1.0).abs() < 1e-6, "90 degrees vertical: y scale 1");
        assert!((m[0] - 0.5).abs() < 1e-6, "twice as wide: x scale half");
        assert_eq!(m[11], -1.0, "w is -z: the camera looks down -z");
    }

    #[test]
    fn motion_vectors_are_scaled_from_pixels_to_uv() {
        let u = Upscale {
            render: [2560, 1440],
            jitter: [0.0; 2],
            vectors_scale: [2560.0, 1440.0],
            planes: [0.1, 1000.0],
            fov: 1.0,
            reset: false,
            depth_inverted: true,
            vectors: 0,
        };
        assert_eq!(mv_scale(&u), [1.0, 1.0, 0.0]);
    }

    #[test]
    fn a_matrix_is_flattened_row_by_row() {
        let m = [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0], [9.0, 10.0, 11.0, 12.0], [13.0, 14.0, 15.0, 16.0]];
        assert_eq!(flat(&m)[..5], [1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(flat(&m)[12], 13.0, "the translation row last, as the SDK's layout example has it");
    }

    #[test]
    fn dispatch_ids_are_the_denoisers() {
        assert_eq!(DISPATCH_DENOISER, 0x0005_0041);
        assert_eq!(DISPATCH_INDIRECT_SPECULAR, 0x0005_0048);
        assert_eq!(DISPATCH_RESET | DISPATCH_NON_ENCODED_ALBEDO, 0b11);
    }

    #[test]
    fn description_types_are_the_denoiser_effects() {
        assert_eq!(CREATE_DENOISER & 0xffff_0000, 0x0005_0000);
        assert_eq!(CREATE_DENOISER & 0xffff, 0x01);
        assert_eq!(QUERY_DENOISER_GPU_MEMORY & 0xffff, 0x82);
    }
}
