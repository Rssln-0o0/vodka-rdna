//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// Builds or consumes data in the title's culling chain.
    cull: bool,
    container: Vec<u8>,
    /// Cached [`Shader::is_builder_spilled`] result (#1700).
    builder_spilled: OnceLock<bool>,
    translated: OnceLock<Option<Translated>>,
    /// Pure translation without `shader_replace`, made only if D3D12 refuses a
    /// pipeline that used a shader replacement.
    unreplaced: OnceLock<Option<Translated>>,
    /// A pixel program's quad mask variant ([`Shader::quad_translated`]).
    quad: OnceLock<Option<Translated>>,
    /// Draws the title's shadows, by its program's name (`crate::cullfirst::shadow_container`).
    pub(crate) shadow: bool,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
// Containers are never let go; translated DXIL may be shed after warmup (shed_dxil).

/// What the shader table keeps in memory: containers and their bytes,
/// translations and their bytes.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
    ]
}

/// Whether translated DXIL blobs are shed once warmup finishes (default on;
/// `LARP_SHED_DXIL=0` disables). Ported from DarlingLucia `03ad2d8`.
fn shed_dxil_enabled_from(val: Option<&str>) -> bool {
    !val.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}
fn shed_dxil_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| shed_dxil_enabled_from(std::env::var("LARP_SHED_DXIL").ok().as_deref()))
}
/// Reloads translated DXIL from the on-disk shader cache for `container`.
fn reload_dxil(container: &[u8], quad: bool) -> Option<Arc<[u8]>> {
    let reloaded = if quad {
        crate::shader_cache::host_shader_quad_masked(container)
    } else {
        crate::shader_cache::host_shader(container)
    };
    match reloaded {
        Ok(host) => Some(Arc::from(host.dxil)),
        Err(e) => {
            tracing::warn!(error = %e, quad, "shader: shed DXIL could not be reloaded from shader cache");
            None
        }
    }
}
/// Drops translated DXIL bytecodes from non-replaced shaders once warmup has
/// finished, keeping `Shader::container` and binding metadata resident. Late
/// pipelines reload DXIL on demand via `Shader::dxil_bytes` without re-pinning.
/// Only sheds a slot whose reload probe returns the held bytes, so a shed
/// entry is always persisted/reproducible from the shader cache.
pub(crate) fn shed_dxil() {
    if !shed_dxil_enabled() {
        return;
    }
    let snapshot: Vec<Arc<Shader>> = {
        let guard = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|m| m.values().cloned().collect()).unwrap_or_default()
    };
    let mut count = 0u64;
    let mut freed = 0u64;
    for s in &snapshot {
        for quad in [false, true] {
            if let Some(bytes) = s.shed_dxil_if_safe(quad) {
                count += 1;
                freed += bytes;
            }
        }
        if let Some(bytes) = s.shed_unreplaced_if_safe() {
            count += 1;
            freed += bytes;
        }
    }
    if count > 0 {
        tracing::info!(count, freed_mb = format_args!("{:.1}", freed as f64 / (1024.0 * 1024.0)), "shader translations: shed DXIL blobs after warmup (reloaded from shader cache on demand)");
    }
}
/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                cull: crate::cullfirst::on() && crate::cullfirst::of_container(stage, bytes),
                container: bytes.to_vec(),
                builder_spilled: OnceLock::new(),
                translated: OnceLock::new(),
                unreplaced: OnceLock::new(),
                quad: OnceLock::new(),
                shadow: crate::cullfirst::shadow_container(bytes),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
pub(crate) struct Translated {
    pub(crate) host: larp_shader::emit::HostShader,
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]);
    /// true when its code is not known.
    pub(crate) stores_by_address: bool,
    /// Whether it can store to textures through unordered access
    /// ([`stores_images`]); true when its code is not known.
    pub(crate) stores_images: bool,
    /// A compute program's thread-group size on the console (`numthreads`;
    /// a host group runs one console group, whatever its own size).
    pub(crate) threads: Option<[u32; 3]>,
    /// Its code is a replacement's (`crate::shader_replace`), not the translation's.
    pub(crate) replaced: bool,
    /// Host DXIL bytecode; shed after warmup ([`shed_dxil`]) and reloaded from the on-disk shader cache on demand.
    dxil: Mutex<Option<Arc<[u8]>>>,
    plan: OnceLock<Arc<host::Plan>>,
}

impl Translated {
    /// Moves `host.dxil` into the sheddable slot and records its bytes in `KEPT`.
    fn store_dxil(&mut self) {
        let bytes: Arc<[u8]> = Arc::from(std::mem::take(&mut self.host.dxil));
        let len = bytes.len() as u64;
        *self.dxil.lock().unwrap_or_else(|e| e.into_inner()) = Some(bytes);
        KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        KEPT[3].fetch_add(len, std::sync::atomic::Ordering::Relaxed);
    }
    /// Returns the shared binding plan computed once for this translation.
    pub(crate) fn plan(&self) -> Arc<host::Plan> {
        Arc::clone(self.plan.get_or_init(|| Arc::new(host::Plan::of(self))))
    }
}

impl Shader {
    /// Returns whether this compute shader has a spilled user-data table
    /// (console ray-tracing structure builder), caching the result (#1700).
    pub(crate) fn is_builder_spilled(&self) -> bool {
        *self.builder_spilled.get_or_init(|| {
            use larp_shader::{Container, FourCC};
            if self.stage != "compute" {
                return false;
            }
            let Ok(c) = Container::parse(&self.container) else {
                return false;
            };
            c.part(FourCC::DXIL)
                .and_then(|part| larp_shader::native_programs(part.data).ok())
                .is_some_and(|programs| programs.iter().any(larp_shader::spill::is_spilled))
        })
    }

    /// Host DXIL for pipeline creation: held buffer, or reloaded from the shader cache once shed (without re-pinning). `fallback` mirrors `host::translation`'s unreplaced fallback selection.
    pub(crate) fn dxil_bytes(&self, quad: bool, fallback: bool) -> Option<Arc<[u8]>> {
        self.dxil_bytes_with(quad, fallback, &reload_dxil)
    }
    fn dxil_bytes_with(&self, quad: bool, fallback: bool, reload: &dyn Fn(&[u8], bool) -> Option<Arc<[u8]>>) -> Option<Arc<[u8]>> {
        let t = if quad { self.quad_translated()? } else if fallback && self.translated().is_some_and(|t| t.replaced) { self.unreplaced_translated()? } else { self.translated()? };
        if let Some(bytes) = t.dxil.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            return Some(Arc::clone(bytes));
        }
        if t.replaced || self.container.is_empty() {
            return None;
        }
        reload(&self.container, quad)
    }
    /// Sheds held DXIL when safely reloadable; returns bytes freed. Never sheds `container`.
    pub(crate) fn shed_dxil_if_safe(&self, quad: bool) -> Option<u64> {
        self.shed_dxil_if_safe_with(quad, shed_dxil_enabled(), &reload_dxil)
    }
    fn shed_dxil_if_safe_with(&self, quad: bool, enabled: bool, reload: &dyn Fn(&[u8], bool) -> Option<Arc<[u8]>>) -> Option<u64> {
        if !enabled || self.container.is_empty() {
            return None;
        }
        let slot = if quad { &self.quad } else { &self.translated };
        shed_slot(slot, &self.container, quad, reload)
    }
    pub(crate) fn shed_unreplaced_if_safe(&self) -> Option<u64> {
        self.shed_unreplaced_if_safe_with(shed_dxil_enabled(), &reload_dxil)
    }
    fn shed_unreplaced_if_safe_with(&self, enabled: bool, reload: &dyn Fn(&[u8], bool) -> Option<Arc<[u8]>>) -> Option<u64> {
        if !enabled || self.container.is_empty() {
            return None;
        }
        shed_slot(&self.unreplaced, &self.container, false, reload)
    }
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    #[inline(always)]
    pub(crate) fn translated(&self) -> Option<&Translated> {
        if let Some(t) = self.translated.get() {
            return t.as_ref();
        }
        self.translated_slow()
    }

    #[cold]
    #[inline(never)]
    fn translated_slow(&self) -> Option<&Translated> {
        timed(
            &self.translated,
            || {
                let spill_cell = (self.stage == "compute").then_some(&self.builder_spilled);
                let zone = larp_tracy::zone!("shader translation", "{} {}", self.stage, self.hash);
                let mut done = translate(&self.container, false, spill_cell);
                drop(zone);
                // A program that does not translate, with a replacement whose interface is made
                // from the console layout (`shader_replace::without_translation`).
                let mut without = false;
                if let Err(e) = &done
                    && let Some(t) = untranslated(&self.container, &self.hash, self.stage, spill_cell)
                {
                    tracing::debug!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its replacement is used without a translation"
                    );
                    done = Ok(t);
                    without = true;
                }
                // `LARP_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("LARP_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                // A program translated with screen effects left out (`shader_cache::postfx_strips`,
                // the screen effect options) keeps that translation: a replacement was written
                // from the translation with them (the composite's, 7c649c422f6208e4, has the
                // vignette and the screen gradient; the gradient left out of the local-exposure
                // grid and not of the composite shows blocks the grid's size). One that does not
                // translate and comes with its own interface (`without`) is still the
                // replacement's, as it was: there is no translation to leave them out of.
                let stripped = !without
                    && done.is_ok()
                    && crate::shader_cache::postfx_strips(&self.container).any()
                    && crate::shader_replace::has(&self.hash, self.stage);
                if stripped {
                    tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        "shader replacement not used: screen effects are left out of this program, \
                         its replacement has them; the translation without them is used"
                    );
                }
                // Our own code for the program in place of the translation's, its bindings the
                // translation's (`shader_replace`); after the save, which keeps the translator's
                // output.
                match &mut done {
                    Ok(_) if stripped => {}
                    Ok(t) => {
                        let applied = crate::shader_replace::apply(&self.hash, self.stage, &mut t.host);
                        t.replaced = applied.is_some();
                        if without && applied.is_none() {
                            done = Err("it does not translate, and its replacement was refused".to_owned());
                        }
                    }
                    Err(_) => crate::shader_replace::untranslated(&self.hash, self.stage),
                }
                if let Ok(t) = &mut done {
                    crate::halves::translated(&self.hash, self.stage, &t.host);
                    #[cfg(feature = "diagnostics")]
                    if let [made, left] = t.host.lds_meetings
                        && made + left > 0
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        LDS_MEETINGS[0].fetch_add(1, Relaxed);
                        LDS_MEETINGS[1].fetch_add(u64::from(made), Relaxed);
                        LDS_MEETINGS[2].fetch_add(u64::from(left), Relaxed);
                        tracing::debug!(
                            hash = %self.hash,
                            made,
                            left,
                            "console waves in two host waves: LDS meetings made, and left out where no LDS write lies \
                             since they met"
                        );
                    }
                    t.store_dxil();
                }
                match &done {
                    Ok(t) => tracing::trace!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader: translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its pipelines' draws are dropped"
                    ),
                }
                if let Some(e) = larp_shader::emit::live_quads_fell_back() {
                    tracing::debug!(
                        hash = %self.hash,
                        error = %e,
                        "killed lanes: leave at the kill in this program, which does not translate with them going on \
                         with their quad"
                    );
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() && self.stage == "pixel" {
                    let kills = larp_shader::emit::live_quad_kills(&self.container);
                    if kills > 0 {
                        use std::sync::atomic::Ordering::Relaxed;
                        LIVE_QUADS[0].fetch_add(1, Relaxed);
                        LIVE_QUADS[1].fetch_add(kills as u64, Relaxed);
                        tracing::trace!(hash = %self.hash, kills, "killed lanes go on with their quad");
                    }
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() {
                    use std::sync::atomic::Ordering::Relaxed;
                    for (k, n) in larp_shader::emit::lane_reads(&self.container).into_iter().enumerate() {
                        if n > 0 {
                            LANE_READS[2 * k].fetch_add(1, Relaxed);
                            LANE_READS[2 * k + 1].fetch_add(n as u64, Relaxed);
                        }
                    }
                }
                done.ok()
            },
        )
    }

    /// Pure translation of the console container without `shader_replace`,
    /// used only as a fallback if D3D12 refuses a pipeline built with a
    /// replaced shader (e.g. an incompatible third-party shader pack).
    #[inline(always)]
    pub(crate) fn unreplaced_translated(&self) -> Option<&Translated> {
        if let Some(t) = self.unreplaced.get() {
            return t.as_ref();
        }
        self.unreplaced_translated_slow()
    }

    #[cold]
    #[inline(never)]
    fn unreplaced_translated_slow(&self) -> Option<&Translated> {
        timed(&self.unreplaced, || {
            if self.container.is_empty() {
                return None;
            }
            let spill_cell = (self.stage == "compute").then_some(&self.builder_spilled);
            let zone = larp_tracy::zone!("shader translation (unreplaced fallback)", "{} {}", self.stage, self.hash);
            let done = translate(&self.container, false, spill_cell);
            drop(zone);
            match done {
                Ok(mut t) => { t.store_dxil(); Some(t) },
                Err(e) => {
                    tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: unreplaced fallback does not translate"
                    );
                    None
                }
            }
        })
    }

    /// A pixel program's quad mask variant, made on first use: its translation
    /// that begins by killing the pixels the draw's quad sample mask leaves out
    /// and is depth-tested after it runs
    /// (`larp_shader::emit::translate_quad_masked`). None for other stages, for
    /// a program that does not translate, and for one whose code is a
    /// replacement's (a replacement has no variant): its draws with a quad
    /// sample mask are drawn whole. Each is said once.
    #[inline(always)]
    pub(crate) fn quad_translated(&self) -> Option<&Translated> {
        if let Some(t) = self.quad.get() {
            return t.as_ref();
        }
        self.quad_translated_slow()
    }

    #[cold]
    #[inline(never)]
    fn quad_translated_slow(&self) -> Option<&Translated> {
        timed(
            &self.quad,
            || {
                if self.stage != "pixel" || self.translated()?.replaced {
                    if self.stage == "pixel" {
                        tracing::warn!(
                            hash = %self.hash,
                            "quad mask variant: none for a replaced pixel program, its draws with a quad sample \
                             mask are drawn whole"
                        );
                    }
                    return None;
                }
                let zone = larp_tracy::zone!("shader translation (quad mask variant)", "{}", self.hash);
                let done = translate(&self.container, true, None);
                drop(zone);
                match done {
                    Ok(mut t) => { t.store_dxil();
                        let first = depth_first(&self.container);
                        let stores = t.stores || t.stores_images;
                        tracing::trace!(
                            hash = %self.hash,
                            depth_tested_first_on_the_console = first,
                            stores,
                            "quad mask variant: translated"
                        );
                        #[cfg(feature = "diagnostics")]
                        crate::draw::quad_variant_translated(first, stores);
                        Some(t)
                    }
                    Err(e) => {
                        tracing::warn!(
                            hash = %self.hash,
                            error = %e,
                            "quad mask variant: does not translate, draws with a quad sample mask are drawn whole"
                        );
                        None
                    }
                }
            },
        )
    }
}

/// Sheds one translation slot's DXIL only when `reload` reproduces the held bytes (persisted in the shader cache). Never touches the container.
fn shed_slot(slot: &OnceLock<Option<Translated>>, container: &[u8], quad: bool, reload: &dyn Fn(&[u8], bool) -> Option<Arc<[u8]>>) -> Option<u64> {
    let t = slot.get()?.as_ref()?;
    if t.replaced {
        return None;
    }
    let held = t.dxil.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    if reload(container, quad).as_deref() != Some(&held[..]) {
        return None;
    }
    let taken = t.dxil.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    let len = taken.len() as u64;
    KEPT[2].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    KEPT[3].fetch_sub(len, std::sync::atomic::Ordering::Relaxed);
    Some(len)
}
/// The time taken to have a shader's translation (or its quad mask
/// variant's), in ns since the start: by the thread that made it (with the
/// cache's read and the console program's parse; a variant's includes its
/// program's translation where that was made for it), and by threads that
/// waited for another's to be made. Read by the "host pipelines: all made" line.
pub(crate) static TRANSLATION_NS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `cell`'s translation, made by `init` on first use, its time counted in
/// [`TRANSLATION_NS`] unless it was there already.
fn timed(cell: &OnceLock<Option<Translated>>, init: impl FnOnce() -> Option<Translated>) -> Option<&Translated> {
    if let Some(t) = cell.get() {
        return t.as_ref();
    }
    let began = std::time::Instant::now();
    let mut made_here = false;
    let t = cell.get_or_init(|| {
        made_here = true;
        init()
    });
    let ns = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
    TRANSLATION_NS[usize::from(!made_here)].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    t.as_ref()
}

/// Whether the console depth-tests the pixel program of `container` before it
/// runs (its depth control's test-before-the-program bit, 12, with no depth,
/// stencil or coverage export, bits 0 to 2 and 8). For the diagnostics'
/// counts: the translation declares such a program early depth and stencil
/// to the host unless its outputs' kinds forbid it (`larp_shader`
/// `lower::early_depth`), and its quad mask variant does not.
fn depth_first(container: &[u8]) -> bool {
    use larp_shader::{Container, FourCC, HwStage, native::StageIo};
    let Some(programs) = Container::parse(container)
        .ok()
        .and_then(|c| larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok())
    else {
        return false;
    };
    programs.iter().any(|p| {
        matches!((p.stage, &p.io), (HwStage::Ps, StageIo::Ps { db_shader_control, .. })
            if db_shader_control & 1 << 12 != 0 && db_shader_control & (0b111 | 1 << 8) == 0)
    })
}

/// The pixel stage of the quad mask variant of a pipeline that has none, for
/// its first stage `first` (`larp_shader::emit::quad_mask_ps`): it reads
/// nothing of the title's and stores nothing.
pub(crate) fn quad_mask_stage(first: &Shader) -> Option<Arc<Shader>> {
    let first_dxil = first.dxil_bytes(false, false)?;
    let mut host = match larp_shader::emit::quad_mask_ps(&first_dxil) {
        Ok(host) => host,
        Err(e) => {
            tracing::warn!(first = %first.hash, error = %e, "quad mask variant: no pixel stage made");
            return None;
        }
    };
    let dxil = Arc::from(std::mem::take(&mut host.dxil));
    let translated = OnceLock::new();
    let _ = translated.set(Some(Translated {
        host,
        used: Vec::new(),
        stores: false,
        stores_by_address: false,
        stores_images: false,
        threads: None,
        replaced: false,
        dxil: Mutex::new(Some(dxil)),
        plan: OnceLock::new(),
    }));
    Some(Arc::new(Shader {
        stage: "pixel",
        // (not a program's hash: nothing is found by it)
        hash: format!("{}-quad-mask", first.hash),
        cull: false,
        container: Vec::new(),
        builder_spilled: OnceLock::new(),
        translated,
        unreplaced: OnceLock::new(),
        quad: OnceLock::new(),
        shadow: first.shadow,
    }))
}

/// For a program that does not translate, what its replacement binds when
/// the folder has one with an interface (`shader_replace::without_translation`),
/// and the console resources its code reads, as [`translate`] gives them.
fn untranslated(
    container: &[u8],
    hash: &str,
    stage: &str,
    builder_spilled: Option<&OnceLock<bool>>,
) -> Option<Translated> {
    use larp_shader::{Container, FourCC};
    let c = Container::parse(container).ok()?;
    let programs = larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok()?;
    if let Some(cell) = builder_spilled {
        let _ = cell.set(programs.iter().any(larp_shader::spill::is_spilled));
    }
    use larp_shader::HwStage;
    let native = programs.iter().find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs))?;
    let host = crate::shader_replace::without_translation(hash, stage, native)?;
    Some(native_half(host, programs))
}

/// The translation of `container`, or with `quad_masked` its quad mask variant
/// (`larp_shader::emit::translate_quad_masked`).
fn translate(
    container: &[u8],
    quad_masked: bool,
    builder_spilled: Option<&OnceLock<bool>>,
) -> Result<Translated, String> {
    use larp_shader::{Container, FourCC};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL) {
        Some(part) => larp_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    if let Some(cell) = builder_spilled {
        let _ = cell.set(programs.iter().any(larp_shader::spill::is_spilled));
    }
    let host = if quad_masked {
        crate::shader_cache::host_shader_quad_masked(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    Ok(native_half(host, programs))
}

/// [`Translated`] of `host` and the console programs of its container.
fn native_half(host: larp_shader::emit::HostShader, programs: Vec<larp_shader::NativeProgram>) -> Translated {
    use larp_shader::HwStage;
    let (mut stores, mut stores_by_address, mut stores_images) = if programs.is_empty() {
        (true, true, true)
    } else {
        (false, false, false)
    };
    for program in &programs {
        if stores && stores_by_address && stores_images {
            break;
        }
        let (s, a, i) = store_flags(program);
        stores |= s;
        stores_by_address |= a;
        stores_images |= i;
    }
    let threads = programs.iter().find_map(|p| match p.io {
        larp_shader::native::StageIo::Cs(cs) => Some(cs.threads),
        _ => None,
    });
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    Translated { host, used, stores, stores_by_address, stores_images, threads, replaced: false, dxil: Mutex::new(None), plan: OnceLock::new() }
}

/// The console's ray-tracing structure builder (`XboxBvhBuilder.dll`; its programs are the
/// ones with a spilled user-data table) never runs: its calls are answered by host structures
/// (`crate::bvh`), so its stages are dispatched only when those calls are not hooked. Its
/// pipelines are created by the DLL as any other; none gets a host pipeline, and a dispatch of
/// one is dropped (`draw.rs`).
/// Whether `shaders` are a pipeline of the structure builder.
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    let [shader] = shaders else { return false };
    shader.is_builder_spilled()
}

/// Whether the title's pipeline `this` is one of the structure builder's.
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// Classifies a console program's store capabilities in a single GFX10 decode pass (#1700):
/// `(stores, stores_by_address, stores_images)`. Unknown/undecodable programs or indirect
/// jumps fail closed (`true`). Scratch stores never count as buffer or address stores.
fn store_flags(program: &larp_shader::NativeProgram) -> (bool, bool, bool) {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return (true, true, true);
    };
    let (mut stores, mut by_address, mut images) = (false, false, false);
    for i in &code {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf | Encoding::Mtbuf => {
                if name.is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")) {
                    stores = true;
                }
            }
            Encoding::Smem | Encoding::Flat | Encoding::Global => {
                if name.is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")) {
                    stores = true;
                    by_address = true;
                }
            }
            Encoding::Mimg => {
                if name.is_none_or(|n| n.contains("store") || n.contains("atomic")) {
                    images = true;
                }
            }
            Encoding::Sop1 => {
                if name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")) {
                    stores = true;
                    by_address = true;
                }
            }
            _ => {}
        }
        if stores && by_address && images {
            break;
        }
    }
    (stores, by_address, images)
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    host: Arc<make::Pending>,
    /// Its quad mask variant's ([`quad_pipeline`]): the one queued at the
    /// start if the list had it (`make::listed`), else queued when a draw
    /// first asks for it.
    quad: OnceLock<Arc<make::Pending>>,
    /// One of the ray-tracing structure builder's ([`of_builder`]): never made nor run.
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::trace!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "pipeline: first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// Non-blocking peek of a title pipeline's host pipeline for read-only draw
/// probes so they never queue or trigger a pipeline wait before `prepare`.
pub(crate) fn peek_host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::peek(&pipeline(this).host)
}

/// The quad mask variant of a title pipeline's host pipeline: its pixel
/// program's variant in place of the program (`Shader::quad_translated`), or a
/// pixel stage that kills by the mask where it has none, and the sample mask
/// all enabled (the quad mask takes the pipeline's place). Queued on first use;
/// `None` while it is being made, or if it cannot be made.
pub(crate) fn quad_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    make::ready(p.quad.get_or_init(|| make::shared(make::Pending::quad_of(&p.host))))
}

/// Host pipelines queued and not made yet.
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Host pipelines, for the performance panel: made (compiled by the
/// driver) and loaded from the library since the start; being made now (our
/// translation and the driver's compile), and queued and not made yet.
pub(crate) fn host_counts() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [blobs::MADE.load(Relaxed), blobs::LOADED.load(Relaxed), make::making_now(), make::waiting()]
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(feature = "diagnostics")]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "LARP_SKIP_PIPELINES: expects 16-digit shader hashes, this one is ignored"
                );
                None
            }
        })
        .collect()
}

fn skipped_shader(shaders: &[Arc<Shader>]) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("LARP_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() || shaders.iter().any(|shader| shader.cull) {
        return None;
    }
    shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(&pipeline(this).shaders).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(&p.shaders)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| {
                let why = make::missing(&p.host);
                if why.as_deref() == Some("being made") {
                    make::note_dropped(&p.host);
                }
                why
            })
    };
    if let Some(why) = why {
        note_why_of(this, why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why(why: String) {
    note_why_of(std::ptr::null_mut(), why);
}

/// [`note_why`] for a draw or dispatch of `this`: its listing line names
/// the pipeline's programs (and whether they are the structure builder's).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why_of(this: This, why: String) {
    crate::capture::op(0, || {
        let mut line = format!("DROPPED {why}");
        if !this.is_null() {
            let p = pipeline(this);
            for shader in &p.shaders {
                line.push_str(" | ");
                line.push_str(&shader.hash);
                if p.builder {
                    line.push_str(" (the structure builder's)");
                }
            }
        }
        line
    });
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Box<host::GraphicsState>>,
    mut record: created::Record,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline: created");
    let host = make::Pending::new(shaders.clone(), graphics);
    let builder = of_builder(&shaders);
    // The structure builder's are never made; every other is queued for
    // the workers now, and listed for the next start.
    let host = if builder || shaders.is_empty() {
        Arc::new(host)
    } else {
        for s in &shaders {
            record.shader(s);
        }
        created::note(host.key(), &record, &shaders);
        make::created(host)
    };
    let quad = OnceLock::new();
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        host,
        quad,
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(shaders, None, created::Record::new(false), iid, out)
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        None,
        created::Record::new(false),
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    let mut graphics = host::GraphicsState::default();
    let mut record = created::Record::new(true);
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject: of unknown size, the rest of the description is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8 (may be unaligned; larp #5473).
            let code = unsafe { desc.stream.add(at + 8).cast::<Bytecode>().read_unaligned() };
            shaders.extend(copy(stage, &code));
        }
        // SAFETY: a whole subobject of this kind, `size` bytes, lies at `at`.
        unsafe {
            if graphics.read(kind, desc.stream.add(at)) {
                record.subobject(kind, desc.stream.add(at), size);
            }
        }
        at += size;
    }
    hand_out(shaders, Some(Box::new(graphics)), record, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

mod blobs;
mod created;
pub(crate) mod host;
pub(crate) mod samplers;
mod make;
mod manifest;

/// Has the blobs' writer append to the lists of the title's creations
/// (`blobs::save_soon`); called by the host's sweep.
pub(crate) fn save_lists_soon() {
    blobs::save_soon();
}

/// The pipelines' part of the report when the host device is removed
/// (`blobs::removal_note`).
pub(crate) fn removal_note() -> String {
    blobs::removal_note()
}

/// `dump` prints every thread's stack (`larp_loader::dump_stacks`); the
/// stall observer calls it once a run, at its second report of a stall
/// (`crate::stall`).
pub fn stacks_at_stall(dump: fn()) {
    crate::stall::stacks_with(dump);
}

/// Keeps compiled host pipelines, and the list of the pipelines the title
/// creates, in `dir` (a folder of the cache) across runs. A cache with no
/// list takes the one a release ships (`created::adopt_shipped`).
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    let adopted = created::adopt_shipped(&dir);
    if !adopted.is_empty() {
        tracing::info!(files = ?adopted, dir = %dir.display(), "pipelines: the shipped list of the title's creations is taken into the cache");
    }
    blobs::use_pipeline_cache(dir);
}

/// The container hashes the list of the title's creations in `dir` names
/// and its store lacks (`created::wanted_containers`): for
/// `prepare-shaders` to find in the user's own game files.
pub fn listed_containers_wanted(dir: &std::path::Path) -> std::collections::HashSet<String> {
    created::wanted_containers(dir)
}

/// Stores containers found in the user's game files beside the list in
/// `dir` (`created::store_containers`), by their hash as logged.
pub fn store_listed_containers(dir: &std::path::Path, containers: &[(String, Vec<u8>)]) -> std::io::Result<()> {
    created::store_containers(dir, containers)
}

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`):
/// while the title's threads wait for pipelines it is fed ([`make`]).
pub fn feed_watchdog_at(at: usize) {
    make::feed_watchdog_at(at);
}

// Set once, before title code starts, only for builds with a verified loading
// barrier. An unknown build or a failed hook retains the original menu hold.
static PHASE_WAIT_INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `LARP_MENU_INPUT_HOLD=1` keeps the original menu hold even with a
/// working loading barrier. Read once; runtime-only (`manifest::RUNTIME_ONLY`).
fn menu_input_hold_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| hold_requested(std::env::var("LARP_MENU_INPUT_HOLD").ok().as_deref()))
}

fn hold_requested(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

/// Records that the render-phase loading barrier is in place, so the menu
/// no longer has to be held. Returns whether menu input is now allowed
/// during startup (false with `LARP_MENU_INPUT_HOLD`).
pub fn render_phase_wait_installed() -> bool {
    if menu_input_hold_forced() {
        return false;
    }
    PHASE_WAIT_INSTALLED.store(true, std::sync::atomic::Ordering::Release);
    true
}

fn gate_menu_input(startup: bool, phase_wait_installed: bool) -> bool {
    startup && !phase_wait_installed
}

/// All keyboard, controller and mouse paths consult the same gate. Background
/// compilation still uses its full startup worker pool until the queue drains.
pub fn holding_input() -> bool {
    gate_menu_input(make::startup_active(), PHASE_WAIT_INSTALLED.load(std::sync::atomic::Ordering::Acquire))
}

pub(crate) fn startup_active() -> bool {
    make::startup_active()
}

#[cfg(test)]
mod menu_input_tests {
    use super::*;

    #[test]
    fn only_a_working_render_phase_barrier_allows_input_during_startup() {
        assert!(gate_menu_input(true, false));
        assert!(!gate_menu_input(true, true));
        for installed in [false, true] {
            assert!(!gate_menu_input(false, installed));
        }
    }

    #[test]
    fn the_menu_input_hold_opt_out_reads_common_truthy_values() {
        for on in ["1", "on", "TRUE", " yes "] {
            assert!(hold_requested(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("off"), Some("no")] {
            assert!(!hold_requested(off), "{off:?}");
        }
    }
}

/// Holds the calling title thread until every queued pipeline is made
/// (`make::wait_until_all_made`).
pub fn wait_until_all_made() {
    make::wait_until_all_made();
}

/// How many of `max` threads compiling host pipelines may compile at once
/// with the configured memory throttle (`make::effective_compile_slots`):
/// staged mode uses the lower of free physical RAM and commit headroom,
/// legacy mode uses commit headroom, and `LARP_PIPELINE_MEMORY_THROTTLE=0`
/// leaves the requested pool intact.
pub fn compile_slots(max: usize) -> usize {
    make::effective_compile_slots(max, make::avail_memory_headroom())
}

/// Whether the program `hash` (16 hex digits) is one a run leaves out on this
/// host because the driver's compiler crashes on it (`make::left_out_on_amd`):
/// an offline warm of the cache leaves it out too.
pub fn left_out_on_amd(hash: &str) -> bool {
    make::left_out_on_amd(hash)
}

/// Before the host device is made (`blobs::prepare_host`).
pub(crate) fn prepare_host() {
    blobs::prepare_host();
}

/// At the end of a run: the pipelines' blobs still queued are written
/// (`blobs::end`), and the title's creations the lists on disk lack
/// (`created::save`).
pub fn save_pipeline_cache() {
    crate::shader_cache::flush();
    blobs::end();
    blobs::save_created();
}

/// The diagnostics report's line of the pipeline blobs (`blobs::report`).
#[cfg(feature = "diagnostics")]
pub(crate) fn blobs_report() {
    blobs::report();
}

/// Pixel programs translated (or taken from the cache) whose killed lanes go on with their
/// quad, and their kills (`larp_shader::emit::live_quad_kills`).
#[cfg(feature = "diagnostics")]
static LIVE_QUADS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Compute programs translated (or taken from the cache), not replaced, whose console waves run
/// as two host waves that meet around their LDS accesses, with their meetings made and left out
/// (`larp_shader::emit::HostShader::lds_meetings`).
#[cfg(feature = "diagnostics")]
static LDS_MEETINGS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The diagnostics report's line of [`LDS_MEETINGS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lds_meetings_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "compute programs whose console waves are two host waves meeting around their LDS accesses: {} \
         translated since the start, {} meetings made in them and {} left out where no LDS write lies since \
         they met (each named in a line \"console waves in two host waves\")",
        LDS_MEETINGS[0].load(Relaxed),
        LDS_MEETINGS[1].load(Relaxed),
        LDS_MEETINGS[2].load(Relaxed)
    );
}

/// Programs translated (or taken from the cache) that read other lanes as the console's lanes, and
/// those instructions, by kind (`larp_shader::emit::lane_reads`): pixel reads within a quad,
/// compute samples with implicit derivatives, `ds_bpermute_b32` in a compute wave of 64.
#[cfg(feature = "diagnostics")]
static LANE_READS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The diagnostics report's line of [`LANE_READS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lane_reads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    let n = |k: usize| LANE_READS[k].load(Relaxed);
    tracing::debug!(
        "cross-lane reads as the console's, translated since the start: pixel programs reading within their \
         quads through quad operations (helper lanes included) {} ({} reads); compute programs sampling by \
         gradients from their quads {} ({} samples); compute programs permuting within each half of a wave of \
         64 {} ({} permutes)",
        n(0),
        n(1),
        n(2),
        n(3),
        n(4),
        n(5)
    );
}

/// The diagnostics report's line of [`LIVE_QUADS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn live_quads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "pixel programs whose killed lanes go on with their quad (structure::live_quad_sources): {} \
         translated since the start, {} kills in them (each named in a line \"killed lanes go on \
         with their quad\")",
        LIVE_QUADS[0].load(Relaxed),
        LIVE_QUADS[1].load(Relaxed)
    );
}
#[cfg(test)]
mod shed_tests {
    use super::*;
    // Ported from DarlingLucia 03ad2d8 (LARP_SHED_DXIL).
    fn host_shader(dxil: Vec<u8>) -> larp_shader::emit::HostShader {
        larp_shader::emit::HostShader { stage: larp_shader::HwStage::Ps, dxil, user_data: Vec::new(), samplers: Vec::new(), static_samplers: Vec::new(), root_cbvs: Vec::new(), root_srvs: Vec::new(), root_uavs: Vec::new(), root_indexed_views: Vec::new(), half_views: Vec::new(), half_accesses: 0, lds_meetings: [0; 2], constant_reads: Vec::new(), slot_views: Vec::new() }
    }
    fn translated(dxil: Vec<u8>, replaced: bool) -> Translated {
        let mut t = Translated { host: host_shader(dxil), used: Vec::new(), stores: false, stores_by_address: false, stores_images: false, threads: None, replaced, dxil: Mutex::new(None), plan: OnceLock::new() };
        t.store_dxil();
        t
    }
    fn shader(stage: &'static str, container: &[u8], normal: Option<Translated>, quad: Option<Translated>) -> Shader {
        let translated = OnceLock::new();
        let _ = translated.set(normal);
        let quad_lock = OnceLock::new();
        let _ = quad_lock.set(quad);
        Shader { stage, hash: "0123456789abcdef".to_owned(), cull: false, container: container.to_vec(), builder_spilled: OnceLock::new(), translated, unreplaced: OnceLock::new(), quad: quad_lock, shadow: false }
    }
    fn rebalance(t: &Translated) {
        if let Some(bytes) = t.dxil.lock().unwrap().take() {
            KEPT[2].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[3].fetch_sub(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
    #[test]
    fn shed_dxil_flag_parser_defaults_on_and_accepts_off_values() {
        assert!(shed_dxil_enabled_from(None));
        assert!(shed_dxil_enabled_from(Some("1")));
        assert!(shed_dxil_enabled_from(Some("true")));
        assert!(!shed_dxil_enabled_from(Some("0")));
        assert!(!shed_dxil_enabled_from(Some("off")));
        assert!(!shed_dxil_enabled_from(Some(" FALSE ")));
    }
    #[test]
    fn store_dxil_moves_host_dxil_into_sheddable_slot() {
        let mut t = Translated { host: host_shader(vec![1, 2, 3, 4]), used: Vec::new(), stores: false, stores_by_address: false, stores_images: false, threads: None, replaced: false, dxil: Mutex::new(None), plan: OnceLock::new() };
        let before = kept();
        t.store_dxil();
        assert!(t.host.dxil.is_empty());
        assert_eq!(t.dxil.lock().unwrap().as_deref(), Some(&[1u8, 2, 3, 4][..]));
        let after = kept();
        assert!(after[2] > before[2]);
        assert!(after[3] >= before[3] + 4);
        rebalance(&t);
    }
    #[test]
    fn shed_and_reload_round_trip_normal_and_quad_masked() {
        let s = shader("pixel", b"fake-container-normal", Some(translated(vec![1, 2, 3, 4], false)), None);
        let reload = |_: &[u8], quad: bool| {
            assert!(!quad);
            Some(Arc::from(&[1u8, 2, 3, 4][..]))
        };
        assert_eq!(s.shed_dxil_if_safe_with(false, true, &reload), Some(4));
        assert_eq!(s.container, b"fake-container-normal".to_vec(), "container must never be shed");
        assert!(s.translated().unwrap().dxil.lock().unwrap().is_none());
        assert_eq!(s.dxil_bytes_with(false, false, &reload).as_deref(), Some(&[1u8, 2, 3, 4][..]));
        assert!(s.translated().unwrap().dxil.lock().unwrap().is_none(), "reload must not re-pin");
        let q = shader("pixel", b"fake-container-quad", None, Some(translated(vec![5, 6, 7], false)));
        let reload_q = |_: &[u8], quad: bool| {
            assert!(quad);
            Some(Arc::from(&[5u8, 6, 7][..]))
        };
        assert_eq!(q.shed_dxil_if_safe_with(true, true, &reload_q), Some(3));
        assert_eq!(q.container, b"fake-container-quad".to_vec(), "container must never be shed");
        assert_eq!(q.dxil_bytes_with(true, false, &reload_q).as_deref(), Some(&[5u8, 6, 7][..]));
        assert!(q.quad_translated().unwrap().dxil.lock().unwrap().is_none(), "reload must not re-pin");
    }
    #[test]
    fn shed_dxil_opt_out_replaced_and_unpersisted_are_not_shed() {
        let reload = |_: &[u8], _: bool| Some(Arc::from(&[1u8, 2][..]));
        let s = shader("pixel", b"fake-container-optout", Some(translated(vec![1, 2], false)), None);
        assert_eq!(s.shed_dxil_if_safe_with(false, false, &reload), None);
        assert!(s.translated().unwrap().dxil.lock().unwrap().is_some());
        rebalance(s.translated().unwrap());
        let r = shader("pixel", b"fake-container-replaced", Some(translated(vec![1, 2], true)), None);
        assert_eq!(r.shed_dxil_if_safe_with(false, true, &reload), None);
        assert!(r.translated().unwrap().dxil.lock().unwrap().is_some());
        rebalance(r.translated().unwrap());
        let u = shader("pixel", b"fake-container-unpersisted", Some(translated(vec![9, 9], false)), None);
        assert_eq!(u.shed_dxil_if_safe_with(false, true, &reload), None);
        assert!(u.translated().unwrap().dxil.lock().unwrap().is_some());
        rebalance(u.translated().unwrap());
    }
}

pub use make::set_glass_safe_device;
