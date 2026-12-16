//! AMD FSR Ray Regeneration: the FidelityFX denoiser
//! (`amd_fidelityfx_denoiser_dx12.dll`, FSR SDK 2.4.0, Ray Regeneration
//! 1.2.1), the AMD counterpart of DLSS Ray Reconstruction ([`crate::rr`]).
//!
//! Asked for by `LARP_RAYREGEN=1`. The library sits beside the FidelityFX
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
//! composed colour: it denoises each lighting signal (here: the title's
//! ray-traced reflections, its indirect specular) at render resolution,
//! before the title composes it. Wiring it into the title's reflection
//! chain is not done yet; until then [`prepare`] only says whether the
//! device can run it.

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::ffx::{self, Header};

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

/// Whether Ray Regeneration is asked for (`LARP_RAYREGEN=1`).
pub fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| env_on("LARP_RAYREGEN"))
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
    Ok(format!("{provider} runs on this device{memory} (reflections not wired yet: nothing is denoised)"))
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

    #[test]
    fn description_types_are_the_denoiser_effects() {
        assert_eq!(CREATE_DENOISER & 0xffff_0000, 0x0005_0000);
        assert_eq!(CREATE_DENOISER & 0xffff, 0x01);
        assert_eq!(QUERY_DENOISER_GPU_MEMORY & 0xffff, 0x82);
    }
}
