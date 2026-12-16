<#
.SYNOPSIS
Downloads and verifies the Windows x64 runtimes from their publishers.
.PARAMETER Destination
Directory containing vodka.exe. Defaults to the parent of the scripts directory.
.PARAMETER Components
Runtimes to install. Defaults to Shaders, D3D12, DLSS, Streamline, MFG, FSR, and SDL3.
Shaders pulls the latest replacement shaders from OG VODKA's latest release on GitHub
(skuza-oss/vodka), verifying vodka-win64.zip against SHA256SUMS.txt.
Use DLSSRR and DLSSINT8 to install the optional DLSS runtimes.
.EXAMPLE
.\scripts\get-runtimes.ps1 -Components D3D12,DLSS,Streamline,MFG,SDL3
.EXAMPLE
.\scripts\get-runtimes.ps1 -Components DLSSRR,DLSSINT8
.EXAMPLE
.\scripts\get-runtimes.ps1 -Destination F:\Games\larp-60fps -WhatIf
#>
[CmdletBinding(SupportsShouldProcess)]
param(
    [string]$Destination = (Join-Path $PSScriptRoot '..'),
    [ValidateSet('Shaders', 'D3D12', 'DLSS', 'DLSSRR', 'DLSSINT8', 'Streamline', 'MFG', 'FSR', 'XeSS', 'SDL3')]
    [string[]]$Components = @('Shaders', 'D3D12', 'DLSS', 'Streamline', 'MFG', 'FSR', 'XeSS', 'SDL3'),
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($Help) {
    Get-Help $PSCommandPath -Detailed
    return
}

function New-RuntimeFile {
    param([string]$Name, [string]$Sha256, [string]$Source = $Name)

    @{ Name = $Name; Sha256 = $Sha256; Source = $Source }
}

$dlss = 'https://github.com/NVIDIA/DLSS/raw/9981c6350dc58c0ce21f024fd65e31e851c31689'
$fsr = 'https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/raw/7539ae8b6568ad29ed78a753404351daf3b5cca7/Kits/FidelityFX'
$shaderPack = Join-Path $PSScriptRoot 'shader-pack.sha256'
$shaderFiles = @(if (Test-Path -LiteralPath $shaderPack -PathType Leaf) {
    foreach ($line in Get-Content -LiteralPath $shaderPack) {
        $line = $line.Trim()
        if (-not $line -or $line.StartsWith('#')) { continue }
        $sha, $name = $line -split '\s+', 2
        $name = $name.TrimStart('*')
        if ($sha -notmatch '^[0-9A-Fa-f]{64}$' -or $name -notmatch '^[0-9a-z.]+$') { throw "Bad line in shader-pack.sha256: $line" }
        New-RuntimeFile $name $sha "shader-replace/$name"
    }
})
$runtimes = @{
    Shaders = @{
        Label = 'VODKA replacement shaders (latest, from skuza-oss/vodka)'
        Folder = 'shader-replace'
        LatestOgVodka = $true
        Files = $shaderFiles
    }
    D3D12 = @{
        Label = 'Microsoft Direct3D 12 Agility SDK 1.620.2'
        Folder = 'D3D12'
        Signer = 'Microsoft Corporation'
        Archive = 'https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg'
        ArchiveSha256 = '70489669C2BBEAF318B62D72B0AC3E753D521387BFC848C9763791C4E920BFCC'
        Files = @(
            (New-RuntimeFile 'D3D12Core.dll' '70A6D47D335B4A15180544C01A35B84474522A369DC582D85FE057313A3AEAA0' 'build/native/bin/x64/D3D12Core.dll')
            (New-RuntimeFile 'LICENSE.txt' 'C30B054818F141F016901BBB6260069BED3BDB0EE30BBAD52F389258EC1A50AF')
            (New-RuntimeFile 'LICENSE-CODE.txt' '903DF5512F7D02609FED0C780A9B704F5A3EEB6E4D84EBE42A29845C81899A3C')
        )
    }
    DLSS = @{
        Label = 'NVIDIA DLSS 310.9.16'
        Folder = 'dlss'
        Signer = 'NVIDIA Corporation'
        Base = $dlss
        Files = @(
            (New-RuntimeFile 'nvngx_dlss.dll' 'D00B5B0AB29C3CA101B70C3A5ECB3A01B7EF33766A3383A28A18623083E6123E' 'lib/Windows_x86_64/rel/nvngx_dlss.dll')
            (New-RuntimeFile 'LICENSE.txt' 'D4216E39EBEF5F9B50A6712EBB37BEEB5379862A67733A9999C651F21592AAF0')
        )
    }
    DLSSRR = @{
        Label = 'NVIDIA DLSS Ray Reconstruction 310.9.16'
        Folder = 'dlss'
        Signer = 'NVIDIA Corporation'
        Base = "$dlss/lib/Windows_x86_64/rel"
        Files = @(
            (New-RuntimeFile 'nvngx_dlssd.dll' 'b49435ae346f227feafe7bbe937d88277ea0ee7323975ec06488f377fdb46cee')
        )
    }
    DLSSINT8 = @{
        Label = 'DLSS INT8 Accelerator 0.4.3-bugfix2'
        Folder = 'dlss-int8'
        Archive = 'https://github.com/sdli1995/dlssg_for_sm86/releases/download/0.4.3-bugfix2/dlssg-release-0.4.3-bugfix2-x64.zip'
        ArchiveSha256 = '032735c063d372d52961ca4583d449fa2f800be74d5d6373da3ee9b574bc0860'
        Files = @(
            (New-RuntimeFile 'dlssg_sm86.dll' '898190fe1521027cd6b3a2a881a2558a993be7dbf9c94ec90c6128e36f634a56' 'version.dll')
            (New-RuntimeFile 'dlssg_sm86/backend/sm86_backend.dll' '2e73ff16db16cf75bd9aecfdbe918520c112db4595572602bab0be311e472fdb')
            (New-RuntimeFile 'dlssg_sm86/kernels/fg_kernels.dll' '1b98a185873edefbfac0fbc2874b1da85289b84c963d340f87c7cc5e7eaff7b3')
            (New-RuntimeFile 'dlssg_sm86/runtime/nvngx_dlssg.dll' 'cadee1aa6db3907babdc3285da2aebc4553d92b89c38ba3eae8abd8bba1bea72')
            (New-RuntimeFile 'dlssg_sm86/sr/nvngx_dlss.dll' '858ccff96360c3098db9264cd6f13d04a027e09b6ce7ad5bbc297570e824b4f2')
            (New-RuntimeFile 'dlssg_sm86/sr/sr_kernels.dll' 'da77fb2ee39137145545511b68a179c85942b32615ddc615dcc4807a9c48801c')
            (New-RuntimeFile 'dlssg_sm86/rr/nvngx_dlssd.dll' '8be37e0da7a04852a84e45315f7d231ca59a3c3c71f6b4ea9680e883966b3cbf')
            (New-RuntimeFile 'dlssg_sm86/rr/rr_kernels.dll' '66450c1e516c8341323adb95eb4b872b8165ee6bec0edc0c7919368c94d4cc7a')
            (New-RuntimeFile 'THIRD_PARTY_NOTICES.txt' '4963071aad4988b4b2323a35eb36ae0fbb23faba3d50be03cf0d85313f5206b9')
        )
    }
    Streamline = @{
        Label = 'NVIDIA Streamline 2.14.16'
        Folder = 'streamline'
        Signer = 'NVIDIA Corporation'
        Archive = 'https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip'
        ArchiveSha256 = '32041E51DB0CAB709A271B72A352281B690C2ABBD669A827809401A5DD23956B'
        Files = @(
            (New-RuntimeFile 'sl.interposer.dll' 'B1D7395AEBD7B9722841D64DCF7433680020B6A8E421F851C16D5BA0C2182EDF' 'bin/x64/sl.interposer.dll')
            (New-RuntimeFile 'sl.common.dll' '38EEA3B4209AFC455636EA372B5933D65FCC13BECEC6C84D101DCFC4D8648F75' 'bin/x64/sl.common.dll')
            (New-RuntimeFile 'sl.dlss_g.dll' '3ED9538DF724993BEA8A050195A6A78B9C8C8A566D5B05ADE477AAB3C390E90F' 'bin/x64/sl.dlss_g.dll')
            (New-RuntimeFile 'sl.reflex.dll' '443577E869352436FF7EC8F4D9C90418D3E95368436CE219261E0F4F07A38122' 'bin/x64/sl.reflex.dll')
            (New-RuntimeFile 'sl.pcl.dll' '5698C38E722318681F215C9FE68E45B9BEDD51378ACC699D8EEE26E961E57770' 'bin/x64/sl.pcl.dll')
            (New-RuntimeFile 'nvngx_dlssg.dll' '8D59D49B36410DD6B62FEF2503A5871D347415BD85D943FA0848563A95DD50C7' 'bin/x64/nvngx_dlssg.dll')
            (New-RuntimeFile 'license.txt' '7B6F23E7D6F3AD6292F9308D2B42CDC3D82AE4E9B2ABB55F230279D83BEDD43D')
            (New-RuntimeFile '3rd-party-licenses.md' 'CB251639994465F31D2178C16ACEDF1FF4F9CEF1C370A09782ED36D4C86C1DCA')
            (New-RuntimeFile 'nvngx_dlss.license.txt' '3027F23CA5A46DD9CB8183FBD522983A86F64D7DAAC5982912BF9F214671F294' 'bin/x64/nvngx_dlss.license.txt')
            (New-RuntimeFile 'reflex.license.txt' 'EBF83C07FB3B2939908C3795D887AFDE3161C89A28BA391724EFC784CE1BDABE' 'bin/x64/reflex.license.txt')
        )
    }
    MFG = @{
        Label = 'Universal MFG-Unlocker 1.7.3 (dashdogy/MFG-Unlocker)'
        Folder = 'mfg'
        Archive = 'https://github.com/dashdogy/MFG-Unlocker/releases/download/v1.7.3/MFGUnlocker-v1.7.3.zip'
        ArchiveSha256 = '004A22747FD00AA0EA906B5D9A6F2F7EF35578631B7F3849DA73CBA811CD1222'
        Files = @(
            (New-RuntimeFile 'MFGUnlocker.dll' 'AE31D1D40AD47C017E7A61C94B40EE828475EBC544BF4A84711C70B7FA46DB7C')
        )
    }
    FSR = @{
        Label = 'AMD FidelityFX SDK 2.4.0'
        Folder = 'fsr'
        Signer = 'Advanced Micro Devices'
        Base = $fsr
        Files = @(
            (New-RuntimeFile 'amd_fidelityfx_loader_dx12.dll' 'E2191D3C0828BE45EB8AFFD4E3EC0378F2293ADC345B772A7170EDCF3B021ECB' 'signedbin/amd_fidelityfx_loader_dx12.dll')
            (New-RuntimeFile 'amd_fidelityfx_upscaler_dx12.dll' 'AAD4FCCCCB29084A655F9A4F9F613BD22C8C03FB4A0F8840148CC6543B4CCACE' 'signedbin/amd_fidelityfx_upscaler_dx12.dll')
            (New-RuntimeFile 'amd_fidelityfx_framegeneration_dx12.dll' 'E6843252F58B0341A0D80F6A20BC0D840643EE95BC48C22CAC08745344577BB6' 'signedbin/amd_fidelityfx_framegeneration_dx12.dll')
            # FSR Ray Regeneration (LARP_RAYREGEN=1), RDNA 4 only.
            (New-RuntimeFile 'amd_fidelityfx_denoiser_dx12.dll' '4CA5182D5C8A855441E0C82673716E4776F9AFCFADFDB4225D2FC6113B0F853C' 'signedbin/amd_fidelityfx_denoiser_dx12.dll')
            (New-RuntimeFile 'LICENSE.md' '32357259B965D6A8001E9E508BA60EDA6034027C5923A7D226FFBAFF813C2BFB' 'docs/license.md')
        )
    }
    XeSS = @{
        Label = 'Intel XeSS SDK 3.0.2'
        Folder = 'xess'
        Signer = 'Intel Corporation'
        Archive = 'https://github.com/intel/xess/releases/download/v3.0.2/XeSS_SDK_3.0.2.zip'
        ArchiveSha256 = '88B8A373F30E33F3558A77A93E634F11B8132FC3047EA1A8EDEEAD32B8471990'
        Files = @(
            (New-RuntimeFile 'libxess.dll' '251659DD84A3E84DE67C886A4186E01F3ECA49B00641906FE38BB6B807E5D5B7' 'bin/libxess.dll')
            (New-RuntimeFile 'libxess_fg.dll' 'EC5E0C65E075570C6EDE72618BB666D0BE0C2E10B2EA9762C0FE8CB8E375AB27' 'bin/libxess_fg.dll')
            (New-RuntimeFile 'libxell.dll' 'D2030DCD694FDA8F2EC7E044B13E6DB8F0B56D4BA9113A5EFAD334E3F3DED8C7' 'bin/libxell.dll')
            (New-RuntimeFile 'LICENSE.txt' '784BE42C39A4A4D03CF85D88E15E59D75828FCA773CE45B8DBFFFBD7EAF208DF' 'LICENSE.txt')
        )
    }
    SDL3 = @{
        Label = 'SDL3 3.4.20'
        Archive = 'https://github.com/libsdl-org/SDL/releases/download/release-3.4.20/SDL3-3.4.20-win32-x64.zip'
        ArchiveSha256 = '368BED8B24E44AD9EA372990814F2343FCFB9E468ABB7F8F4A3BC146C7304752'
        Files = @(
            (New-RuntimeFile 'SDL3.dll' '66844F10251CC1C10619ED5D8E4E3224F564900EE6D69BA87D63DE782ADDAE40')
            (New-RuntimeFile 'sdl3-license.txt' '1C040B8271B37E5076359F8FD54240E371114112924D2DF81EF87C7D6A1DFDFD' 'LICENSE.txt')
        )
    }
}

function Get-VerificationError {
    param([string]$Path, [string]$Sha256, [string]$Signer)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return 'file is missing' }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash
    if ($actual -ne $Sha256) { return "SHA-256 is $actual, expected $Sha256" }
    if ($Signer -and [IO.Path]::GetExtension($Path) -eq '.dll') {
        $signature = Get-AuthenticodeSignature -LiteralPath $Path
        if ($signature.Status -ne 'Valid' -or
            $signature.SignerCertificate.Subject -notmatch ('^CN=' + [regex]::Escape($Signer) + '(,|$)')) {
            return "expected a valid Authenticode signature from $Signer (status: $($signature.Status))"
        }
    }
}

function Save-UpstreamFile {
    param([string]$Uri, [string]$Path)

    if ($curl) {
        & $curl.Source --location --fail --silent --show-error --retry 2 --proto '=https' --proto-redir '=https' --output $Path $Uri
        if ($LASTEXITCODE -ne 0) { throw "Download failed for '$Uri' (curl exit $LASTEXITCODE)." }
    } else {
        Invoke-WebRequest -Uri $Uri -OutFile $Path -UseBasicParsing
    }
}

function Get-LatestOgVodkaRelease {
    $endpoints = @(
        @{ Name = 'GitHub'; Url = 'https://api.github.com/repos/skuza-oss/vodka/releases/latest' }
    )
    $headers = @{ 'User-Agent' = 'VODKA-Launcher/latest'; 'Accept' = 'application/vnd.github+json' }
    $errors = @()
    foreach ($ep in $endpoints) {
        try {
            $rel = Invoke-RestMethod -Uri $ep.Url -Headers $headers -TimeoutSec 15
            if ($rel -and $rel.tag_name) { return $rel }
            $errors += "$($ep.Name): missing tag_name"
        } catch {
            $errors += "$($ep.Name): $($_.Exception.Message)"
        }
    }
    throw "Could not query latest OG VODKA release (skuza-oss/vodka): $($errors -join '; ')"
}

function Sync-LatestOgVodkaShaders {
    param([string]$DestRoot, [string]$Folder, [array]$FallbackFiles)

    $rel = Get-LatestOgVodkaRelease
    $tag = "$($rel.tag_name)".Trim()
    $zipAsset = $rel.assets | Where-Object { $_.name -ieq 'vodka-win64.zip' } | Select-Object -First 1
    $sumAsset = $rel.assets | Where-Object { $_.name -ieq 'SHA256SUMS.txt' } | Select-Object -First 1
    if (-not $zipAsset -or -not $sumAsset) {
        throw "OG VODKA $tag release is missing vodka-win64.zip or SHA256SUMS.txt."
    }
    $trustedHosts = @('github.com', 'api.github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com', 'codeload.github.com')
    foreach ($u in @($zipAsset.browser_download_url, $sumAsset.browser_download_url)) {
        $parsed = [Uri]$u
        if ($parsed.Scheme -ne 'https' -or $trustedHosts -notcontains $parsed.Host.ToLowerInvariant()) {
            throw "Refusing untrusted OG VODKA download URL: $u"
        }
    }

    $sumsText = Invoke-RestMethod -Uri $sumAsset.browser_download_url -Headers @{ 'User-Agent' = 'VODKA-Launcher/latest' } -TimeoutSec 15
    $expectedZipSha = $null
    foreach ($line in ("$sumsText" -split "`r?`n")) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith('#')) { continue }
        $parts = $trimmed -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[0] -match '^[0-9A-Fa-f]{64}$' -and $parts[1].TrimStart('*') -ieq 'vodka-win64.zip') {
            $expectedZipSha = $parts[0].ToLowerInvariant()
            break
        }
    }
    if (-not $expectedZipSha) { throw "OG VODKA $tag SHA256SUMS.txt did not list vodka-win64.zip." }

    $manifestPath = Join-Path $DestRoot 'shader-pack-manifest.json'
    $prevManifest = $null
    if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
        try { $prevManifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json } catch { }
    }
    if ($prevManifest -and $prevManifest.tag -eq $tag -and "$($prevManifest.archiveSha256)".ToLowerInvariant() -eq $expectedZipSha -and $prevManifest.files) {
        $allOk = $true
        foreach ($prop in $prevManifest.files.PSObject.Properties) {
            if (Get-VerificationError (Join-Path $Folder $prop.Name) "$($prop.Value)" $null) {
                $allOk = $false
                break
            }
        }
        if ($allOk) {
            Write-Host "OG VODKA replacement shaders ($tag) are already verified in '$Folder'."
            return
        }
    }

    if (-not $PSCmdlet.ShouldProcess($Folder, "Download and verify OG VODKA $tag replacement shaders")) { return }

    $tempRoot = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).Path
    $stage = Join-Path $tempRoot ('larp-runtimes-' + [guid]::NewGuid().ToString('N'))
    $zip = $null
    try {
        New-Item -ItemType Directory -Path $stage | Out-Null
        Write-Host "Downloading OG VODKA $tag replacement shaders..."
        $archive = Join-Path $stage 'archive.part'
        Save-UpstreamFile $zipAsset.browser_download_url $archive
        $problem = Get-VerificationError $archive $expectedZipSha $null
        if ($problem) { throw "OG VODKA $tag archive failed verification: $problem." }

        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        $extracted = [ordered]@{}
        $hasDxil = $false
        foreach ($entry in $zip.Entries) {
            if (-not $entry.Name) { continue }
            $norm = $entry.FullName.Replace('\', '/')
            if (-not $norm.StartsWith('shader-replace/')) { continue }
            $name = $norm.Substring('shader-replace/'.Length)
            if (-not $name -or $name.StartsWith('.') -or $name.Contains('/') -or $name.Contains('..') -or $name -notmatch '^[0-9A-Za-z._-]+$') { continue }
            $stagedFile = Join-Path $stage $name
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $stagedFile, $true)
            $sha = (Get-FileHash -Algorithm SHA256 -LiteralPath $stagedFile).Hash.ToLowerInvariant()
            $extracted[$name] = $sha
            if ($name.ToLowerInvariant().EndsWith('.dxil')) { $hasDxil = $true }
        }
        if (-not $hasDxil) { throw "OG VODKA $tag archive contained no shader-replace/*.dxil files." }

        [IO.Directory]::CreateDirectory($Folder) | Out-Null
        $keepLower = @{}
        foreach ($name in $extracted.Keys) {
            $target = Join-Path $Folder $name
            $part = "$target.$([guid]::NewGuid().ToString('N')).part"
            try {
                [IO.File]::Copy((Join-Path $stage $name), $part)
                if ([IO.File]::Exists($target)) {
                    [IO.File]::Replace($part, $target, [NullString]::Value)
                } else {
                    [IO.File]::Move($part, $target)
                }
            } finally {
                [IO.File]::Delete($part)
            }
            $keepLower[$name.ToLowerInvariant()] = $true
        }

        $prevNames = @()
        if ($prevManifest -and $prevManifest.files) {
            $prevNames = @($prevManifest.files.PSObject.Properties | ForEach-Object { $_.Name })
        } elseif ($FallbackFiles) {
            $prevNames = @($FallbackFiles | ForEach-Object { $_.Name })
        }
        foreach ($old in $prevNames) {
            if (-not $keepLower.ContainsKey($old.ToLowerInvariant())) {
                $oldPath = Join-Path $Folder $old
                if (Test-Path -LiteralPath $oldPath -PathType Leaf) { Remove-Item -LiteralPath $oldPath -Force -ErrorAction SilentlyContinue }
            }
        }

        $manifestObj = [ordered]@{
            tag = $tag
            archiveSha256 = $expectedZipSha
            files = $extracted
        }
        $manifestJson = ($manifestObj | ConvertTo-Json -Depth 4) + "`n"
        Set-Content -LiteralPath $manifestPath -Value $manifestJson -Encoding utf8
        Write-Host "Installed OG VODKA $tag replacement shaders ($($extracted.Count) files) into '$Folder'."
    } finally {
        if ($zip) { $zip.Dispose() }
        if ([IO.Directory]::Exists($stage)) {
            $resolvedStage = (Resolve-Path -LiteralPath $stage).Path
            $resolvedParent = Split-Path -Parent $resolvedStage
            $separator = [IO.Path]::DirectorySeparatorChar
            if ($resolvedStage -eq $stage -and $resolvedParent.TrimEnd($separator) -eq $tempRoot.TrimEnd($separator)) {
                Remove-Item -LiteralPath $resolvedStage -Recurse -Force -Confirm:$false
            }
        }
    }
}

$Destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
# PATH can hold more than one curl.exe (Windows' own and Git's): take the first.
$curl = Get-Command curl.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
$previousTls = [Net.ServicePointManager]::SecurityProtocol
try {
    [Net.ServicePointManager]::SecurityProtocol = $previousTls -bor [Net.SecurityProtocolType]::Tls12
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    foreach ($component in ($Components | Select-Object -Unique)) {
        $runtime = $runtimes[$component]
        $folder = if ($runtime.Folder) { Join-Path $Destination $runtime.Folder } else { $Destination }
        if ($runtime.LatestOgVodka) {
            Sync-LatestOgVodkaShaders -DestRoot $Destination -Folder $folder -FallbackFiles $runtime.Files
            continue
        }
        if (-not $runtime.Files) { throw "$($runtime.Label): no file list (shader-pack.sha256 is missing beside this script)." }
        $missing = @($runtime.Files | Where-Object {
            Get-VerificationError (Join-Path $folder $_.Name) $_.Sha256 $runtime.Signer
        })
        if ($missing.Count -eq 0) {
            Write-Host "$($runtime.Label) is already verified in '$folder'."
            continue
        }
        if (-not $PSCmdlet.ShouldProcess($folder, "Download and verify $($runtime.Label)")) { continue }

        $tempRoot = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).Path
        $stage = Join-Path $tempRoot ('larp-runtimes-' + [guid]::NewGuid().ToString('N'))
        $zip = $null
        try {
            New-Item -ItemType Directory -Path $stage | Out-Null
            Write-Host "Downloading $($runtime.Label)..."
            if ($runtime.Archive) {
                $archive = Join-Path $stage 'archive.part'
                Save-UpstreamFile $runtime.Archive $archive
                $problem = Get-VerificationError $archive $runtime.ArchiveSha256
                if ($problem) { throw "$($runtime.Label) archive failed verification: $problem." }
                $zip = [IO.Compression.ZipFile]::OpenRead($archive)
            }

            foreach ($file in $missing) {
                $stagedFile = Join-Path $stage $file.Name
                [IO.Directory]::CreateDirectory((Split-Path -Parent $stagedFile)) | Out-Null
                if ($zip) {
                    $entry = $zip.GetEntry($file.Source)
                    if (-not $entry) { throw "The archive does not contain '$($file.Source)'." }
                    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $stagedFile)
                } else {
                    Save-UpstreamFile "$($runtime.Base)/$($file.Source)" $stagedFile
                }
                $problem = Get-VerificationError $stagedFile $file.Sha256 $runtime.Signer
                if ($problem) { throw "$($file.Name) failed verification: $problem." }
            }

            foreach ($file in $missing) {
                $target = Join-Path $folder $file.Name
                [IO.Directory]::CreateDirectory((Split-Path -Parent $target)) | Out-Null
                $part = "$target.$([guid]::NewGuid().ToString('N')).part"
                try {
                    [IO.File]::Copy((Join-Path $stage $file.Name), $part)
                    if ([IO.File]::Exists($target)) {
                        [IO.File]::Replace($part, $target, [NullString]::Value)
                    } else {
                        [IO.File]::Move($part, $target)
                    }
                } finally {
                    [IO.File]::Delete($part)
                }
            }
            Write-Host "Verified runtime files are in '$folder'."
        } finally {
            if ($zip) { $zip.Dispose() }
            if ([IO.Directory]::Exists($stage)) {
                $resolvedStage = (Resolve-Path -LiteralPath $stage).Path
                $resolvedParent = Split-Path -Parent $resolvedStage
                $separator = [IO.Path]::DirectorySeparatorChar
                if ($resolvedStage -eq $stage -and $resolvedParent.TrimEnd($separator) -eq $tempRoot.TrimEnd($separator)) {
                    Remove-Item -LiteralPath $resolvedStage -Recurse -Force -Confirm:$false
                }
            }
        }
    }
} finally {
    [Net.ServicePointManager]::SecurityProtocol = $previousTls
}
