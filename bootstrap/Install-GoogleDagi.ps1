#Requires -Version 7.0

<#
.SYNOPSIS
    Builds and registers GOOGLE-DAGI from this repository on Windows (single action, idempotent).
.DESCRIPTION
    Unlike the v13 monolith, nothing is embedded: the repository is the single source of truth.
    1. Anchors build output and TEMP on the largest fixed non-system drive (falls back to LOCALAPPDATA).
    2. Provisions MSVC Build Tools (winget) and rustup only when missing, reusing an existing rustup;
       installs the compiler pinned in rust-toolchain.toml.
    3. Hash-gated release build of dagi-cockpit (skipped when sources and binary are unchanged).
    4. Checks Chrome (144+ needed): the cockpit attaches to your own signed-in Chrome over the
       DevTools protocol once chrome://inspect/#remote-debugging is switched on (one time).
    5. Fallback until attach is proven on this PC: deploys the MV3 extension with a persistent key
       and registers its Native Messaging host under HKCU (no admin rights needed).
    6. Launches the cockpit for the chosen workspace.
    On failure: writes .factory/last_bootstrap_error.txt, copies a compact diagnostic to the clipboard,
    and posts it to http://127.0.0.1:9420/outbox when that local listener is running. It also files
    the failure as a GitHub issue, with secrets, e-mail addresses and home folders removed and
    repeats folded into one issue (docs/ERROR_REPORTS.md; opt out in .factory\REPORTING.json).
    Run from anywhere else (a copy saved outside the clone, or pasted into a console) it first
    installs git if needed, clones or updates the repository in
    <drive>:\DarkFactoryBuild\src\GOOGLE-DAGI and hands over to that clone's installer.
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
    [string]$RepoRoot = '',
    [string]$RepoUrl = 'https://github.com/schluegge/GOOGLE-DAGI.git',
    # Chrome user-data folder to attach to (default: the everyday profile root).
    [string]$ChromeUserDataDir = '',
    # Tests a new build must pass before it replaces the last good one.
    [ValidateSet('Quick', 'Full', 'None')][string]$Checks = 'Quick',
    # Promoted builds kept under <build root>\builds (the newest is the one that runs).
    [ValidateRange(1, 20)][int]$KeepBuilds = 3,
    # Daily Task Scheduler run (as you, no admin) that updates and rebuilds without launching.
    [switch]$RegisterNightlyUpdate,
    [ValidatePattern('^([01]\d|2[0-3]):[0-5]\d$')][string]$NightlyAt = '03:00',
    [switch]$UnregisterNightlyUpdate,
    # Start menu and desktop entries that update (when online) and then start the cockpit.
    [switch]$InstallShortcut,
    # Zip the checked build and upload it as a GitHub release with the GitHub CLI.
    [switch]$PublishRelease
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$HostName = 'com.googledagi.cockpit'
$RequiredRepoFiles = @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'extension\manifest.json', 'extension\background.js', 'extension\content.js', 'extension\cdp_shim.js')
$MinChromeMajor = 144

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

function Get-FixedDataDrive {
    # Largest fixed, ready, non-system drive with more than $MinFree free. Removable sticks, network
    # shares and optical drives are skipped: a build root there breaks when the device goes away.
    param([long]$MinFree = 5GB)
    $SysDrive = "$env:SystemDrive".TrimEnd('\')
    [System.IO.DriveInfo]::GetDrives() |
        Where-Object { $_.IsReady -and $_.DriveType -eq [System.IO.DriveType]::Fixed } |
        Where-Object { $_.AvailableFreeSpace -gt $MinFree -and $_.RootDirectory.FullName.TrimEnd('\') -ne $SysDrive } |
        Sort-Object AvailableFreeSpace -Descending |
        ForEach-Object { $_.RootDirectory.FullName }
}

function Resolve-WritableBuildRoot {
    foreach ($DriveRoot in @(Get-FixedDataDrive)) {
        $Candidate = Join-Path $DriveRoot 'DarkFactoryBuild\google-dagi'
        if (Test-DirectoryWritable -DirPath $Candidate) { return $Candidate }
    }
    if (-not $env:LOCALAPPDATA) { throw 'No fixed data drive with more than 5 GB free, and LOCALAPPDATA is not set.' }
    $Fallback = Join-Path $env:LOCALAPPDATA 'DarkFactoryBuild\google-dagi'
    if (Test-DirectoryWritable -DirPath $Fallback) { return $Fallback }
    throw 'No writable volume with more than 5 GB free was found.'
}

function Invoke-NativeChecked {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @(),
        [Parameter(Mandatory)][string]$WorkingDirectory,
        [string]$LogPath = '',
        [switch]$Quiet
    )
    # Tools such as cargo write progress to stderr. Under 'Stop', PowerShell 7.0/7.1 turns each
    # redirected stderr line into a terminating error, so the exit code alone decides success here.
    $ErrorActionPreference = 'Continue'
    $Collected = [System.Collections.Generic.List[string]]::new()
    Push-Location $WorkingDirectory
    try {
        # Stream every line as it arrives: a silent 15-minute build looks like a hang.
        & $FilePath @Arguments 2>&1 | ForEach-Object {
            $Line = "$_"
            $Collected.Add($Line)
            if ($Quiet) { Write-Verbose $Line } else { Write-Host "    $Line" }
        }
        $Code = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    $Out = $Collected -join "`n"
    if ($LogPath) { Write-Utf8LfText -Path $LogPath -Content $Out }
    if ($Code -ne 0) { throw "'$FilePath $($Arguments -join ' ')' failed (exit $Code).`n$Out" }
    return $Out
}

function Test-RepoRoot {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path)) { return $false }
    foreach ($Required in $RequiredRepoFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $Path $Required))) { return $false }
    }
    return $true
}

function Find-RepoRoot {
    # Run as a file, the repository is the script folder's parent. Pasted into a console or run
    # from a string, there is no script path: look in the current folder and its parent, then where
    # Get-GoogleDagi.ps1 clones (<fixed drive>\DarkFactoryBuild\src\GOOGLE-DAGI, LOCALAPPDATA).
    $Candidates = [System.Collections.Generic.List[string]]::new()
    if ($PSScriptRoot) { $Candidates.Add((Split-Path -Path $PSScriptRoot -Parent)) }
    $Here = (Get-Location).ProviderPath
    if ($Here) {
        $Candidates.Add($Here)
        $Candidates.Add((Split-Path -Path $Here -Parent))
    }
    foreach ($DriveRoot in @(Get-FixedDataDrive -MinFree 0)) { $Candidates.Add((Join-Path $DriveRoot 'DarkFactoryBuild\src\GOOGLE-DAGI')) }
    if ($env:LOCALAPPDATA) { $Candidates.Add((Join-Path $env:LOCALAPPDATA 'DarkFactoryBuild\src\GOOGLE-DAGI')) }
    foreach ($Candidate in $Candidates) {
        if (Test-RepoRoot -Path $Candidate) { return $Candidate }
    }
    return ''
}

function Get-PwshPath {
    # The running pwsh executable; a bare "$PSHOME\pwsh" relies on extension guessing on Windows.
    $Self = [Environment]::ProcessPath
    if ($Self -and [IO.Path]::GetFileNameWithoutExtension($Self) -eq 'pwsh') { return $Self }
    return Join-Path $PSHOME ($(if ($IsWindows) { 'pwsh.exe' } else { 'pwsh' }))
}

function Get-DefaultSourceDir {
    # Never <drive>:\DarkFactoryBuild\google-dagi: Windows paths ignore case and that is the build root.
    $Base = @(Get-FixedDataDrive) | Select-Object -First 1
    if (-not $Base) {
        if (-not $env:LOCALAPPDATA) { throw 'No fixed data drive with more than 5 GB free, and LOCALAPPDATA is not set.' }
        $Base = $env:LOCALAPPDATA
    }
    return Join-Path $Base 'DarkFactoryBuild\src\GOOGLE-DAGI'
}

function Initialize-GitTool {
    if (Get-Command 'git' -ErrorAction SilentlyContinue) { return }
    if (-not (Get-Command 'winget' -ErrorAction SilentlyContinue)) {
        throw 'git is missing and winget is unavailable. Install Git for Windows from https://git-scm.com/download/win and rerun.'
    }
    Write-Host '[setup] Installing Git for Windows via winget...' -ForegroundColor Yellow
    & winget install --id Git.Git -e --silent --accept-package-agreements --accept-source-agreements
    $WingetCode = $LASTEXITCODE
    $GitCmd = Join-Path "$env:ProgramFiles" 'Git\cmd'
    if (Test-Path -LiteralPath (Join-Path $GitCmd 'git.exe')) { $env:PATH = "$GitCmd;$env:PATH" }
    if (-not (Get-Command 'git' -ErrorAction SilentlyContinue)) {
        throw "Git is still not available after winget (exit $WingetCode). Install it from https://git-scm.com/download/win and rerun."
    }
}

function Sync-SourceClone {
    # Returns the path of an up-to-date clone: an existing one (fast-forwarded when possible) or a
    # fresh clone. Git output goes to the console only, never into the return value.
    param(
        [Parameter(Mandatory)][string]$RepoUrl,
        [string]$SourceDir = ''
    )
    Initialize-GitTool
    if ([string]::IsNullOrWhiteSpace($SourceDir)) { $SourceDir = Find-RepoRoot }
    if ([string]::IsNullOrWhiteSpace($SourceDir)) { $SourceDir = Get-DefaultSourceDir }
    if (Test-Path -LiteralPath (Join-Path $SourceDir '.git')) {
        Write-Host "[source] Updating $SourceDir" -ForegroundColor Cyan
        try {
            $null = Invoke-NativeChecked -FilePath 'git' -Arguments @('-C', $SourceDir, 'pull', '--ff-only') -WorkingDirectory $SourceDir
        } catch {
            Write-Warning "Could not fast-forward $SourceDir; continuing with its current files. $($_.Exception.Message)"
        }
    } else {
        if ((Test-Path -LiteralPath $SourceDir) -and @(Get-ChildItem -LiteralPath $SourceDir -Force).Count -gt 0) {
            throw "$SourceDir exists, is not empty and is not a git clone. Move it away and rerun."
        }
        $Parent = Split-Path -Path $SourceDir -Parent
        if (-not (Test-Path -LiteralPath $Parent)) { New-Item -ItemType Directory -Path $Parent -Force | Out-Null }
        Write-Host "[source] Cloning $RepoUrl into $SourceDir" -ForegroundColor Cyan
        $null = Invoke-NativeChecked -FilePath 'git' -Arguments @('clone', $RepoUrl, $SourceDir) -WorkingDirectory $Parent
    }
    if (-not (Test-RepoRoot -Path $SourceDir)) { throw "$SourceDir does not contain the GOOGLE-DAGI files after clone or update." }
    return (Resolve-Path -LiteralPath $SourceDir).Path
}

function Get-VsWherePath {
    # vswhere ships with every Visual Studio 2017+ installer under Program Files (x86), ARM64
    # included. Never build a path from an environment variable that may be unset.
    foreach ($Base in @(${env:ProgramFiles(x86)}, $env:ProgramFiles) | Where-Object { $_ }) {
        $Candidate = Join-Path $Base 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (Test-Path -LiteralPath $Candidate) { return $Candidate }
    }
    return ''
}

function Test-MsvcBuildTools {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSUseSingularNouns', '', Justification = 'Build Tools is the product name; the test suite calls this name.')]
    param()
    $VsWhere = Get-VsWherePath
    if (-not $VsWhere) { return $false }
    $Install = & $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    return -not [string]::IsNullOrWhiteSpace("$Install")
}

function Initialize-MsvcBuildTools {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSUseSingularNouns', '', Justification = 'Build Tools is the product name; the test suite calls this name.')]
    param()
    # Rust's MSVC target links with link.exe and the Windows SDK; rusqlite (bundled SQLite) and
    # tree-sitter compile C. cargo finds Visual Studio through vswhere, so PATH needs no change.
    if (Test-MsvcBuildTools) { return }
    if (-not (Get-Command 'winget' -ErrorAction SilentlyContinue)) {
        throw "MSVC C++ Build Tools are missing and winget is unavailable. Install 'Desktop development with C++' from https://visualstudio.microsoft.com/visual-cpp-build-tools/ and rerun."
    }
    Write-Host '[setup] Installing Visual Studio 2022 C++ Build Tools via winget.' -ForegroundColor Yellow
    Write-Host '        Expect a UAC prompt, a 3-6 GB download and 10-30 minutes.' -ForegroundColor Yellow
    & winget install --id Microsoft.VisualStudio.2022.BuildTools -e --silent --accept-package-agreements --accept-source-agreements --override '--quiet --wait --norestart --nocache --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
    $WingetCode = $LASTEXITCODE
    # winget reports some successful installs (reboot pending) with a non-zero code: trust vswhere.
    if (Test-MsvcBuildTools) { return }
    throw "C++ Build Tools are still missing after winget (exit $WingetCode). Install 'Desktop development with C++' from https://visualstudio.microsoft.com/visual-cpp-build-tools/, reboot if asked, and rerun."
}

function Get-PinnedToolchain {
    param([Parameter(Mandatory)][string]$ToolchainFile)
    $Hit = Select-String -LiteralPath $ToolchainFile -Pattern '^\s*channel\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $Hit) { throw ('No channel = "..." line in ' + $ToolchainFile) }
    return $Hit.Matches[0].Groups[1].Value
}

function Read-Sha256File {
    # Accepts "<hex>" or "<hex>  <file name>" (sha256sum style); returns lowercase hex.
    param([Parameter(Mandatory)][string]$Path)
    $First = ([System.IO.File]::ReadAllText($Path).Trim() -split '\s+')[0]
    if ($First -notmatch '^[0-9a-fA-F]{64}$') { throw "Not a SHA-256 checksum file: $Path" }
    return $First.ToLowerInvariant()
}

function Get-RustupInitUrl {
    $Arch = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [System.Runtime.InteropServices.Architecture]::Arm64) { 'aarch64' } else { 'x86_64' }
    return "https://static.rust-lang.org/rustup/dist/$Arch-pc-windows-msvc/rustup-init.exe"
}

function Initialize-RustToolchain {
    # Reuse an existing rustup where it already lives (PATH, then %USERPROFILE%\.cargo, then a
    # previous run's build root). Pointing CARGO_HOME/RUSTUP_HOME at empty folders would hide every
    # toolchain already installed. Only a fresh install is anchored on the build volume.
    param(
        [Parameter(Mandatory)][string]$Root,
        [Parameter(Mandatory)][string]$RepoRoot
    )
    $AnchoredHome = Join-Path $Root 'cargo-home'
    $AnchoredBin = Join-Path $AnchoredHome 'bin'
    if (-not (Get-Command 'rustup' -ErrorAction SilentlyContinue)) {
        foreach ($Bin in @((Join-Path "$env:USERPROFILE" '.cargo\bin'), $AnchoredBin)) {
            if (Test-Path -LiteralPath (Join-Path $Bin 'rustup.exe')) {
                if ($Bin -eq $AnchoredBin) {
                    $env:CARGO_HOME = $AnchoredHome
                    $env:RUSTUP_HOME = Join-Path $Root 'rustup-home'
                }
                $env:PATH = "$Bin;$env:PATH"
                break
            }
        }
    }
    if (-not (Get-Command 'rustup' -ErrorAction SilentlyContinue)) {
        if (Get-Command 'cargo' -ErrorAction SilentlyContinue) {
            throw 'Rust is installed without rustup, so rust-toolchain.toml cannot select the pinned compiler. Uninstall that Rust (Apps & features) and rerun; this installer then sets up rustup on the build volume.'
        }
        $env:CARGO_HOME = $AnchoredHome
        $env:RUSTUP_HOME = Join-Path $Root 'rustup-home'
        $Url = Get-RustupInitUrl
        $Init = Join-Path $env:TEMP 'rustup-init.exe'
        Write-Host "[setup] Downloading rustup-init from $Url" -ForegroundColor Yellow
        Invoke-WebRequest -Uri $Url -OutFile $Init -UseBasicParsing
        # The checksum is served as binary/octet-stream, so .Content would be a byte array: save it.
        $ShaFile = "$Init.sha256"
        Invoke-WebRequest -Uri "$Url.sha256" -OutFile $ShaFile -UseBasicParsing
        $Expected = Read-Sha256File -Path $ShaFile
        $Actual = (Get-FileHash -LiteralPath $Init -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($Actual -ne $Expected) { throw "rustup-init.exe SHA-256 mismatch (got $Actual, published $Expected); refusing to run it." }
        $null = Invoke-NativeChecked -FilePath $Init -Arguments @('-y', '--no-modify-path', '--profile', 'minimal', '--default-toolchain', 'none') -WorkingDirectory $Root
        $env:PATH = "$AnchoredBin;$env:PATH"
    }
    $Channel = Get-PinnedToolchain -ToolchainFile (Join-Path $RepoRoot 'rust-toolchain.toml')
    Write-Host "[setup] Ensuring Rust $Channel (pinned in rust-toolchain.toml)..." -ForegroundColor Cyan
    $null = Invoke-NativeChecked -FilePath 'rustup' -Arguments @('toolchain', 'install', $Channel, '--profile', 'minimal', '--no-self-update') -WorkingDirectory $RepoRoot
}

function Get-ChromeExePath {
    $Bases = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:LOCALAPPDATA) | Where-Object { $_ }
    foreach ($Base in $Bases) {
        $Exe = Join-Path $Base 'Google\Chrome\Application\chrome.exe'
        if (Test-Path -LiteralPath $Exe) { return $Exe }
    }
    return ''
}

function Test-ChromeInstalled {
    return [bool](Get-ChromeExePath)
}

function ConvertTo-ChromeMajor {
    param([AllowNull()][AllowEmptyString()][string]$Version)
    if ($Version -match '^\s*(\d+)(\.|\s*$)') { return [int]$Matches[1] }
    return 0
}

function Get-ChromeMajorVersion {
    param([AllowEmptyString()][string]$ExePath)
    if (-not $ExePath -or -not (Test-Path -LiteralPath $ExePath)) { return 0 }
    return ConvertTo-ChromeMajor -Version (Get-Item -LiteralPath $ExePath).VersionInfo.ProductVersion
}

function Get-ChromeAttachAdvice {
    param([int]$Major, [int]$MinMajor = 144)
    if ($Major -ge $MinMajor) {
        return "One-time: open chrome://inspect/#remote-debugging in Chrome, turn on 'Allow remote debugging for this browser instance', then click Allow when Chrome asks. The cockpit opens its own tabs in your signed-in Chrome."
    }
    if ($Major -gt 0) {
        return "Chrome $Major is too old to attach to (needs $MinMajor or newer). Update Chrome, or use the extension fallback below."
    }
    return "Chrome was not found or its version could not be read. Install Chrome $MinMajor or newer to attach, or use the extension fallback below."
}

function Get-CockpitArgumentList {
    param(
        [Parameter(Mandatory)][string]$Workspace,
        [Parameter(Mandatory)][string]$GitMode,
        [int]$WorkerTabs = 3,
        [int]$BridgePort = 49222,
        [AllowEmptyString()][string]$ChromeUserDataDir = ''
    )
    $CockpitArgs = @("`"$Workspace`"", $GitMode, "$WorkerTabs", "$BridgePort")
    if ($ChromeUserDataDir) {
        # A trailing backslash would escape the closing quote.
        $CockpitArgs += "`"--chrome-user-data-dir=$($ChromeUserDataDir.TrimEnd('\', '/'))`""
    }
    return , $CockpitArgs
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

function Get-CheckArgumentList {
    # Tests that must pass before a new build replaces the last good one. --release reuses the
    # dependencies the release build just compiled. Quick skips the GPUI crate (the slowest to build).
    param([Parameter(Mandatory)][ValidateSet('Quick', 'Full', 'None')][string]$Checks)
    switch ($Checks) {
        'Quick' { return , @('test', '--release', '--locked', '-p', 'dagi-core', '-p', 'dagi-api', '-p', 'dagi-mcp') }
        'Full' { return , @('test', '--release', '--locked', '--workspace') }
        default { return , @() }
    }
}

function Get-HeadCommit {
    param([Parameter(Mandatory)][string]$RepoRoot)
    if (-not (Get-Command 'git' -ErrorAction SilentlyContinue)) { return '' }
    $Sha = & git -C $RepoRoot rev-parse HEAD 2>$null
    if ($LASTEXITCODE -ne 0 -or "$Sha" -notmatch '^[0-9a-f]{40}$') { return '' }
    return "$Sha"
}

function Get-CurrentCockpitBuild {
    # The promoted (last good) build, or $null when there is none or its exe has gone.
    param([Parameter(Mandatory)][string]$BuildsDir)
    $Pointer = Join-Path $BuildsDir 'current.json'
    if (-not (Test-Path -LiteralPath $Pointer)) { return $null }
    try {
        $Record = Get-Content -LiteralPath $Pointer -Raw | ConvertFrom-Json -AsHashtable
    } catch {
        Write-Warning "Ignoring unreadable $Pointer ($($_.Exception.Message))."
        return $null
    }
    if ($Record -isnot [hashtable] -or -not $Record['id'] -or -not $Record['hash']) { return $null }
    $Exe = Join-Path (Join-Path $BuildsDir $Record['id']) $Record['exeName']
    if (-not (Test-Path -LiteralPath $Exe)) { return $null }
    $Record['exe'] = $Exe
    return $Record
}

function Publish-CockpitBuild {
    # Copies a freshly built and checked exe into builds\<id>\ and points current.json at it.
    # The cockpit always runs from that copy, so a running cockpit never locks cargo's output and a
    # later failed build never touches it. Older builds beyond -Keep are removed when not in use.
    param(
        [Parameter(Mandatory)][string]$SourceExe,
        [Parameter(Mandatory)][string]$BuildsDir,
        [Parameter(Mandatory)][string]$BuildHash,
        [AllowEmptyString()][string]$Commit = '',
        [string]$Checks = 'None',
        [ValidateRange(1, 20)][int]$Keep = 3
    )
    $Short = if ($Commit.Length -ge 7) { $Commit.Substring(0, 7) } else { $BuildHash.Substring(0, 7) }
    $Id = '{0}-{1}' -f (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmssfff'), $Short
    $Dir = Join-Path $BuildsDir $Id
    New-Item -ItemType Directory -Path $Dir -Force | Out-Null
    $ExeName = Split-Path -Path $SourceExe -Leaf
    Copy-Item -LiteralPath $SourceExe -Destination (Join-Path $Dir $ExeName) -Force
    $Record = [ordered]@{
        id      = $Id
        exeName = $ExeName
        commit  = $Commit
        hash    = $BuildHash
        checks  = $Checks
        builtAt = (Get-Date).ToUniversalTime().ToString('o')
    }
    # Write the pointer through a temporary file so a crash never leaves half a JSON document.
    $Pointer = Join-Path $BuildsDir 'current.json'
    Write-Utf8LfText -Path "$Pointer.tmp" -Content ($Record | ConvertTo-Json)
    Move-Item -LiteralPath "$Pointer.tmp" -Destination $Pointer -Force
    $Old = @(Get-ChildItem -LiteralPath $BuildsDir -Directory | Where-Object { $_.Name -ne $Id } | Sort-Object Name -Descending | Select-Object -Skip ($Keep - 1))
    foreach ($OldDir in $Old) {
        try {
            Remove-Item -LiteralPath $OldDir.FullName -Recurse -Force
        } catch {
            Write-Verbose "Keeping $($OldDir.FullName) for now (in use): $($_.Exception.Message)"
        }
    }
    return Get-CurrentCockpitBuild -BuildsDir $BuildsDir
}

function Enter-UpdateLock {
    # One update at a time (the nightly task and a shortcut click can overlap). Returns the open
    # lock file, or $null when another run holds it. Windows releases it if the process dies.
    param([Parameter(Mandatory)][string]$Path)
    try {
        return [System.IO.File]::Open($Path, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
    } catch [System.IO.IOException] {
        Write-Verbose "Update lock busy: $($_.Exception.Message)"
        return $null
    }
}

function ConvertTo-CommandLineArgument {
    # Quotes one argument for a Windows command line (shortcut or scheduled task). A trailing
    # backslash would escape the closing quote, so it is dropped from paths.
    param([Parameter(Mandatory)][AllowEmptyString()][string]$Value)
    if ($Value -match '^[A-Za-z0-9_\-.:\\/=]+$') { return $Value }
    return '"' + $Value.TrimEnd('\') + '"'
}

function Get-LauncherOptionList {
    # The options a shortcut or the nightly task passes on to Get-GoogleDagi.ps1, as plain tokens.
    param(
        [AllowEmptyString()][string]$Workspace = '',
        [int]$WorkerTabs = 3,
        [int]$BridgePort = 49222,
        [string]$Checks = 'Quick',
        [AllowEmptyString()][string]$ChromeUserDataDir = '',
        [switch]$DisableShadowGit,
        [switch]$PublishRelease
    )
    $Options = [System.Collections.Generic.List[string]]::new()
    if ($Workspace) { $Options.AddRange([string[]]@('-Workspace', $Workspace)) }
    $Options.AddRange([string[]]@('-WorkerTabs', "$WorkerTabs", '-BridgePort', "$BridgePort", '-Checks', $Checks))
    if ($ChromeUserDataDir) { $Options.AddRange([string[]]@('-ChromeUserDataDir', $ChromeUserDataDir)) }
    if ($DisableShadowGit) { $Options.Add('-DisableShadowGit') }
    if ($PublishRelease) { $Options.Add('-PublishRelease') }
    return , $Options.ToArray()
}

function Get-LauncherArgumentString {
    # pwsh arguments that run the clone's own Get-GoogleDagi.ps1: it pulls first, so the newest
    # launcher and installer always run. -WindowStyle Minimized keeps the window visible.
    param(
        [Parameter(Mandatory)][string]$SourceDir,
        [AllowEmptyCollection()][string[]]$Options = @(),
        [switch]$Minimized
    )
    # Path.Combine, not Join-Path: Join-Path fails for a drive that is not mounted right now.
    $Getter = [System.IO.Path]::Combine($SourceDir, 'bootstrap', 'Get-GoogleDagi.ps1')
    $Tokens = [System.Collections.Generic.List[string]]::new()
    $Tokens.AddRange([string[]]@('-NoProfile', '-ExecutionPolicy', 'Bypass'))
    if ($Minimized) { $Tokens.AddRange([string[]]@('-WindowStyle', 'Minimized')) }
    $Tokens.AddRange([string[]]@('-File', $Getter, '-SourceDir', $SourceDir))
    foreach ($Option in $Options) { $Tokens.Add($Option) }
    return (($Tokens | ForEach-Object { ConvertTo-CommandLineArgument -Value $_ }) -join ' ')
}

function Get-NightlyTaskName { return 'GOOGLE-DAGI nightly update' }

function Register-NightlyUpdateTask {
    # Runs as the signed-in user with a standard (non-elevated) token: no admin rights and no stored
    # password, and git keeps using the user's own GitHub sign-in. Runs only while signed in;
    # -StartWhenAvailable catches up on a missed night at the next sign-in.
    param(
        [Parameter(Mandatory)][string]$Pwsh,
        [Parameter(Mandatory)][string]$SourceDir,
        [Parameter(Mandatory)][string]$At,
        [AllowEmptyCollection()][string[]]$Options = @()
    )
    $Arguments = Get-LauncherArgumentString -SourceDir $SourceDir -Options (@($Options) + '-NoLaunch') -Minimized
    $Action = New-ScheduledTaskAction -Execute $Pwsh -Argument $Arguments -WorkingDirectory $SourceDir
    $Trigger = New-ScheduledTaskTrigger -Daily -At ([datetime]::ParseExact($At, 'HH:mm', [Globalization.CultureInfo]::InvariantCulture))
    $Settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Hours 4)
    $Principal = New-ScheduledTaskPrincipal -UserId ([System.Security.Principal.WindowsIdentity]::GetCurrent().Name) -LogonType Interactive -RunLevel Limited
    $null = Register-ScheduledTask -TaskName (Get-NightlyTaskName) -Description 'Pulls GOOGLE-DAGI, rebuilds when the source changed, runs the checks and keeps the last good build.' -Action $Action -Trigger $Trigger -Settings $Settings -Principal $Principal -Force
}

function Unregister-NightlyUpdateTask {
    $Task = Get-ScheduledTask -TaskName (Get-NightlyTaskName) -ErrorAction SilentlyContinue
    if ($Task) { Unregister-ScheduledTask -TaskName (Get-NightlyTaskName) -Confirm:$false }
    return [bool]$Task
}

function Install-LauncherShortcut {
    # A Start menu and desktop entry that updates (when online) and then starts the cockpit.
    param(
        [Parameter(Mandatory)][string]$Pwsh,
        [Parameter(Mandatory)][string]$SourceDir,
        [AllowEmptyCollection()][string[]]$Options = @()
    )
    $Shell = New-Object -ComObject WScript.Shell
    $Created = [System.Collections.Generic.List[string]]::new()
    foreach ($Folder in @([Environment]::GetFolderPath('Programs'), [Environment]::GetFolderPath('Desktop')) | Where-Object { $_ }) {
        $Path = Join-Path $Folder 'GOOGLE-DAGI.lnk'
        $Link = $Shell.CreateShortcut($Path)
        $Link.TargetPath = $Pwsh
        $Link.Arguments = Get-LauncherArgumentString -SourceDir $SourceDir -Options $Options
        $Link.WorkingDirectory = $SourceDir
        $Link.Description = 'Update GOOGLE-DAGI if needed, then start the cockpit'
        $Link.Save()
        $Created.Add($Path)
    }
    return , $Created.ToArray()
}

function Get-WorkspaceVersion {
    param([Parameter(Mandatory)][string]$CargoToml)
    $InSection = $false
    foreach ($Line in [System.IO.File]::ReadAllLines($CargoToml)) {
        if ($Line -match '^\s*\[(.+)\]\s*$') { $InSection = $Matches[1].Trim() -eq 'workspace.package'; continue }
        if ($InSection -and $Line -match '^\s*version\s*=\s*"([^"]+)"') { return $Matches[1] }
    }
    throw "No [workspace.package] version in $CargoToml"
}

function Get-ReleaseTag {
    param([Parameter(Mandatory)][string]$Version, [Parameter(Mandatory)][string]$Commit)
    if ($Commit -notmatch '^[0-9a-f]{7,40}$') { throw "Not a commit id: '$Commit'" }
    return "v$Version-g$($Commit.Substring(0, 7))"
}

function Build-ReleasePackage {
    # Zip with the checked cockpit build, the fallback extension (without this PC's key) and the
    # bootstrap scripts, plus a sha256sum-style checksum file. Returns both paths.
    param(
        [Parameter(Mandatory)][hashtable]$Build,
        [Parameter(Mandatory)][string]$RepoRoot,
        [Parameter(Mandatory)][string]$OutDir,
        [Parameter(Mandatory)][string]$Tag,
        [string]$Arch = 'x64'
    )
    $Stage = Join-Path $OutDir "stage-$Tag"
    if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
    foreach ($Sub in @('extension', 'bootstrap')) { New-Item -ItemType Directory -Path (Join-Path $Stage $Sub) -Force | Out-Null }
    Copy-Item -LiteralPath $Build['exe'] -Destination (Join-Path $Stage $Build['exeName'])
    foreach ($Js in @('manifest.json', 'background.js', 'content.js')) {
        Copy-Item -LiteralPath (Join-Path (Join-Path $RepoRoot 'extension') $Js) -Destination (Join-Path $Stage "extension/$Js")
    }
    foreach ($Ps in @('Get-GoogleDagi.ps1', 'Install-GoogleDagi.ps1')) {
        Copy-Item -LiteralPath (Join-Path (Join-Path $RepoRoot 'bootstrap') $Ps) -Destination (Join-Path $Stage "bootstrap/$Ps")
    }
    $Info = [ordered]@{ tag = $Tag; commit = $Build['commit']; buildHash = $Build['hash']; checks = $Build['checks']; builtAt = $Build['builtAt'] }
    Write-Utf8LfText -Path (Join-Path $Stage 'BUILD.json') -Content ($Info | ConvertTo-Json)
    $Zip = Join-Path $OutDir "google-dagi-$Tag-windows-$Arch.zip"
    if (Test-Path -LiteralPath $Zip) { Remove-Item -LiteralPath $Zip -Force }
    Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $Zip
    Remove-Item -LiteralPath $Stage -Recurse -Force
    $Sum = "$Zip.sha256"
    $Hex = (Get-FileHash -LiteralPath $Zip -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Utf8LfText -Path $Sum -Content "$Hex  $(Split-Path -Path $Zip -Leaf)"
    return , @($Zip, $Sum)
}

function Confirm-ReleasableSource {
    # A release must be exactly a commit that GitHub already has: no local edits, and pushed.
    param([Parameter(Mandatory)][string]$RepoRoot, [Parameter(Mandatory)][string]$Commit)
    $Dirty = & git -C $RepoRoot status --porcelain --untracked-files=no
    if ($LASTEXITCODE -ne 0) { throw "git status failed in $RepoRoot." }
    if ("$Dirty".Trim()) { throw 'The clone has local changes, so the build does not match any commit. Commit or discard them before -PublishRelease.' }
    $Head = Get-HeadCommit -RepoRoot $RepoRoot
    if ($Head -ne $Commit) { throw "The last good build is from $Commit but the clone is at $Head; not publishing a mismatched release." }
    $Remote = & git -C $RepoRoot branch -r --contains $Commit
    if ($LASTEXITCODE -ne 0 -or -not "$Remote".Trim()) { throw "Commit $Commit is not on any remote branch. Push it before -PublishRelease." }
}

function Publish-GitHubRelease {
    # Uploads the package with the GitHub CLI (no Actions needed). Skips a tag that already exists.
    param(
        [Parameter(Mandatory)][string]$RepoRoot,
        [Parameter(Mandatory)][string]$Tag,
        [Parameter(Mandatory)][string]$Commit,
        [Parameter(Mandatory)][string[]]$Assets
    )
    if (-not (Get-Command 'gh' -ErrorAction SilentlyContinue)) {
        throw 'The GitHub CLI is missing. Install it with: winget install --id GitHub.cli -e, then run: gh auth login'
    }
    $null = Invoke-NativeChecked -FilePath 'gh' -Arguments @('auth', 'status') -WorkingDirectory $RepoRoot -Quiet
    & gh release view $Tag --json tagName 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) {
        Write-Host "[release] $Tag already exists; nothing to upload." -ForegroundColor Green
        return $false
    }
    $Notes = "Local build of $Commit. Built and checked on the maintainer's PC by bootstrap\Install-GoogleDagi.ps1 -PublishRelease (no GitHub Actions)."
    $Arguments = @('release', 'create', $Tag) + $Assets + @('--target', $Commit, '--title', $Tag, '--notes', $Notes)
    $null = Invoke-NativeChecked -FilePath 'gh' -Arguments $Arguments -WorkingDirectory $RepoRoot
    return $true
}

function Get-ErrorSpoolDir {
    # Where a failure report waits until it is sent: the workspace's .factory, or (before the
    # workspace is known) a per-user .factory that the next successful run sends.
    param([string]$FactoryDir = '')
    if ($FactoryDir) { return $FactoryDir }
    return Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'GOOGLE-DAGI\.factory'
}

function Save-ErrorReport {
    # Spools a raw report (dagi_core::error_report::RawReport). It stays on this PC as written;
    # secrets, e-mail addresses and home folders are removed only when it is sent.
    param(
        [Parameter(Mandatory)][string]$FactoryDir,
        [Parameter(Mandatory)][string]$Step,
        [Parameter(Mandatory)][string]$Message,
        [AllowEmptyString()][string]$Log = '',
        [AllowEmptyString()][string]$Commit = '',
        [System.Collections.IDictionary]$Versions = @{}
    )
    $Runtime = [System.Runtime.InteropServices.RuntimeInformation]
    $At = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $Report = [ordered]@{
        source   = 'launcher'
        step     = $Step
        error    = $Message
        log      = $Log
        versions = $Versions
        os       = "$($Runtime::OSDescription) $($Runtime::OSArchitecture)"
        commit   = $Commit
        at       = $At
    }
    $Name = '{0:D12}-launcher-{1}.json' -f $At, [guid]::NewGuid().ToString('N').Substring(0, 8)
    $Path = Join-Path (Join-Path $FactoryDir 'error_reports') $Name
    Write-Utf8LfText -Path $Path -Content ($Report | ConvertTo-Json -Depth 4)
    return $Path
}

function Find-ErrorReporter {
    # The program that sends spooled reports: a built dagi-report (it needs no GPUI, so it builds
    # even when the cockpit does not), else the last good cockpit, else a fresh dagi-report build.
    param([string]$TargetDir = '', [string]$BuildsDir = '', [string]$RepoRoot = '', [switch]$NoBuild)
    $Exe = if ($IsWindows) { 'dagi-report.exe' } else { 'dagi-report' }
    $Built = if ($TargetDir) { Join-Path (Join-Path $TargetDir 'release') $Exe } else { '' }
    if ($Built -and (Test-Path -LiteralPath $Built)) { return @{ File = $Built; Prefix = @() } }
    if ($BuildsDir -and (Test-Path -LiteralPath $BuildsDir)) {
        $Current = Get-CurrentCockpitBuild -BuildsDir $BuildsDir
        if ($Current) { return @{ File = $Current['exe']; Prefix = @('--report-errors') } }
    }
    if ($NoBuild -or -not $RepoRoot -or -not $Built -or -not (Get-Command 'cargo' -ErrorAction SilentlyContinue)) { return $null }
    try {
        Write-Host '[report] Building the error reporter (dagi-report)...' -ForegroundColor Cyan
        $null = Invoke-NativeChecked -FilePath 'cargo' -Arguments @('build', '--release', '--locked', '-p', 'dagi-api', '--bin', 'dagi-report') -WorkingDirectory $RepoRoot -Quiet
    } catch {
        Write-Warning "The error reporter did not build either: $(($_.Exception.Message -split "`n")[0])"
        return $null
    }
    if (Test-Path -LiteralPath $Built) { return @{ File = $Built; Prefix = @() } }
    return $null
}

function Send-ErrorReport {
    # Files spooled reports as GitHub issues (docs/ERROR_REPORTS.md). Never throws: a report
    # that cannot be sent stays in the spool for the next run.
    param([Parameter(Mandatory)][string[]]$FactoryDirs, [hashtable]$Reporter)
    if (-not $Reporter) {
        Write-Host "[report] The error report waits in $($FactoryDirs -join ', ') and is sent on the next successful start." -ForegroundColor Yellow
        return
    }
    try {
        $Out = Invoke-NativeChecked -FilePath $Reporter['File'] -Arguments (@($Reporter['Prefix']) + $FactoryDirs) -WorkingDirectory ([IO.Path]::GetTempPath()) -Quiet
        foreach ($Line in ($Out -split "`n")) { if ($Line.Trim()) { Write-Host "[report] $Line" -ForegroundColor Cyan } }
    } catch {
        Write-Warning "Error report not sent yet (it stays queued): $(($_.Exception.Message -split "`n")[0])"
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
    $Lines.Add('Step: ' + $script:Step)
    $Lines.Add('Error: ' + $ErrorRecord.Exception.Message)
    $Position = "$($ErrorRecord.InvocationInfo.PositionMessage)".Trim()
    if ($Position) { $Lines.Add('Where: ' + ($Position -replace '\r?\n', "`n       ")) }
    $Stack = "$($ErrorRecord.ScriptStackTrace)".Trim()
    if ($Stack) { $Lines.Add('Stack: ' + ($Stack -replace '\r?\n', "`n       ")) }
    $Runtime = [System.Runtime.InteropServices.RuntimeInformation]
    $Lines.Add("Host: PowerShell $($PSVersionTable.PSVersion) | $($Runtime::OSDescription) | $($Runtime::OSArchitecture)")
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
    # Automatic GitHub issue (docs/ERROR_REPORTS.md): spool the raw report, then send it.
    try {
        $Spool = Get-ErrorSpoolDir -FactoryDir $FactoryDir
        $Source = "$(Get-Variable -Name RepoRoot -Scope Script -ValueOnly -ErrorAction SilentlyContinue)"
        $Versions = [ordered]@{ pwsh = "$($PSVersionTable.PSVersion)" }
        if ($Source -and (Test-Path -LiteralPath (Join-Path $Source 'Cargo.toml'))) {
            $Versions['google-dagi'] = Get-WorkspaceVersion -CargoToml (Join-Path $Source 'Cargo.toml')
        }
        $Commit = if ($Source) { Get-HeadCommit -RepoRoot $Source } else { '' }
        $Details = ($Lines | Select-Object -Skip 3) -join "`n"
        $Message = $ErrorRecord.Exception.Message
        if ($Message.Length -gt 4000) { $Message = $Message.Substring(0, 4000) }
        $null = Save-ErrorReport -FactoryDir $Spool -Step $script:Step -Message $Message -Log $Details -Commit $Commit -Versions $Versions
        $BuildRoot = "$(Get-Variable -Name Root -Scope Script -ValueOnly -ErrorAction SilentlyContinue)"
        $Builds = if ($BuildRoot) { Join-Path $BuildRoot 'builds' } else { '' }
        $Reporter = Find-ErrorReporter -TargetDir "$env:CARGO_TARGET_DIR" -BuildsDir $Builds -RepoRoot $Source
        Send-ErrorReport -FactoryDirs @($Spool) -Reporter $Reporter
    } catch {
        Write-Warning "Could not queue the error report: $($_.Exception.Message)"
    }
    return $Report
}

$FactoryDir = ''
$CompileLog = ''
$UpdateFailed = $false
# What a shortcut, the nightly task or a hand-over passes on, before any parameter is adjusted.
$LaunchOptions = Get-LauncherOptionList -Workspace $Workspace -WorkerTabs $WorkerTabs -BridgePort $BridgePort -Checks $Checks -ChromeUserDataDir $ChromeUserDataDir -DisableShadowGit:$DisableShadowGit -PublishRelease:$PublishRelease
$script:Step = 'self-check'
try {
    if ($PSCommandPath) { Test-PowerShellAstClean -FilePath $PSCommandPath }
    if (-not $IsWindows) { throw 'This installer targets Windows (Chrome Native Messaging registration uses HKCU).' }

    $script:Step = 'locate repository'
    if ([string]::IsNullOrWhiteSpace($RepoRoot) -and $PSScriptRoot) {
        $OwnRepo = Split-Path -Path $PSScriptRoot -Parent
        if (Test-RepoRoot -Path $OwnRepo) { $RepoRoot = $OwnRepo }
    }
    if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
        # Not running from inside a clone (pasted into a console, or a copy saved elsewhere): get or
        # update the clone, then hand over to the clone's own installer so the newest code runs.
        $script:Step = 'get source'
        $Source = Sync-SourceClone -RepoUrl $RepoUrl
        $Forward = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $Source 'bootstrap\Install-GoogleDagi.ps1'), '-RepoRoot', $Source) + $LaunchOptions
        $Forward += @('-KeepBuilds', "$KeepBuilds", '-NightlyAt', $NightlyAt)
        foreach ($Flag in @('ForceRebuild', 'NoLaunch', 'RegisterNightlyUpdate', 'UnregisterNightlyUpdate', 'InstallShortcut')) {
            if ($PSBoundParameters.ContainsKey($Flag) -and $PSBoundParameters[$Flag]) { $Forward += "-$Flag" }
        }
        Write-Host "[source] Running the installer from $Source" -ForegroundColor Cyan
        & (Get-PwshPath) @Forward
        $ChildCode = $LASTEXITCODE
        if ($PSCommandPath) { exit $ChildCode }
        $global:LASTEXITCODE = $ChildCode
        return
    }
    $RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path
    Write-Host "[0/5] Repository: $RepoRoot" -ForegroundColor Cyan
    foreach ($Required in $RequiredRepoFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot $Required))) { throw "Repository file missing: $Required (is -RepoRoot correct?)" }
    }

    # 1. Volume anchoring
    $script:Step = 'choose build drive'
    $Root = Resolve-WritableBuildRoot
    if ([string]::IsNullOrWhiteSpace($Workspace)) { $Workspace = Join-Path $Root 'workspace' }
    $Forbidden = @($env:SystemRoot, $env:ProgramFiles, ${env:ProgramFiles(x86)}) | Where-Object { $_ }
    foreach ($Prefix in $Forbidden) {
        if ($Workspace.StartsWith($Prefix, [System.StringComparison]::OrdinalIgnoreCase)) { throw "Workspace inside a protected OS path is not allowed: $Workspace" }
    }
    if (-not (Test-Path -LiteralPath $Workspace)) { New-Item -ItemType Directory -Path $Workspace -Force | Out-Null }
    $Workspace = (Resolve-Path -LiteralPath $Workspace).Path
    $FactoryDir = Join-Path $Workspace '.factory'

    # Build output and temp files (the bulk of the disk use) always go to the build volume.
    $env:CARGO_TARGET_DIR = Join-Path $Root 'target'
    $env:TEMP = Join-Path $Root 'tmp'
    $env:TMP = $env:TEMP
    $env:CARGO_INCREMENTAL = '0'
    $ExtDir = Join-Path $Root 'extension'
    foreach ($D in @($FactoryDir, $ExtDir, $env:CARGO_TARGET_DIR, $env:TEMP)) {
        if (-not (Test-Path -LiteralPath $D)) { New-Item -ItemType Directory -Path $D -Force | Out-Null }
    }
    Write-Host "[1/5] Build root: $Root | Workspace: $Workspace" -ForegroundColor Cyan

    # 2. Prerequisites and toolchain (MSVC first: rustup's installer expects it)
    $script:Step = 'check prerequisites'
    $ChromeMajor = Get-ChromeMajorVersion -ExePath (Get-ChromeExePath)
    if ($ChromeMajor -eq 0) {
        Write-Warning "Google Chrome was not found in the usual locations. Install Chrome $MinChromeMajor or newer; the cockpit attaches to it."
    } elseif ($ChromeMajor -lt $MinChromeMajor) {
        Write-Warning "Chrome $ChromeMajor is older than $MinChromeMajor, so the cockpit cannot attach to it. Update Chrome, or use the extension fallback."
    }
    if (-not $DisableShadowGit -and -not (Get-Command 'git' -ErrorAction SilentlyContinue)) {
        Write-Warning 'git was not found, so shadow-git checkpoints are off for this run. Install Git for Windows to enable them.'
        $DisableShadowGit = [switch]$true
    }
    $script:Step = 'MSVC C++ Build Tools'
    Initialize-MsvcBuildTools
    $script:Step = 'Rust toolchain'
    Initialize-RustToolchain -Root $Root -RepoRoot $RepoRoot

    # 3. Hash-gated build, checks, and promotion of the last good build
    $script:Step = 'build dagi-cockpit'
    $BuiltExe = Join-Path $env:CARGO_TARGET_DIR 'release\dagi-cockpit.exe'
    $BuildsDir = Join-Path $Root 'builds'
    if (-not (Test-Path -LiteralPath $BuildsDir)) { New-Item -ItemType Directory -Path $BuildsDir -Force | Out-Null }
    $HashInputs = @(
        Get-ChildItem -LiteralPath $RepoRoot -File | Where-Object { $_.Name -in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml') }
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'cockpit') -Recurse -File -Include '*.rs', 'Cargo.toml'
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'crates') -Recurse -File -Include '*.rs', 'Cargo.toml'
        # Embedded into the cockpit for the attach path (include_str!).
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'extension') -File -Include 'content.js', 'cdp_shim.js'
    ) | ForEach-Object { $_.FullName }
    $BuildHash = Get-CompositeSha256 -Paths $HashInputs
    $HashFile = Join-Path $Root '.build_sha256'
    $FailedHashFile = Join-Path $Root '.failed_build_sha256'
    $CompileLog = Join-Path $Root 'last_compile_error.txt'
    $Commit = Get-HeadCommit -RepoRoot $RepoRoot
    $Current = Get-CurrentCockpitBuild -BuildsDir $BuildsDir
    $FailedHash = if (Test-Path -LiteralPath $FailedHashFile) { (Get-Content -LiteralPath $FailedHashFile -Raw).Trim() } else { '' }
    $Lock = Enter-UpdateLock -Path (Join-Path $Root '.update.lock')
    try {
        if (-not $Lock) {
            if (-not $Current) { throw 'Another GOOGLE-DAGI update is running and there is no earlier build to start. Wait for it to finish and rerun.' }
            Write-Warning 'Another update is running (the nightly task?); starting the last good build without updating.'
        } elseif (-not $ForceRebuild -and $Current -and $Current['hash'] -eq $BuildHash) {
            Write-Host "[2/5] Sources unchanged; using build $($Current['id'])." -ForegroundColor Green
        } elseif (-not $ForceRebuild -and $Current -and $FailedHash -eq $BuildHash) {
            # Do not spend another long build on sources that already failed: wait for a new commit.
            Write-Warning "These sources failed to build or test before (see $CompileLog). Starting the last good build $($Current['id']); -ForceRebuild retries."
            $UpdateFailed = $true
        } else {
            try {
                Write-Host '[2/5] Building dagi-cockpit (release, --locked)...' -ForegroundColor Cyan
                $null = Invoke-NativeChecked -FilePath 'cargo' -Arguments @('build', '--release', '--locked', '-p', 'dagi-cockpit') -WorkingDirectory $RepoRoot -LogPath $CompileLog
                $CheckArgs = Get-CheckArgumentList -Checks $Checks
                if ($CheckArgs.Count -gt 0) {
                    $script:Step = "checks ($Checks)"
                    Write-Host "[2/5] Running the $Checks checks: cargo $($CheckArgs -join ' ')" -ForegroundColor Cyan
                    $null = Invoke-NativeChecked -FilePath 'cargo' -Arguments $CheckArgs -WorkingDirectory $RepoRoot -LogPath $CompileLog
                }
                $script:Step = 'promote build'
                $Current = Publish-CockpitBuild -SourceExe $BuiltExe -BuildsDir $BuildsDir -BuildHash $BuildHash -Commit $Commit -Checks $Checks -Keep $KeepBuilds
                Write-Utf8LfText -Path $HashFile -Content $BuildHash
                if (Test-Path -LiteralPath $FailedHashFile) { Remove-Item -LiteralPath $FailedHashFile -Force }
                Write-Host "[2/5] New build $($Current['id']) passed and is now the one that runs." -ForegroundColor Green
            } catch {
                Write-Utf8LfText -Path $FailedHashFile -Content $BuildHash
                if (-not $Current) { throw }
                # Keep the last good build: report the failure, then carry on with it.
                $Report = Publish-FailureReport -ErrorRecord $_ -FactoryDir $FactoryDir -CompileLog $CompileLog
                Write-Host $Report -ForegroundColor Red
                Write-Warning "The update failed (report above, also on your clipboard). Keeping the last good build $($Current['id'])."
                $UpdateFailed = $true
            }
        }
    } finally {
        if ($Lock) { $Lock.Dispose() }
    }
    $CockpitExe = $Current['exe']

    # 4. Extension deployment with a stable ID (fallback bridge until attach is proven on this PC)
    $script:Step = 'deploy extension'
    $Identity = Get-ExtensionIdentity -IdentityFile (Join-Path $Root 'extension_identity.json')
    if ($UpdateFailed -and (Test-Path -LiteralPath (Join-Path $ExtDir 'manifest.json'))) {
        # The files deployed with the last good build stay, so extension and cockpit match.
        Write-Host '[3/5] Keeping the deployed fallback extension (update failed).' -ForegroundColor Yellow
    } else {
        Write-Host '[3/5] Deploying the fallback Chrome extension...' -ForegroundColor Cyan
        foreach ($Js in @('background.js', 'content.js')) {
            Copy-Item -LiteralPath (Join-Path $RepoRoot "extension\$Js") -Destination (Join-Path $ExtDir $Js) -Force
        }
        $Manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'extension\manifest.json') -Raw | ConvertFrom-Json -AsHashtable
        $Manifest['key'] = $Identity.PublicKeyBase64
        Write-Utf8LfText -Path (Join-Path $ExtDir 'manifest.json') -Content ($Manifest | ConvertTo-Json -Depth 8)
    }

    # 5. Native messaging host (points at the promoted build, rewritten on every run)
    $script:Step = 'register native messaging host'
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
    $script:Step = 'launch cockpit'
    if (-not $NoLaunch) {
        Write-Host "[5/5] Launching cockpit (build $($Current['id']))..." -ForegroundColor Cyan
        $CockpitArgs = Get-CockpitArgumentList -Workspace $Workspace -GitMode $GitMode -WorkerTabs $WorkerTabs -BridgePort $BridgePort -ChromeUserDataDir $ChromeUserDataDir
        Start-Process -FilePath $CockpitExe -ArgumentList $CockpitArgs -WorkingDirectory $Workspace
    }

    # Reports from failures before the workspace was known wait in the per-user spool.
    $PendingSpool = Get-ErrorSpoolDir
    if (Test-Path -Path (Join-Path (Join-Path $PendingSpool 'error_reports') '*.json')) {
        $script:Step = 'send queued error reports'
        Send-ErrorReport -FactoryDirs @($PendingSpool) -Reporter @{ File = $CockpitExe; Prefix = @('--report-errors') }
    }

    # 7. Optional automation: nightly update, shortcuts, local release
    $Pwsh = Get-PwshPath
    if ($UnregisterNightlyUpdate) {
        $script:Step = 'remove nightly update'
        if (Unregister-NightlyUpdateTask) { Write-Host "[auto] Removed the '$(Get-NightlyTaskName)' task." -ForegroundColor Cyan }
    }
    if ($RegisterNightlyUpdate) {
        $script:Step = 'register nightly update'
        Register-NightlyUpdateTask -Pwsh $Pwsh -SourceDir $RepoRoot -At $NightlyAt -Options $LaunchOptions
        Write-Host "[auto] Task Scheduler runs '$(Get-NightlyTaskName)' daily at $NightlyAt while you are signed in (Task Scheduler > Task Scheduler Library)." -ForegroundColor Cyan
    }
    if ($InstallShortcut) {
        $script:Step = 'create shortcuts'
        $Links = Install-LauncherShortcut -Pwsh $Pwsh -SourceDir $RepoRoot -Options $LaunchOptions
        Write-Host "[auto] Shortcuts: $($Links -join ', ')" -ForegroundColor Cyan
    }
    if ($PublishRelease) {
        $script:Step = 'publish release'
        if ($UpdateFailed) {
            Write-Warning 'Not publishing a release: this update failed, and the last good build is not the current source.'
        } else {
            Confirm-ReleasableSource -RepoRoot $RepoRoot -Commit $Current['commit']
            $Tag = Get-ReleaseTag -Version (Get-WorkspaceVersion -CargoToml (Join-Path $RepoRoot 'Cargo.toml')) -Commit $Current['commit']
            $Arch = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [System.Runtime.InteropServices.Architecture]::Arm64) { 'arm64' } else { 'x64' }
            $Assets = Build-ReleasePackage -Build $Current -RepoRoot $RepoRoot -OutDir (Join-Path $Root 'releases') -Tag $Tag -Arch $Arch
            if (Publish-GitHubRelease -RepoRoot $RepoRoot -Tag $Tag -Commit $Current['commit'] -Assets $Assets) {
                Write-Host "[release] Published $Tag with $(Split-Path -Path $Assets[0] -Leaf)." -ForegroundColor Green
            }
        }
    }

    Write-Host ''
    if ($UpdateFailed) {
        Write-Host "Running the last good build $($Current['id']); the newest source did not pass. See $CompileLog." -ForegroundColor Yellow
    } else {
        Write-Host 'Ready.' -ForegroundColor Green
    }
    Write-Host (Get-ChromeAttachAdvice -Major $ChromeMajor -MinMajor $MinChromeMajor) -ForegroundColor Green
    Write-Host "Fallback only if attaching is not possible: chrome://extensions > Developer mode > Load unpacked > $ExtDir (extension ID $($Identity.ExtensionId))" -ForegroundColor DarkGray
    # Exit code 2: running, but on the last good build (Task Scheduler shows it as a failed run).
    if ($UpdateFailed) {
        if ($PSCommandPath) { exit 2 }
        $global:LASTEXITCODE = 2
    }
} catch {
    $Report = Publish-FailureReport -ErrorRecord $_ -FactoryDir $FactoryDir -CompileLog $CompileLog
    Write-Host $Report -ForegroundColor Red
    # Pasted into a console there is no script file, and 'exit' would close the window (and the
    # report with it): set the exit code and fall through instead.
    if ($PSCommandPath) { exit 1 }
    $global:LASTEXITCODE = 1
}
