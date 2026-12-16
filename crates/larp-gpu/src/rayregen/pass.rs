//! The two compute passes around FSR Ray Regeneration's dispatch
//! ([`super`]), and the textures they write:
//! - before it, `pack`: the title's reflection radiance (its spatial
//!   filter's full-resolution output, `R11G11B10`) and the half-resolution
//!   hit distance into the denoiser's indirect specular signal (`RGBA16F`,
//!   radiance in RGB, hit distance in A), and the world normals with linear
//!   roughness of the Ray Reconstruction guides ([`crate::rr::denoiser_guides`])
//!   into the denoiser's normals (`RGBA16F`: octahedral RG in `[0, 1]`,
//!   linear roughness in B, material type 0 in A), as the SDK's
//!   `denoising.md` asks (5.3, 5.4);
//! - after it, `encode`: the denoised radiance into the title's reflection
//!   history (`R32_UINT` holding `RGB9E5`, what the title's temporal resolve
//!   writes and its composition reads), in place of the title's own.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::barriers::{Texture, record_textures, srv_to_uav_around};
use crate::host::HostList;

const GROUP: u32 = 8;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0, numDescriptors=3), UAV(u0, numDescriptors=2))"
cbuffer Constants : register(b0) {
    uint width;
    uint height;
    uint has_hit;
    uint unused;
};

#if ENCODE

Texture2D<float4> denoised_in : register(t0);
RWTexture2D<uint> history_out : register(u0);

// DXGI_FORMAT_R9G9B9E5_SHAREDEXP's packing (D3D's float rules, section
// 3.2.2): 9-bit mantissas, a 5-bit exponent of bias 15 shared by the three.
uint rgb9e5(float3 c) {
    const float largest = 65408.0;
    c = clamp(c, 0.0, largest);
    float most = max(c.r, max(c.g, c.b));
    int e = max(-16, (int)floor(log2(max(most, 1e-30)))) + 1;
    float step = exp2((float)(e - 9));
    if ((uint)floor(most / step + 0.5) == 512u) {
        e += 1;
        step *= 2.0;
    }
    uint3 q = min((uint3)floor(c / step + 0.5), 511u);
    return q.r | (q.g << 9) | (q.b << 18) | ((uint)(e + 15) << 27);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    float3 c = denoised_in[id.xy].rgb;
    history_out[id.xy] = rgb9e5(all(isfinite(c)) ? c : float3(0.0, 0.0, 0.0));
}

#else

Texture2D<float3> radiance_in : register(t0);
Texture2D<float> hit_in : register(t1);
Texture2D<float4> normals_in : register(t2);
RWTexture2D<float4> signal_out : register(u0);
RWTexture2D<float4> normals_out : register(u1);

// denoising.md 5.3.1, NormalToOctahedronUv.
float2 octahedral(float3 n) {
    n.xy /= abs(n.x) + abs(n.y) + abs(n.z);
    float2 k = float2(n.x >= 0.0 ? 1.0 : -1.0, n.y >= 0.0 ? 1.0 : -1.0);
    if (n.z < 0.0) {
        n.xy = (1.0 - abs(n.yx)) * k;
    }
    return n.xy * 0.5 + 0.5;
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    float3 radiance = radiance_in[id.xy];
    radiance = all(isfinite(radiance)) ? max(radiance, 0.0) : float3(0.0, 0.0, 0.0);
    float hit = 0.0;
    if (has_hit != 0u) {
        uint2 size;
        hit_in.GetDimensions(size.x, size.y);
        hit = hit_in[min(id.xy * size / uint2(width, height), size - 1)];
        hit = isfinite(hit) ? clamp(hit, 0.0, 65504.0) : 0.0;
    }
    signal_out[id.xy] = float4(radiance, hit);
    float4 guide = normals_in[id.xy];
    float3 n = guide.xyz;
    float length_squared = dot(n, n);
    n = length_squared > 1e-12 ? n * rsqrt(length_squared) : float3(0.0, 0.0, 1.0);
    normals_out[id.xy] = float4(octahedral(n), saturate(guide.w), 0.0);
}

#endif
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Program {
    Pack,
    Encode,
}

impl Program {
    fn source(self) -> String {
        format!("#define ENCODE {}\n{SOURCE}", u32::from(self == Program::Encode))
    }
}

struct Made {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are free-threaded.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

fn compile(device: &ID3D12Device, program: Program) -> Result<Made, String> {
    let code = crate::host::compile(&program.source(), windows::core::s!("main"), windows::core::s!("cs_5_1"))
        .map_err(|e| format!("HLSL compile of {program:?}: {e}"))?;
    // SAFETY: a compiled DXBC blob holding `[RootSignature(RS)]`.
    unsafe {
        let root: ID3D12RootSignature =
            device.CreateRootSignature(0, &code).map_err(|e| format!("CreateRootSignature: {e}"))?;
        let pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
            .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
        Ok(Made { root, pso })
    }
}

fn made(device: &ID3D12Device, program: Program) -> Result<&'static Made, String> {
    static PACK: OnceLock<Result<Made, String>> = OnceLock::new();
    static ENCODE: OnceLock<Result<Made, String>> = OnceLock::new();
    let cell = match program {
        Program::Pack => &PACK,
        Program::Encode => &ENCODE,
    };
    cell.get_or_init(|| compile(device, program)).as_ref().map_err(Clone::clone)
}

/// The textures of one render size: the signal the denoiser reads, its
/// normals, and its output.
#[derive(Clone)]
pub(super) struct Targets {
    pub size: [u32; 2],
    pub signal: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub denoised: ID3D12Resource,
}

struct HeldTargets(Option<Targets>);
// SAFETY: D3D12 resources are free-threaded; reached under `TARGETS`' lock.
unsafe impl Send for HeldTargets {}
static TARGETS: Mutex<HeldTargets> = Mutex::new(HeldTargets(None));

const DEFAULT_HEAP: D3D12_HEAP_PROPERTIES = D3D12_HEAP_PROPERTIES {
    Type: D3D12_HEAP_TYPE_DEFAULT,
    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
    MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
    CreationNodeMask: 0,
    VisibleNodeMask: 0,
};

/// A texture of ours in `LAYOUT_SHADER_RESOURCE`, counted in the memory
/// account until it is destroyed.
fn create_texture(device: &ID3D12Device, size: [u32; 2]) -> windows::core::Result<ID3D12Resource> {
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: a committed texture made in `D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE`.
    unsafe {
        device.CreateCommittedResource(
            &DEFAULT_HEAP,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
            None,
            &mut texture,
        )?;
    }
    let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    crate::hostmem::committed(crate::hostmem::Pool::RayReconstruction, &DEFAULT_HEAP, &texture);
    Ok(texture)
}

/// This size's targets, made where the size changed (the old size's go
/// first: the card need not hold both).
pub(super) fn targets(size: [u32; 2]) -> Result<Targets, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let mut held = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = held.0.as_ref().filter(|t| t.size == size) {
        return Ok(t.clone());
    }
    held.0 = None;
    let make = || create_texture(&host.device, size).map_err(|e| format!("{}x{} denoiser texture: {e}", size[0], size[1]));
    let t = Targets { size, signal: make()?, normals: make()?, denoised: make()? };
    tracing::info!(size = format_args!("{}x{}", size[0], size[1]), "FSR Ray Regeneration: its textures made");
    held.0 = Some(t.clone());
    Ok(t)
}

pub(super) fn release_targets() {
    let t = TARGETS.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    drop(t);
}

/// The views of one pass: three shader resource views and two unordered.
const VIEWS: u32 = 5;

/// A shader-visible heap of one pass's views, set on `list` and kept by it
/// until it has run.
fn views(
    list: &HostList,
    device: &ID3D12Device,
    reads: [Option<(&ID3D12Resource, DXGI_FORMAT)>; 3],
    writes: [Option<(&ID3D12Resource, DXGI_FORMAT)>; 2],
) -> Result<D3D12_GPU_DESCRIPTOR_HANDLE, String> {
    // SAFETY: a plain shader-visible heap, then views of live resources into it.
    unsafe {
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
            .map_err(|e| format!("denoiser pass views: {e}"))?;
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * step };
        for (i, read) in reads.iter().enumerate() {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: read.map_or(DXGI_FORMAT_R32_FLOAT, |r| r.1),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
            };
            device.CreateShaderResourceView(read.map(|r| r.0), Some(&desc), at(i));
        }
        for (i, write) in writes.iter().enumerate() {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: write.map_or(FORMAT, |w| w.1),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
            };
            device.CreateUnorderedAccessView(write.map(|w| w.0), None, Some(&desc), at(3 + i));
        }
        list.keep(&heap);
        list.list.SetDescriptorHeaps(&[Some(heap.clone())]);
        Ok(heap.GetGPUDescriptorHandleForHeapStart())
    }
}

fn run(list: &HostList, made: &Made, table: D3D12_GPU_DESCRIPTOR_HANDLE, size: [u32; 2], has_hit: bool) {
    let words = [size[0], size[1], u32::from(has_hit), 0];
    list.note_gpu_work();
    // SAFETY: an open host list, our heap set, a compiled root signature and pipeline.
    unsafe {
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(&made.pso);
        list.list.SetComputeRoot32BitConstants(0, 4, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table);
        list.list.Dispatch(size[0].div_ceil(GROUP), size[1].div_ceil(GROUP), 1);
    }
}

/// What `pack` reads: the title's reflection radiance, the
/// half-resolution hit distance (where noted) and the guides' normals.
pub(super) struct PackInputs<'a> {
    pub radiance: &'a ID3D12Resource,
    pub hit: Option<&'a ID3D12Resource>,
    pub normals: &'a ID3D12Resource,
}

/// Records `pack` into `list`: the denoiser's signal and normals in
/// `targets`, left in `LAYOUT_SHADER_RESOURCE`.
pub(super) fn pack(list: &HostList, targets: &Targets, inputs: &PackInputs<'_>) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let made = made(&host.device, Program::Pack)?;
    // SAFETY: live resources.
    let format = |t: &ID3D12Resource| unsafe { t.GetDesc() }.Format;
    let table = views(
        list,
        &host.device,
        [
            Some((inputs.radiance, format(inputs.radiance))),
            inputs.hit.map(|h| (h, format(h))),
            Some((inputs.normals, FORMAT)),
        ],
        [Some((&targets.signal, FORMAT)), Some((&targets.normals, FORMAT))],
    )?;
    list.keep(&targets.signal);
    list.keep(&targets.normals);
    let (to_uav, to_srv): (Vec<Texture>, Vec<Texture>) =
        [&targets.signal, &targets.normals].map(srv_to_uav_around).into_iter().map(|[a, b]| (a, b)).unzip();
    record_textures(&list.list, &to_uav);
    run(list, made, table, targets.size, inputs.hit.is_some());
    record_textures(&list.list, &to_srv);
    Ok(())
}

/// Records `encode` into `list`: the denoised radiance of `targets` into
/// the title's history `history` (an `R32_UINT` texture the title's
/// temporal resolve just wrote, in its unordered access layout).
pub(super) fn encode(list: &HostList, targets: &Targets, history: &ID3D12Resource) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let made = made(&host.device, Program::Encode)?;
    let table = views(
        list,
        &host.device,
        [Some((&targets.denoised, FORMAT)), None, None],
        [Some((history, DXGI_FORMAT_R32_UINT)), None],
    )?;
    list.keep(&targets.denoised);
    list.keep(history);
    // The title's temporal resolve's writes of the history before ours.
    let unordered = crate::barriers::Global {
        sync: [crate::barriers::SYNC_ALL_SHADING, crate::barriers::SYNC_COMPUTE_SHADING],
        access: [crate::barriers::ACCESS_UNORDERED_ACCESS, crate::barriers::ACCESS_UNORDERED_ACCESS],
    };
    crate::barriers::record_globals(&list.list, &[unordered]);
    run(list, made, table, targets.size, false);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_programs_compile_under_fxc() {
        for program in [Program::Pack, Program::Encode] {
            let code = crate::host::compile(&program.source(), windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .unwrap_or_else(|e| panic!("{program:?}: {e}"));
            assert!(!code.is_empty());
        }
    }

    /// The shader's packing, as written in HLSL above.
    fn rgb9e5(c: [f32; 3]) -> u32 {
        let c = c.map(|v| v.clamp(0.0, 65408.0));
        let most = c[0].max(c[1]).max(c[2]);
        let mut e = (most.max(1e-30).log2().floor() as i32).max(-16) + 1;
        let mut step = 2f32.powi(e - 9);
        if (most / step + 0.5).floor() as u32 == 512 {
            e += 1;
            step *= 2.0;
        }
        let q = c.map(|v| ((v / step + 0.5).floor() as u32).min(511));
        q[0] | (q[1] << 9) | (q[2] << 18) | (((e + 15) as u32) << 27)
    }

    /// `R9G9B9E5_SHAREDEXP` as the card reads it.
    fn decode(v: u32) -> [f32; 3] {
        let scale = 2f32.powi((v >> 27) as i32 - 24);
        [v & 511, (v >> 9) & 511, (v >> 18) & 511].map(|m| m as f32 * scale)
    }

    #[test]
    fn rgb9e5_round_trips_within_its_precision() {
        for c in [[0.0, 0.0, 0.0], [1.0, 0.5, 0.25], [8.0, 12.5, 22.0], [624.0, 528.0, 472.0], [0.03, 0.001, 0.2]] {
            let back = decode(rgb9e5(c));
            let most = c.iter().copied().fold(0.0f32, f32::max);
            for (a, b) in c.iter().zip(back) {
                assert!((a - b).abs() <= most / 256.0 + 1e-6, "{c:?} came back as {back:?}");
            }
        }
        assert_eq!(decode(rgb9e5([1e9, 0.0, 0.0]))[0], 65408.0, "clamped to the format's largest");
    }

    #[test]
    fn the_shader_packs_as_the_test_does() {
        let shader = &SOURCE[SOURCE.find("uint rgb9e5").unwrap()..];
        for step in [
            "max(-16, (int)floor(log2(max(most, 1e-30)))) + 1",
            "exp2((float)(e - 9))",
            "== 512u",
            "q.r | (q.g << 9) | (q.b << 18) | ((uint)(e + 15) << 27)",
        ] {
            assert!(shader.contains(step), "the shader lost `{step}`");
        }
    }

    #[test]
    fn encode_and_pack_are_one_source_two_programs() {
        assert!(Program::Encode.source().starts_with("#define ENCODE 1"));
        assert!(Program::Pack.source().starts_with("#define ENCODE 0"));
    }
}
