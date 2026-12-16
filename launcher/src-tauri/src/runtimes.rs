use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tempfile::NamedTempFile;
use zip::ZipArchive;

const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
const MAX_MEMBER: u64 = 192 * 1024 * 1024;
const OG_VODKA_GITHUB_API: &str = "https://api.github.com/repos/skuza-oss/vodka/releases/latest";
const OG_VODKA_ZIP_ASSET: &str = "vodka-win64.zip";
const OG_VODKA_SUMS_ASSET: &str = "SHA256SUMS.txt";
pub const SHADER_MANIFEST_NAME: &str = "shader-pack-manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderManifest {
    pub tag: String,
    pub archive_sha256: String,
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderSyncOutcome {
    UpToDate {
        tag: String,
        count: usize,
    },
    Updated {
        previous_tag: Option<String>,
        tag: String,
        count: usize,
        removed: usize,
    },
}

#[derive(Deserialize)]
struct OgRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<OgAsset>,
}

#[derive(Deserialize)]
struct OgAsset {
    name: String,
    browser_download_url: String,
}

struct Member {
    name: &'static str,
    in_archive: &'static str,
    sha256: &'static str,
}

impl Member {
    const fn new(name: &'static str, in_archive: &'static str, sha256: &'static str) -> Self {
        Self {
            name,
            in_archive,
            sha256,
        }
    }
}

enum Source {
    LatestOgVodkaShaders,
    Archive {
        url: &'static str,
        pin: Option<&'static str>,
    },
    Files {
        base: &'static str,
    },
}

struct Package {
    id: &'static str,
    title: &'static str,
    detail: &'static str,
    folder: &'static str,
    source: Source,
    members: &'static [Member],
}

const PACKAGES: &[Package] = &[
    Package {
        id: "shaders",
        title: "VODKA replacement shaders (latest)",
        detail: "Latest fixed shaders pulled automatically from OG VODKA releases on GitHub (skuza-oss/vodka) on launch.",
        folder: "shader-replace",
        source: Source::LatestOgVodkaShaders,
        members: include!(concat!(env!("OUT_DIR"), "/shader_pack.rs")),
    },
    Package {
        id: "agility",
        title: "Direct3D 12 Agility SDK 1.620.2",
        detail: "Microsoft’s Direct3D 12 runtime.",
        folder: "D3D12",
        source: Source::Archive {
            url: "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg",
            pin: None,
        },
        members: &[
            Member::new(
                "D3D12Core.dll",
                "build/native/bin/x64/D3D12Core.dll",
                "70A6D47D335B4A15180544C01A35B84474522A369DC582D85FE057313A3AEAA0",
            ),
            Member::new(
                "LICENSE.txt",
                "LICENSE.txt",
                "c30b054818f141f016901bbb6260069bed3bdb0ee30bbad52f389258ec1a50af",
            ),
        ],
    },
    Package {
        id: "sdl",
        title: "SDL3 3.4.20",
        detail: "Window and controller support.",
        folder: "",
        source: Source::Archive {
            url: "https://github.com/libsdl-org/SDL/releases/download/release-3.4.20/SDL3-3.4.20-win32-x64.zip",
            pin: None,
        },
        members: &[
            Member::new(
                "SDL3.dll",
                "SDL3.dll",
                "66844F10251CC1C10619ED5D8E4E3224F564900EE6D69BA87D63DE782ADDAE40",
            ),
            Member::new(
                "LICENSE.txt",
                "LICENSE.txt",
                "1c040b8271b37e5076359f8fd54240e371114112924d2df81ef87c7d6a1dfdfd",
            ),
        ],
    },
    Package {
        id: "dlss",
        title: "NVIDIA DLSS 310.9.16",
        detail: "DLSS upscaling for GeForce RTX.",
        folder: "dlss",
        source: Source::Files {
            base: "https://github.com/NVIDIA/DLSS/raw/9981c6350dc58c0ce21f024fd65e31e851c31689/lib/Windows_x86_64/rel",
        },
        members: &[Member::new(
            "nvngx_dlss.dll",
            "",
            "d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e",
        )],
    },
    Package {
        id: "dlss-rr",
        title: "NVIDIA DLSS Ray Reconstruction 310.9.16",
        detail: "DLSS Ray Reconstruction denoiser (nvngx_dlssd.dll) for GeForce RTX.",
        folder: "dlss",
        source: Source::Files {
            base: "https://github.com/NVIDIA/DLSS/raw/9981c6350dc58c0ce21f024fd65e31e851c31689/lib/Windows_x86_64/rel",
        },
        members: &[Member::new(
            "nvngx_dlssd.dll",
            "",
            "b49435ae346f227feafe7bbe937d88277ea0ee7323975ec06488f377fdb46cee",
        )],
    },
    Package {
        id: "dlss-int8",
        title: "DLSS INT8 Accelerator 0.4.3-bugfix2",
        detail: "Hardware INT8 Tensor Core acceleration for DLSS SR & Ray Reconstruction on GeForce RTX 20/30 (sdli1995/dlssg_for_sm86).",
        folder: "dlss-int8",
        source: Source::Archive {
            url: "https://github.com/sdli1995/dlssg_for_sm86/releases/download/0.4.3-bugfix2/dlssg-release-0.4.3-bugfix2-x64.zip",
            pin: Some("032735c063d372d52961ca4583d449fa2f800be74d5d6373da3ee9b574bc0860"),
        },
        members: &[
            // Use a private name so Windows only loads the DLL when VODKA requests it.
            Member::new(
                "dlssg_sm86.dll",
                "version.dll",
                "898190fe1521027cd6b3a2a881a2558a993be7dbf9c94ec90c6128e36f634a56",
            ),
            Member::new(
                "dlssg_sm86/backend/sm86_backend.dll",
                "dlssg_sm86/backend/sm86_backend.dll",
                "2e73ff16db16cf75bd9aecfdbe918520c112db4595572602bab0be311e472fdb",
            ),
            Member::new(
                "dlssg_sm86/kernels/fg_kernels.dll",
                "dlssg_sm86/kernels/fg_kernels.dll",
                "1b98a185873edefbfac0fbc2874b1da85289b84c963d340f87c7cc5e7eaff7b3",
            ),
            Member::new(
                "dlssg_sm86/runtime/nvngx_dlssg.dll",
                "dlssg_sm86/runtime/nvngx_dlssg.dll",
                "cadee1aa6db3907babdc3285da2aebc4553d92b89c38ba3eae8abd8bba1bea72",
            ),
            Member::new(
                "dlssg_sm86/sr/nvngx_dlss.dll",
                "dlssg_sm86/sr/nvngx_dlss.dll",
                "858ccff96360c3098db9264cd6f13d04a027e09b6ce7ad5bbc297570e824b4f2",
            ),
            Member::new(
                "dlssg_sm86/sr/sr_kernels.dll",
                "dlssg_sm86/sr/sr_kernels.dll",
                "da77fb2ee39137145545511b68a179c85942b32615ddc615dcc4807a9c48801c",
            ),
            Member::new(
                "dlssg_sm86/rr/nvngx_dlssd.dll",
                "dlssg_sm86/rr/nvngx_dlssd.dll",
                "8be37e0da7a04852a84e45315f7d231ca59a3c3c71f6b4ea9680e883966b3cbf",
            ),
            Member::new(
                "dlssg_sm86/rr/rr_kernels.dll",
                "dlssg_sm86/rr/rr_kernels.dll",
                "66450c1e516c8341323adb95eb4b872b8165ee6bec0edc0c7919368c94d4cc7a",
            ),
            Member::new(
                "THIRD_PARTY_NOTICES.txt",
                "THIRD_PARTY_NOTICES.txt",
                "4963071aad4988b4b2323a35eb36ae0fbb23faba3d50be03cf0d85313f5206b9",
            ),
        ],
    },
    Package {
        id: "fsr",
        title: "AMD FidelityFX 2.4.0",
        detail: "FSR upscaling and universal 2× frame generation for any Direct3D 12 GPU; FSR Ray Regeneration on RDNA 4.",
        folder: "fsr",
        source: Source::Files {
            base: "https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/raw/7539ae8b6568ad29ed78a753404351daf3b5cca7/Kits/FidelityFX/signedbin",
        },
        members: &[
            Member::new(
                "amd_fidelityfx_loader_dx12.dll",
                "",
                "e2191d3c0828be45eb8affd4e3ec0378f2293adc345b772a7170edcf3b021ecb",
            ),
            Member::new(
                "amd_fidelityfx_upscaler_dx12.dll",
                "",
                "aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace",
            ),
            Member::new(
                "amd_fidelityfx_framegeneration_dx12.dll",
                "",
                "e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6",
            ),
            // FSR Ray Regeneration (`LARP_RAYREGEN=1`), RDNA 4 only.
            Member::new(
                "amd_fidelityfx_denoiser_dx12.dll",
                "",
                "4ca5182d5c8a855441e0c82673716e4776f9afcfadfdb4225d2fc6113b0f853c",
            ),
        ],
    },
    Package {
        id: "xess",
        title: "Intel XeSS 3.0.2",
        detail: "XeSS Super Resolution and Frame Generation + XeLL (2× on NVIDIA/AMD, 2×–4× on Intel Arc).",
        folder: "xess",
        source: Source::Archive {
            url: "https://github.com/intel/xess/releases/download/v3.0.2/XeSS_SDK_3.0.2.zip",
            pin: Some("88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990"),
        },
        members: &[
            Member::new(
                "libxess.dll",
                "bin/libxess.dll",
                "251659dd84a3e84de67c886a4186e01f3eca49b00641906fe38bb6b807e5d5b7",
            ),
            Member::new(
                "libxess_fg.dll",
                "bin/libxess_fg.dll",
                "ec5e0c65e075570c6ede72618bb666d0be0c2e10b2ea9762c0fe8cb8e375ab27",
            ),
            Member::new(
                "libxell.dll",
                "bin/libxell.dll",
                "d2030dcd694fda8f2ec7e044b13e6db8f0b56d4ba9113a5efad334e3f3ded8c7",
            ),
            Member::new(
                "LICENSE.txt",
                "LICENSE.txt",
                "784be42c39a4a4d03cf85d88e15e59d75828fca773ce45b8dbfffbd7eaf208df",
            ),
        ],
    },
    Package {
        id: "streamline",
        title: "NVIDIA Streamline 2.14.16",
        detail: "Native DLSS frame generation and Reflex (RTX 40/50 native; RTX 20/30 with MFG-Unlocker).",
        folder: "streamline",
        source: Source::Archive {
            url: "https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip",
            pin: Some("32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b"),
        },
        // Member pins come from the archive verified against the release pin above.
        members: &[
            Member::new(
                "sl.interposer.dll",
                "bin/x64/sl.interposer.dll",
                "b1d7395aebd7b9722841d64dcf7433680020b6a8e421f851c16d5ba0c2182edf",
            ),
            Member::new(
                "sl.common.dll",
                "bin/x64/sl.common.dll",
                "38eea3b4209afc455636ea372b5933d65fcc13becec6c84d101dcfc4d8648f75",
            ),
            Member::new(
                "sl.dlss_g.dll",
                "bin/x64/sl.dlss_g.dll",
                "3ed9538df724993bea8a050195a6a78b9c8c8a566d5b05ade477aab3c390e90f",
            ),
            Member::new(
                "sl.reflex.dll",
                "bin/x64/sl.reflex.dll",
                "443577e869352436ff7ec8f4d9c90418d3e95368436ce219261e0f4f07a38122",
            ),
            Member::new(
                "sl.pcl.dll",
                "bin/x64/sl.pcl.dll",
                "5698c38e722318681f215c9fe68e45b9bedd51378acc699d8eee26e961e57770",
            ),
            Member::new(
                "nvngx_dlssg.dll",
                "bin/x64/nvngx_dlssg.dll",
                "8d59d49b36410dd6b62fef2503a5871d347415bd85d943fa0848563a95dd50c7",
            ),
        ],
    },
    Package {
        id: "mfg",
        title: "Universal MFG-Unlocker 1.7.3",
        detail: "Unlocks native Streamline DLSS Frame Generation (2×–4×) on GeForce RTX 20/30/40 series (dashdogy/MFG-Unlocker).",
        folder: "mfg",
        source: Source::Archive {
            url: "https://github.com/dashdogy/MFG-Unlocker/releases/download/v1.7.3/MFGUnlocker-v1.7.3.zip",
            pin: Some("004a22747fd00aa0ea906b5d9a6f2f7ef35578631b7f3849da73cba811cd1222"),
        },
        members: &[Member::new(
            "MFGUnlocker.dll",
            "MFGUnlocker.dll",
            "ae31d1d40ad47c017e7a61c94b40ee828475ebc544bf4a84711c70b7fa46db7c",
        )],
    },
];

#[derive(Clone, Copy, PartialEq, Serialize)]
enum State {
    Verified,
    Installed,
    Missing,
}

#[derive(Serialize)]
pub struct Status {
    id: &'static str,
    title: String,
    detail: String,
    folder: &'static str,
    status: State,
    missing: Vec<String>,
    mismatched: Vec<String>,
}

#[derive(Clone, Serialize)]
struct Progress<'a> {
    id: &'static str,
    message: &'a str,
    bytes: u64,
    total: Option<u64>,
}

fn progress(app: &AppHandle, package: &Package, message: &str, bytes: u64, total: Option<u64>) {
    let _ = app.emit(
        "runtime-progress",
        Progress {
            id: package.id,
            message,
            bytes,
            total,
        },
    );
}

fn hash(source: impl Read) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut source.take(MAX_DOWNLOAD + 1), &mut hash).and_then(|bytes| {
        if bytes > MAX_DOWNLOAD {
            Err(std::io::Error::other("File exceeds the download limit"))
        } else {
            Ok(bytes)
        }
    })?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verify(actual: &str, expected: &str, file: &str) -> Result<()> {
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "SHA-256 mismatch for {file}. Expected {expected}, received {actual}"
    );
    Ok(())
}

pub fn read_shader_manifest(root: &Path) -> Option<ShaderManifest> {
    let text = fs::read_to_string(root.join(SHADER_MANIFEST_NAME)).ok()?;
    let manifest: ShaderManifest = serde_json::from_str(&text).ok()?;
    (!manifest.tag.trim().is_empty() && !manifest.files.is_empty()).then_some(manifest)
}

fn write_shader_manifest(root: &Path, manifest: &ShaderManifest) -> Result<()> {
    let json = serde_json::to_string_pretty(manifest)?;
    let mut temp = NamedTempFile::new_in(root)?;
    temp.write_all(json.as_bytes())?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(root.join(SHADER_MANIFEST_NAME))
        .context("Saving shader-pack-manifest.json")?;
    Ok(())
}

pub fn has_local_shaders(dir: &Path) -> bool {
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .any(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dxil"))
        })
}

fn allowed_shader_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    if host.contains('@') || host.contains(':') {
        return false;
    }
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "codeload.github.com"
    )
}

fn parse_checksum(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next().unwrap_or("").trim_start_matches('*');
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (name.eq_ignore_ascii_case(filename)
                || Path::new(name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename)))
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn valid_shader_entry_name(entry_name: &str) -> Option<String> {
    let normalized = entry_name.replace('\\', "/");
    let name = normalized.strip_prefix("shader-replace/")?;
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(name.to_owned())
}

fn manifest_files_verified(dir: &Path, manifest: &ShaderManifest) -> bool {
    !manifest.files.is_empty()
        && manifest.files.iter().all(|(name, expected)| {
            let file = dir.join(name);
            file.is_file()
                && File::open(file)
                    .ok()
                    .and_then(|f| hash(f).ok())
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        })
}

fn fetch_og_release(client: &Client) -> Result<(OgRelease, &'static str)> {
    let mut errors = Vec::new();
    for (source, url) in [("GitHub", OG_VODKA_GITHUB_API)] {
        let mut request = client
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if source == "GitHub" {
            request = request.header("X-GitHub-Api-Version", "2022-11-28");
        }
        match request
            .send()
            .and_then(|resp| resp.error_for_status())
            .and_then(|resp| resp.text())
            .map_err(anyhow::Error::from)
            .and_then(|body| serde_json::from_str::<OgRelease>(&body).map_err(anyhow::Error::from))
        {
            Ok(release) if !release.tag_name.trim().is_empty() => return Ok((release, source)),
            Ok(_) => errors.push(format!("{source}: release response had no tag_name")),
            Err(err) => errors.push(format!("{source}: {err}")),
        }
    }
    bail!(
        "Could not check latest OG VODKA release (skuza-oss/vodka): {}",
        errors.join("; ")
    )
}

fn extract_og_shaders(
    mut archive: impl Read + Seek,
    dir: &Path,
    expected_archive_sha: Option<&str>,
) -> Result<(String, Vec<(String, String, NamedTempFile)>)> {
    let actual_archive_sha = hash(&mut archive)?;
    if let Some(expected) = expected_archive_sha {
        verify(&actual_archive_sha, expected, OG_VODKA_ZIP_ASSET)?;
    }
    archive.seek(SeekFrom::Start(0))?;
    let mut zip = ZipArchive::new(archive).context("Opening OG VODKA release archive")?;
    let mut staged = Vec::new();
    let mut seen = HashSet::new();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let Some(name) = valid_shader_entry_name(entry.name()) else {
            continue;
        };
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let mut output = NamedTempFile::new_in(dir)?;
        let bytes = std::io::copy(&mut entry.by_ref().take(MAX_MEMBER + 1), &mut output)?;
        ensure!(bytes <= MAX_MEMBER, "{name} exceeds the file size limit");
        output.seek(SeekFrom::Start(0))?;
        let file_sha = hash(&mut output)?;
        output.as_file().sync_all()?;
        staged.push((name, file_sha, output));
    }
    ensure!(
        staged
            .iter()
            .any(|(name, _, _)| name.to_ascii_lowercase().ends_with(".dxil")),
        "OG VODKA release archive contained no shader-replace/*.dxil files"
    );
    Ok((actual_archive_sha, staged))
}

fn install_extracted_shaders(
    root: &Path,
    dir: &Path,
    tag: String,
    archive_sha256: String,
    staged: Vec<(String, String, NamedTempFile)>,
    previous_manifest: Option<&ShaderManifest>,
) -> Result<ShaderSyncOutcome> {
    let mut new_files = BTreeMap::new();
    let mut keep_lower = HashSet::new();
    for (name, sha, file) in staged {
        let destination = dir.join(&name);
        file.persist(&destination)
            .with_context(|| format!("Installing {}", destination.display()))?;
        keep_lower.insert(name.to_ascii_lowercase());
        new_files.insert(name, sha);
    }

    // Remove retired official shaders from the previous manifest (or compiled-in
    // legacy list when upgrading from a pre-manifest install).
    let mut previous_names: Vec<String> = match previous_manifest {
        Some(prev) => prev.files.keys().cloned().collect(),
        None => lookup("shaders")
            .map(|pkg| pkg.members.iter().map(|m| m.name.to_owned()).collect())
            .unwrap_or_default(),
    };
    previous_names.sort();
    previous_names.dedup();
    let mut removed = 0usize;
    for old_name in previous_names {
        if !keep_lower.contains(&old_name.to_ascii_lowercase()) {
            let path = dir.join(&old_name);
            if path.is_file() && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }

    let count = new_files.len();
    let manifest = ShaderManifest {
        tag: tag.clone(),
        archive_sha256,
        files: new_files,
    };
    write_shader_manifest(root, &manifest)?;
    Ok(ShaderSyncOutcome::Updated {
        previous_tag: previous_manifest.map(|m| m.tag.clone()),
        tag,
        count,
        removed,
    })
}

fn download_stream(
    client: &Client,
    dir: &Path,
    url: &str,
    label: &str,
    on_progress: &mut impl FnMut(&str, u64, Option<u64>),
) -> Result<NamedTempFile> {
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("Downloading {label}"))?
        .error_for_status()
        .with_context(|| format!("Downloading {label}"))?;
    let total = response.content_length();
    ensure!(
        total.is_none_or(|bytes| bytes <= MAX_DOWNLOAD),
        "{label} exceeds the download size limit"
    );
    let mut file = NamedTempFile::new_in(dir)?;
    let mut buffer = vec![0u8; 128 * 1024];
    let mut bytes = 0;
    let mut last = Instant::now();
    on_progress(label, 0, total);
    loop {
        let read = response.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        ensure!(
            bytes <= MAX_DOWNLOAD,
            "{label} exceeds the download size limit"
        );
        file.write_all(&buffer[..read])?;
        if last.elapsed() >= Duration::from_millis(100) {
            on_progress(label, bytes, total);
            last = Instant::now();
        }
    }
    on_progress(label, bytes, total);
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// Checks the latest release on OG VODKA (`skuza-oss/vodka` on GitHub)
/// and updates `root/shader-replace/` if a newer release is published or any
/// local shader file is missing or modified.
pub fn sync_latest_shaders(
    root: &Path,
    mut on_progress: impl FnMut(&str, u64, Option<u64>),
) -> Result<ShaderSyncOutcome> {
    let client = Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .user_agent(format!("VODKA-Launcher/{}", crate::updater::CURRENT_VERSION))
        .build()?;
    on_progress("Checking latest OG VODKA shaders (skuza-oss/vodka)…", 0, None);
    let (release, source) = fetch_og_release(&client)?;
    let tag = release.tag_name.trim().to_owned();
    let zip_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(OG_VODKA_ZIP_ASSET))
        .ok_or_else(|| anyhow!("OG VODKA {tag} ({source}) has no {OG_VODKA_ZIP_ASSET} asset"))?;
    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(OG_VODKA_SUMS_ASSET))
        .ok_or_else(|| anyhow!("OG VODKA {tag} ({source}) has no {OG_VODKA_SUMS_ASSET} asset"))?;
    ensure!(
        allowed_shader_url(&zip_asset.browser_download_url),
        "Refusing untrusted OG VODKA archive URL"
    );
    ensure!(
        allowed_shader_url(&sums_asset.browser_download_url),
        "Refusing untrusted OG VODKA checksums URL"
    );

    let sums_text = client
        .get(&sums_asset.browser_download_url)
        .send()
        .context("Fetching OG VODKA SHA256SUMS.txt")?
        .error_for_status()
        .context("Fetching OG VODKA SHA256SUMS.txt")?
        .text()
        .context("Reading OG VODKA SHA256SUMS.txt")?;
    let expected_sha = parse_checksum(&sums_text, OG_VODKA_ZIP_ASSET)
        .ok_or_else(|| anyhow!("OG VODKA {tag} SHA256SUMS.txt did not list {OG_VODKA_ZIP_ASSET}"))?;

    let dir = root.join("shader-replace");
    let previous = read_shader_manifest(root);
    if let Some(ref prev) = previous
        && prev.tag == tag
        && prev.archive_sha256.eq_ignore_ascii_case(&expected_sha)
        && manifest_files_verified(&dir, prev)
    {
        return Ok(ShaderSyncOutcome::UpToDate {
            tag,
            count: prev.files.len(),
        });
    }

    let made = !dir.exists();
    fs::create_dir_all(&dir)?;
    let result = (|| {
        let label = format!("Downloading OG VODKA {tag} shaders");
        let archive = download_stream(&client, &dir, &zip_asset.browser_download_url, &label, &mut on_progress)?;
        on_progress(&format!("Verifying OG VODKA {tag} shaders…"), 0, None);
        let (archive_sha, staged) = extract_og_shaders(archive, &dir, Some(&expected_sha))?;
        on_progress(&format!("Installing OG VODKA {tag} shaders…"), 0, None);
        install_extracted_shaders(root, &dir, tag, archive_sha, staged, previous.as_ref())
    })();
    if result.is_err() && made {
        let _ = fs::remove_dir(&dir);
    }
    result
}

fn status(root: &Path, package: &Package) -> Status {
    let dir = root.join(package.folder);
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    let mut title = package.title.to_owned();
    let detail = package.detail.to_owned();

    if matches!(package.source, Source::LatestOgVodkaShaders)
        && let Some(manifest) = read_shader_manifest(root)
    {
        title = format!("VODKA replacement shaders ({})", manifest.tag);
        for (name, expected) in &manifest.files {
            let file = dir.join(name);
            if !file.is_file() {
                missing.push(name.clone());
            } else if !File::open(file)
                .ok()
                .and_then(|file| hash(file).ok())
                .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
            {
                mismatched.push(name.clone());
            }
        }
    } else {
        for member in package.members {
            let file = dir.join(member.name);
            if !file.is_file() {
                missing.push(member.name.to_owned());
            } else if !File::open(file)
                .ok()
                .and_then(|file| hash(file).ok())
                .is_some_and(|actual| actual.eq_ignore_ascii_case(member.sha256))
            {
                mismatched.push(member.name.to_owned());
            }
        }
    }

    let status = if !missing.is_empty() {
        State::Missing
    } else if !mismatched.is_empty() {
        State::Installed
    } else {
        State::Verified
    };
    Status {
        id: package.id,
        title,
        detail,
        folder: package.folder,
        status,
        missing,
        mismatched,
    }
}

pub fn list(root: Option<&Path>) -> Vec<Status> {
    PACKAGES
        .iter()
        .map(|package| {
            if let Some(root) = root {
                status(root, package)
            } else {
                Status {
                    id: package.id,
                    title: package.title.to_owned(),
                    detail: package.detail.to_owned(),
                    folder: package.folder,
                    status: State::Missing,
                    missing: package.members.iter().map(|file| file.name.to_owned()).collect(),
                    mismatched: Vec::new(),
                }
            }
        })
        .collect()
}

fn download(
    app: &AppHandle,
    client: &Client,
    package: &Package,
    dir: &Path,
    url: &str,
    name: &str,
) -> Result<NamedTempFile> {
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("Downloading {name}"))?
        .error_for_status()
        .with_context(|| format!("Downloading {name}"))?;
    let total = response.content_length();
    ensure!(
        total.is_none_or(|bytes| bytes <= MAX_DOWNLOAD),
        "{name} exceeds the download size limit"
    );
    let mut file = NamedTempFile::new_in(dir)?;
    let mut buffer = vec![0u8; 128 * 1024];
    let mut bytes = 0;
    let mut last = Instant::now();
    progress(app, package, name, 0, total);
    loop {
        let read = response.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        ensure!(
            bytes <= MAX_DOWNLOAD,
            "{name} exceeds the download size limit"
        );
        file.write_all(&buffer[..read])?;
        if last.elapsed() >= Duration::from_millis(100) {
            progress(app, package, name, bytes, total);
            last = Instant::now();
        }
    }
    progress(app, package, name, bytes, total);
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

fn stage(mut source: impl Read, parent: &Path, member: &Member) -> Result<NamedTempFile> {
    // Stage on the runtime filesystem so persisting into a subdirectory is atomic.
    let mut output = NamedTempFile::new_in(parent)?;
    let bytes = std::io::copy(&mut source.by_ref().take(MAX_MEMBER + 1), &mut output)?;
    ensure!(
        bytes <= MAX_MEMBER,
        "{} exceeds the file size limit",
        member.name
    );
    output.seek(SeekFrom::Start(0))?;
    verify(&hash(&mut output)?, member.sha256, member.name)?;
    output.as_file().sync_all()?;
    Ok(output)
}

type Staged<'a> = Vec<(&'a Member, NamedTempFile)>;

fn extract<'a>(
    mut archive: impl Read + Seek,
    parent: &Path,
    members: &'a [Member],
    pin: Option<&str>,
) -> Result<Staged<'a>> {
    if let Some(pin) = pin {
        verify(&hash(&mut archive)?, pin, "the runtime archive")?;
        archive.seek(SeekFrom::Start(0))?;
    }
    let mut archive = ZipArchive::new(archive).context("Opening the runtime archive")?;
    members
        .iter()
        .map(|member| {
            let entry = archive
                .by_name(member.in_archive)
                .with_context(|| format!("Finding {} in the runtime archive", member.in_archive))?;
            Ok((member, stage(entry, parent, member)?))
        })
        .collect()
}

fn commit(dir: &Path, staged: Staged<'_>) -> Result<()> {
    for (member, file) in staged {
        let destination = dir.join(member.name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        file.persist(&destination)
            .with_context(|| format!("Installing {}", destination.display()))?;
    }
    Ok(())
}

fn lookup(id: &str) -> Result<&'static Package> {
    PACKAGES
        .iter()
        .find(|package| package.id == id)
        .context("Unknown runtime package")
}

fn install_one(
    app: &AppHandle,
    client: &Client,
    root: &Path,
    package: &Package,
    current: &Status,
) -> Result<()> {
    if matches!(package.source, Source::LatestOgVodkaShaders) {
        sync_latest_shaders(root, |message, bytes, total| {
            progress(app, package, message, bytes, total);
        })?;
        return Ok(());
    }
    let dir = root.join(package.folder);
    let made = !dir.exists();
    fs::create_dir_all(&dir)?;
    let result = install_into(app, client, package, current, &dir);
    // A failed first install leaves no empty folder behind: an empty
    // shader-replace would let Play start without VODKA's shaders.
    if result.is_err() && made {
        let _ = fs::remove_dir(&dir); // only an empty folder is removed
    }
    result
}

fn install_into(
    app: &AppHandle,
    client: &Client,
    package: &Package,
    current: &Status,
    dir: &Path,
) -> Result<()> {
    let dir = dir.to_path_buf();
    let staged = match package.source {
        Source::LatestOgVodkaShaders => unreachable!("handled in install_one"),
        Source::Archive { url, pin } => {
            let file = download(
                app,
                client,
                package,
                &dir,
                url,
                "Downloading official archive",
            )?;
            progress(app, package, "Verifying archive files", 0, None);
            extract(file, &dir, package.members, pin)?
        }
        Source::Files { base } => {
            let mut staged = Vec::new();
            for member in package.members.iter().filter(|member| {
                current.missing.iter().any(|m| m == member.name)
                    || current.mismatched.iter().any(|m| m == member.name)
            }) {
                let file = download(
                    app,
                    client,
                    package,
                    &dir,
                    &format!("{base}/{}", member.name),
                    member.name,
                )?;
                staged.push((member, stage(file, &dir, member)?));
            }
            staged
        }
    };
    progress(app, package, "Installing verified files", 0, None);
    commit(&dir, staged)
}

pub fn install(app: &AppHandle, root: &Path, id: Option<&str>) -> Result<()> {
    let client = Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(900))
        .user_agent("LARP Launcher/0.1")
        .build()?;
    if let Some(id) = id {
        let package = lookup(id)?;
        let current = status(root, package);
        if matches!(package.source, Source::LatestOgVodkaShaders) || current.status != State::Verified {
            install_one(app, &client, root, package, &current)?;
        }
        return Ok(());
    }
    let mut errors = Vec::new();
    // vodka-rdna: "install all" takes VODKA's shaders and what an AMD card uses. NVIDIA's DLSS,
    // Streamline and MFG-Unlocker, and Intel's XeSS, stay single installs.
    for package in PACKAGES.iter().filter(|p| matches!(p.id, "shaders" | "agility" | "sdl" | "fsr")) {
        let current = status(root, package);
        let needs_install = if matches!(package.source, Source::LatestOgVodkaShaders) {
            current.status != State::Verified || read_shader_manifest(root).is_none()
        } else {
            current.status == State::Missing
        };
        if needs_install
            && let Err(error) = install_one(app, &client, root, package, &current)
        {
            errors.push(format!("{}: {error:#}", package.title));
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(())
}

pub fn import(app: &AppHandle, root: &Path, id: &str, files: &[PathBuf]) -> Result<()> {
    let package = lookup(id)?;
    let dir = root.join(package.folder);
    ensure!(!files.is_empty(), "Choose at least one runtime file");
    fs::create_dir_all(&dir)?;
    let mut staged = Vec::new();
    for file in files {
        let display = file
            .file_name()
            .context("Missing file name")?
            .to_string_lossy();
        progress(app, package, &format!("Verifying {display}"), 0, None);
        let mut source = File::open(file).with_context(|| format!("Opening {}", file.display()))?;
        if matches!(package.source, Source::LatestOgVodkaShaders)
            && display.to_ascii_lowercase().ends_with(".zip")
        {
            let previous = read_shader_manifest(root);
            let (archive_sha, extracted) = extract_og_shaders(source, &dir, None).with_context(|| {
                format!("{display} is not a valid VODKA release archive containing shader-replace/")
            })?;
            install_extracted_shaders(
                root,
                &dir,
                format!("imported:{display}"),
                archive_sha,
                extracted,
                previous.as_ref(),
            )?;
            continue;
        }
        let actual = hash(&mut source)?;
        source.seek(SeekFrom::Start(0))?;
        if let Some(member) = package
            .members
            .iter()
            .find(|member| actual.eq_ignore_ascii_case(member.sha256))
        {
            staged.push((member, stage(source, &dir, member)?));
        } else if let Source::Archive { pin, .. } = package.source {
            staged.extend(
                extract(source, &dir, package.members, pin).with_context(|| {
                    format!(
                        "{} is not a verified file or archive for {}",
                        display, package.title
                    )
                })?,
            );
        } else {
            bail!(
                "SHA-256 mismatch: {display} does not match a file for {}",
                package.title
            );
        }
    }
    commit(&dir, staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_creates_nested_runtime_directories() {
        let temp = tempfile::tempdir().unwrap();
        let member = Member::new(
            "dlssg_sm86/backend/sample.dll",
            "",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        let staged = stage(&b"abc"[..], temp.path(), &member).unwrap();
        commit(temp.path(), vec![(&member, staged)]).unwrap();
        assert_eq!(
            fs::read(temp.path().join(member.name)).unwrap().as_slice(),
            b"abc"
        );
    }

    #[test]
    fn invalid_runtime_file_never_replaces_an_installed_file() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("sample.dll");
        fs::write(&old, "original").unwrap();
        let member = Member::new(
            "sample.dll",
            "",
            "d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e",
        );
        assert!(stage("modified".as_bytes(), temp.path(), &member).is_err());
        assert_eq!(fs::read_to_string(old).unwrap(), "original");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn valid_shader_entry_name_filters_paths_strictly() {
        assert_eq!(
            valid_shader_entry_name("shader-replace/0123456789abcdef.pixel.dxil").as_deref(),
            Some("0123456789abcdef.pixel.dxil")
        );
        assert_eq!(
            valid_shader_entry_name(r"shader-replace\0123456789abcdef.compute.views").as_deref(),
            Some("0123456789abcdef.compute.views")
        );
        assert!(valid_shader_entry_name("vodka.exe").is_none());
        assert!(valid_shader_entry_name("shader-replace/").is_none());
        assert!(valid_shader_entry_name("shader-replace/../vodka.exe").is_none());
        assert!(valid_shader_entry_name("shader-replace/sub/a.dxil").is_none());
        assert!(valid_shader_entry_name("shader-replace/.shader-pack-version").is_none());
    }

    #[test]
    fn allowed_shader_url_accepts_only_trusted_https_hosts() {
        assert!(allowed_shader_url("https://github.com/skuza-oss/vodka/releases/download/v0.7.1/vodka-win64.zip"));
        assert!(allowed_shader_url("https://release-assets.githubusercontent.com/abc/vodka-win64.zip"));
        assert!(!allowed_shader_url("https://mirror.example/skuza/vodka/releases/download/v0.7.1/vodka-win64.zip"));
        assert!(!allowed_shader_url("http://github.com/skuza-oss/vodka/releases/download/v0.7.1/vodka-win64.zip"));
        assert!(!allowed_shader_url("https://github.com@evil.example/vodka-win64.zip"));
        assert!(!allowed_shader_url("https://evil.example/vodka-win64.zip"));
    }

    #[test]
    fn og_shader_extract_and_install_updates_manifest_and_prunes_retired_files() {
        use std::io::Cursor;
        use zip::write::SimpleFileOptions;

        let make_zip = |entries: &[(&str, &[u8])]| -> Vec<u8> {
            let mut buf = Cursor::new(Vec::new());
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            for (name, data) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
            buf.into_inner()
        };

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shader-replace");
        fs::create_dir_all(&dir).unwrap();

        let z1 = make_zip(&[
            ("vodka.exe", b"ignored"),
            ("shader-replace/aaaa.pixel.dxil", b"v1-a"),
            ("shader-replace/old.pixel.dxil", b"v1-old"),
        ]);
        let sha1 = hash(Cursor::new(&z1)).unwrap();
        let (actual1, staged1) = extract_og_shaders(Cursor::new(&z1), &dir, Some(&sha1)).unwrap();
        let out1 = install_extracted_shaders(root.path(), &dir, "v0.7.0".into(), actual1, staged1, None).unwrap();
        assert_eq!(
            out1,
            ShaderSyncOutcome::Updated {
                previous_tag: None,
                tag: "v0.7.0".into(),
                count: 2,
                removed: 0,
            }
        );
        assert!(dir.join("aaaa.pixel.dxil").is_file());
        assert!(dir.join("old.pixel.dxil").is_file());
        assert!(!dir.join("vodka.exe").exists());
        let st1 = status(root.path(), lookup("shaders").unwrap());
        assert!(st1.status == State::Verified);
        assert!(st1.title.contains("v0.7.0"));

        let prev = read_shader_manifest(root.path()).unwrap();
        let z2 = make_zip(&[
            ("shader-replace/aaaa.pixel.dxil", b"v2-a"),
            ("shader-replace/bbbb.compute.dxil", b"v2-b"),
        ]);
        let sha2 = hash(Cursor::new(&z2)).unwrap();
        let (actual2, staged2) = extract_og_shaders(Cursor::new(&z2), &dir, Some(&sha2)).unwrap();
        let out2 = install_extracted_shaders(root.path(), &dir, "v0.7.1".into(), actual2, staged2, Some(&prev)).unwrap();
        assert_eq!(
            out2,
            ShaderSyncOutcome::Updated {
                previous_tag: Some("v0.7.0".into()),
                tag: "v0.7.1".into(),
                count: 2,
                removed: 1,
            }
        );
        assert!(!dir.join("old.pixel.dxil").exists());
        assert_eq!(fs::read(dir.join("aaaa.pixel.dxil")).unwrap(), b"v2-a");
        assert_eq!(fs::read(dir.join("bbbb.compute.dxil")).unwrap(), b"v2-b");
        let st2 = status(root.path(), lookup("shaders").unwrap());
        assert!(st2.status == State::Verified);
        assert!(st2.title.contains("v0.7.1"));
    }
}
