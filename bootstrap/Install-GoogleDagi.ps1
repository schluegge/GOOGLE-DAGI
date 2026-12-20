#Requires -Version 7.0

<#
.SYNOPSIS
    Builds and registers GOOGLE-DAGI from this repository on Windows (single action, idempotent).
.DESCRIPTION
    Unlike the v13 monolith, nothing is embedded: the repository is the single source of truth.
    1. Anchors build output, CARGO_HOME, RUSTUP_HOME and TEMP on the largest non-system volume.
    2. Provisions Rust (winget Rustup) and MSVC Build Tools only when missing; rust-toolchain.toml pins the compiler.
    3. Hash-gated release build of dagi-cockpit (skipped when sources and binary are unchanged).
    4. Deploys the MV3 extension with a persistent key so its ID never changes between runs.
    5. Registers the Chrome Native Messaging host under HKCU (no admin rights needed).
    6. Launches the cockpit for the chosen workspace.
    On failure: writes .factory/last_bootstrap_error.txt, copies a compact diagnostic to the clipboard,
    and posts it to http://127.0.0.1:9420/outbox when that local listener is running.
.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File .\bootstrap\Install-GoogleDagi.ps1 -Workspace E:\projects\demo
#>
[CmdletBinding()]
param(
    [string]$Workspace = '',
    [ValidateRange(1, 12)][int]$WorkerTabs = 3,
    [ValidateRange(1024, 65535)][int]$BridgePort = 49222,
    [switch]$DisableShadowGit,
    [switch]$ForceRebuild,
    [switch]$NoLaunch,
    [string]$RepoRoot = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$HostName = 'com.googledagi.cockpit'

function Test-PowerShellAstClean {
    param([Parameter(Mandatory)][string]$FilePath)
    $Tokens = $null
    $ParseErrors = $null
    $null = [System.Management.Automation.Language.Parser]::ParseFile($FilePath, [ref]$Tokens, [ref]$ParseErrors)
    if ($null -ne $ParseErrors -and $ParseErrors.Count -gt 0) {
        $Details = $ParseErrors | ForEach-Object { "Line $($_.Extent.StartLineNumber), Col $($_.Extent.StartColumnNumber): $($_.Message)" }
        throw ("PowerShell AST parse error in '$FilePath':`n" + ($Details -join "`n"))
    }
}

function Write-Utf8LfText {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][AllowEmptyString()][string]$Content
    )
    $Parent = Split-Path -Path $Path -Parent
    if ($Parent -and -not (Test-Path -LiteralPath $Parent)) {
        New-Item -ItemType Directory -Path $Parent -Force | Out-Null
    }
    $Normalized = $Content -replace "`r`n", "`n"
    if (-not $Normalized.EndsWith("`n")) { $Normalized += "`n" }
    [System.IO.File]::WriteAllText($Path, $Normalized, $Utf8NoBom)
}

function Test-DirectoryWritable {
    param([Parameter(Mandatory)][string]$DirPath)
    try {
        if (-not (Test-Path -LiteralPath $DirPath)) { New-Item -ItemType Directory -Path $DirPath -Force | Out-Null }
        $Probe = Join-Path $DirPath ('.write_probe_' + [guid]::NewGuid().ToString('N'))
        [System.IO.File]::WriteAllText($Probe, 'ok', $Utf8NoBom)
        Remove-Item -LiteralPath $Probe -Force
        return $true
    } catch {
        Write-Verbose "Not writable: $DirPath ($($_.Exception.Message))"
        return $false
    }
}

function Resolve-WritableBuildRoot {
    $SysDrive = ($env:SystemDrive).TrimEnd('\')
    $Candidates = Get-PSDrive -PSProvider FileSystem |
        Where-Object { $_.Free -gt 5GB -and ($_.Root.TrimEnd('\') -ne $SysDrive) } |
        Sort-Object Free -Descending
    foreach ($Drive in $Candidates) {
        $Candidate = Join-Path $Drive.Root 'DarkFactoryBuild\google-dagi'
        if (Test-DirectoryWritable -DirPath $Candidate) { return $Candidate }
    }
    $Fallback = Join-Path $env:LOCALAPPDATA 'DarkFactoryBuild\google-dagi'
    if (Test-DirectoryWritable -DirPath $Fallback) { return $Fallback }
    throw 'No writable volume with more than 5 GB free was found.'
}

function Invoke-NativeChecked {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @(),
        [Parameter(Mandatory)][string]$WorkingDirectory,
        [string]$LogPath = ''
    )
    Push-Location $WorkingDirectory
    try {
        $Out = & $FilePath @Arguments 2>&1 | Out-String
        $Code = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    if ($LogPath) { Write-Utf8LfText -Path $LogPath -Content $Out }
    if ($Code -ne 0) { throw "'$FilePath $($Arguments -join ' ')' failed (exit $Code).`n$Out" }
    return $Out
}

function Install-RustAndMsvcToolchain {
    param([Parameter(Mandatory)][string]$CargoHome)
    $CargoBin = Join-Path $CargoHome 'bin'
    if ($env:PATH -notlike "*$CargoBin*") { $env:PATH = "$CargoBin;$env:PATH" }
    if (-not (Get-Command 'cargo' -ErrorAction SilentlyContinue)) {
        if (-not (Get-Command 'winget' -ErrorAction SilentlyContinue)) {
            throw "Neither 'cargo' nor 'winget' is available. Install Rust from https://rustup.rs/ and rerun."
        }
        Write-Host '[setup] Installing Rustup via winget...' -ForegroundColor Yellow
        & winget install --id Rustlang.Rustup -e --silent --accept-package-agreements --accept-source-agreements
        if ($LASTEXITCODE -ne 0) { throw "winget could not install Rustup (exit $LASTEXITCODE)." }
        $env:PATH = "$CargoBin;$env:PATH"
        if (-not (Get-Command 'cargo' -ErrorAction SilentlyContinue)) { throw "Rustup installed but 'cargo' is not on PATH ($CargoBin)." }
    }
    $HasLink = $null -ne (Get-Command 'link.exe' -ErrorAction SilentlyContinue)
    $VsWhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $HasVsCpp = $false
    if (Test-Path -LiteralPath $VsWhere) {
        $VsInstall = & $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        $HasVsCpp = -not [string]::IsNullOrWhiteSpace($VsInstall)
    }
    if (-not $HasLink -and -not $HasVsCpp) {
        if (-not (Get-Command 'winget' -ErrorAction SilentlyContinue)) { throw 'MSVC C++ Build Tools are required (link.exe) and winget is unavailable.' }
        Write-Host '[setup] Installing VS 2022 C++ Build Tools via winget...' -ForegroundColor Yellow
        & winget install --id Microsoft.VisualStudio.2022.BuildTools -e --silent --accept-package-agreements --accept-source-agreements --override '--quiet --wait --norestart --nocache --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
        if ($LASTEXITCODE -ne 0) { throw "winget could not install the C++ Build Tools (exit $LASTEXITCODE)." }
    }
}

function Get-CompositeSha256 {
    param([Parameter(Mandatory)][string[]]$Paths)
    $Sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $Stream = [System.IO.MemoryStream]::new()
        foreach ($P in ($Paths | Sort-Object)) {
            $NameBytes = [System.Text.Encoding]::UTF8.GetBytes($P)
            $Stream.Write($NameBytes, 0, $NameBytes.Length)
            $Bytes = [System.IO.File]::ReadAllBytes($P)
            $Stream.Write($Bytes, 0, $Bytes.Length)
        }
        $Stream.Position = 0
        return ([BitConverter]::ToString($Sha.ComputeHash($Stream)) -replace '-', '').ToLowerInvariant()
    } finally {
        $Sha.Dispose()
    }
}

function Get-ExtensionIdentity {
    # Chrome's ID for an unpacked extension with a "key": first 16 bytes of SHA-256(SPKI DER), hex mapped to 'a'..'p'.
    param([Parameter(Mandatory)][string]$IdentityFile)
    if (Test-Path -LiteralPath $IdentityFile) {
        $Saved = Get-Content -LiteralPath $IdentityFile -Raw | ConvertFrom-Json
        return @{ PublicKeyBase64 = [string]$Saved.PublicKeyBase64; ExtensionId = [string]$Saved.ExtensionId }
    }
    $Rsa = [System.Security.Cryptography.RSA]::Create(2048)
    $Sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $Spki = $Rsa.ExportSubjectPublicKeyInfo()
        $Digest = $Sha.ComputeHash($Spki)
        $Sb = [System.Text.StringBuilder]::new(32)
        for ($i = 0; $i -lt 16; $i++) {
            $null = $Sb.Append([char]([int][char]'a' + (($Digest[$i] -shr 4) -band 0x0F)))
            $null = $Sb.Append([char]([int][char]'a' + ($Digest[$i] -band 0x0F)))
        }
        $Identity = @{ PublicKeyBase64 = [Convert]::ToBase64String($Spki); ExtensionId = $Sb.ToString() }
        Write-Utf8LfText -Path $IdentityFile -Content ($Identity | ConvertTo-Json)
        return $Identity
    } finally {
        $Sha.Dispose()
        $Rsa.Dispose()
    }
}

function Publish-FailureReport {
    param(
        [Parameter(Mandatory)][System.Management.Automation.ErrorRecord]$ErrorRecord,
        [string]$FactoryDir = '',
        [string]$CompileLog = ''
    )
    $Lines = [System.Collections.Generic.List[string]]::new()
    $Lines.Add('GOOGLE-DAGI BOOTSTRAP FAILURE ' + (Get-Date -Format o))
    $Lines.Add('Script line: ' + $ErrorRecord.InvocationInfo.ScriptLineNumber)
    $Lines.Add($ErrorRecord.Exception.Message)
    if ($CompileLog -and (Test-Path -LiteralPath $CompileLog)) {
        $Log = Get-Content -LiteralPath $CompileLog
        $Lines.Add('--- compiler log: first 15 lines ---')
        $Log | Select-Object -First 15 | ForEach-Object { $Lines.Add($_) }
        $Lines.Add('--- compiler log: last 25 lines ---')
        $Log | Select-Object -Last 25 | ForEach-Object { $Lines.Add($_) }
    }
    $Report = $Lines -join "`n"
    if ($FactoryDir) { Write-Utf8LfText -Path (Join-Path $FactoryDir 'last_bootstrap_error.txt') -Content $Report }
    try {
        $Report | Set-Clipboard
    } catch {
        Write-Warning "Clipboard unavailable: $($_.Exception.Message)"
    }
    try {
        $Body = @{ source = 'google-dagi-bootstrap'; report = $Report } | ConvertTo-Json
        Invoke-RestMethod -Uri 'http://127.0.0.1:9420/outbox' -Method Post -ContentType 'application/json' -Body $Body -TimeoutSec 2 | Out-Null
    } catch {
        Write-Verbose "Outbox listener not reachable: $($_.Exception.Message)"
    }
    return $Report
}

$FactoryDir = ''
$CompileLog = ''
try {
    if ($PSCommandPath) { Test-PowerShellAstClean -FilePath $PSCommandPath }
    if (-not $IsWindows) { throw 'This installer targets Windows (Chrome Native Messaging registration uses HKCU).' }

    if ([string]::IsNullOrWhiteSpace($RepoRoot)) { $RepoRoot = Split-Path -Path $PSScriptRoot -Parent }
    $RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path
    foreach ($Required in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'extension\manifest.json', 'extension\background.js', 'extension\content.js')) {
        if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot $Required))) { throw "Repository file missing: $Required (is -RepoRoot correct?)" }
    }

    # 1. Volume anchoring
    $Root = Resolve-WritableBuildRoot
    if ([string]::IsNullOrWhiteSpace($Workspace)) { $Workspace = Join-Path $Root 'workspace' }
    $Forbidden = @($env:SystemRoot, $env:ProgramFiles, ${env:ProgramFiles(x86)}) | Where-Object { $_ }
    foreach ($Prefix in $Forbidden) {
        if ($Workspace.StartsWith($Prefix, [System.StringComparison]::OrdinalIgnoreCase)) { throw "Workspace inside a protected OS path is not allowed: $Workspace" }
    }
    if (-not (Test-Path -LiteralPath $Workspace)) { New-Item -ItemType Directory -Path $Workspace -Force | Out-Null }
    $Workspace = (Resolve-Path -LiteralPath $Workspace).Path
    $FactoryDir = Join-Path $Workspace '.factory'

    $env:CARGO_TARGET_DIR = Join-Path $Root 'target'
    $env:CARGO_HOME = Join-Path $Root 'cargo-home'
    $env:RUSTUP_HOME = Join-Path $Root 'rustup-home'
    $env:TEMP = Join-Path $Root 'tmp'
    $env:TMP = $env:TEMP
    $env:CARGO_INCREMENTAL = '0'
    $ExtDir = Join-Path $Root 'extension'
    foreach ($D in @($FactoryDir, $ExtDir, $env:CARGO_TARGET_DIR, $env:CARGO_HOME, $env:RUSTUP_HOME, $env:TEMP)) {
        if (-not (Test-Path -LiteralPath $D)) { New-Item -ItemType Directory -Path $D -Force | Out-Null }
    }
    Write-Host "[1/5] Build root: $Root | Workspace: $Workspace" -ForegroundColor Cyan

    # 2. Toolchain
    Install-RustAndMsvcToolchain -CargoHome $env:CARGO_HOME

    # 3. Hash-gated build
    $CockpitExe = Join-Path $env:CARGO_TARGET_DIR 'release\dagi-cockpit.exe'
    $HashInputs = @(
        Get-ChildItem -LiteralPath $RepoRoot -File | Where-Object { $_.Name -in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml') }
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'cockpit') -Recurse -File -Include '*.rs', 'Cargo.toml'
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'crates') -Recurse -File -Include '*.rs', 'Cargo.toml'
    ) | ForEach-Object { $_.FullName }
    $BuildHash = Get-CompositeSha256 -Paths $HashInputs
    $HashFile = Join-Path $Root '.build_sha256'
    $PrevHash = if (Test-Path -LiteralPath $HashFile) { (Get-Content -LiteralPath $HashFile -Raw).Trim() } else { '' }
    $CompileLog = Join-Path $Root 'last_compile_error.txt'
    if ($ForceRebuild -or $PrevHash -ne $BuildHash -or -not (Test-Path -LiteralPath $CockpitExe)) {
        Write-Host '[2/5] Building dagi-cockpit (release, --locked)...' -ForegroundColor Cyan
        $null = Invoke-NativeChecked -FilePath 'cargo' -Arguments @('build', '--release', '--locked', '-p', 'dagi-cockpit') -WorkingDirectory $RepoRoot -LogPath $CompileLog
        Write-Utf8LfText -Path $HashFile -Content $BuildHash
    } else {
        Write-Host '[2/5] Sources unchanged; reusing existing dagi-cockpit build.' -ForegroundColor Green
    }

    # 4. Extension deployment with a stable ID
    Write-Host '[3/5] Deploying Chrome extension...' -ForegroundColor Cyan
    $Identity = Get-ExtensionIdentity -IdentityFile (Join-Path $Root 'extension_identity.json')
    foreach ($Js in @('background.js', 'content.js')) {
        Copy-Item -LiteralPath (Join-Path $RepoRoot "extension\$Js") -Destination (Join-Path $ExtDir $Js) -Force
    }
    $Manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'extension\manifest.json') -Raw | ConvertFrom-Json -AsHashtable
    $Manifest['key'] = $Identity.PublicKeyBase64
    Write-Utf8LfText -Path (Join-Path $ExtDir 'manifest.json') -Content ($Manifest | ConvertTo-Json -Depth 8)

    # 5. Native messaging host
    Write-Host '[4/5] Registering native messaging host...' -ForegroundColor Cyan
    $GitMode = if ($DisableShadowGit) { 'no-git' } else { 'use-git' }
    $Bat = Join-Path $ExtDir 'launch_native_host.bat'
    $BatText = "@echo off`r`n`"$CockpitExe`" `"$Workspace`" `"$GitMode`" `"$WorkerTabs`" `"$BridgePort`" --native-host`r`n"
    [System.IO.File]::WriteAllText($Bat, $BatText, $Utf8NoBom)
    $NmhPath = Join-Path $ExtDir "$HostName.json"
    $Nmh = [ordered]@{
        name            = $HostName
        description     = 'GOOGLE-DAGI cockpit native messaging host'
        path            = $Bat
        type            = 'stdio'
        allowed_origins = @("chrome-extension://$($Identity.ExtensionId)/")
    }
    Write-Utf8LfText -Path $NmhPath -Content ($Nmh | ConvertTo-Json -Depth 4)
    $RegKey = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName"
    if (-not (Test-Path -LiteralPath $RegKey)) { New-Item -Path $RegKey -Force | Out-Null }
    Set-ItemProperty -Path $RegKey -Name '(Default)' -Value $NmhPath

    # 6. Launch
    if (-not $NoLaunch) {
        Write-Host '[5/5] Launching cockpit...' -ForegroundColor Cyan
        Start-Process -FilePath $CockpitExe -ArgumentList @("`"$Workspace`"", $GitMode, "$WorkerTabs", "$BridgePort") -WorkingDirectory $Workspace
    }
    Write-Host ''
    Write-Host "Ready. Extension ID: $($Identity.ExtensionId)" -ForegroundColor Green
    Write-Host "One-time: chrome://extensions > Developer mode > Load unpacked > $ExtDir" -ForegroundColor Green
} catch {
    $Report = Publish-FailureReport -ErrorRecord $_ -FactoryDir $FactoryDir -CompileLog $CompileLog
    Write-Host $Report -ForegroundColor Red
    exit 1
}
