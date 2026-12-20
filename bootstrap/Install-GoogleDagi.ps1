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
    and posts it to http://127.0.0.1:9420/outbox when that local listener is running.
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
    [string]$ChromeUserDataDir = ''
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
        Write-Host '         A private repository opens a GitHub sign-in window the first time.' -ForegroundColor Cyan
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
    $VsWhere = Get-VsWherePath
    if (-not $VsWhere) { return $false }
    $Install = & $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    return -not [string]::IsNullOrWhiteSpace("$Install")
}

function Initialize-MsvcBuildTools {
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
    return $Report
}

$FactoryDir = ''
$CompileLog = ''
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
        $Forward = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $Source 'bootstrap\Install-GoogleDagi.ps1'),
            '-RepoRoot', $Source, '-WorkerTabs', "$WorkerTabs", '-BridgePort', "$BridgePort")
        if ($Workspace) { $Forward += @('-Workspace', $Workspace) }
        if ($DisableShadowGit) { $Forward += '-DisableShadowGit' }
        if ($ForceRebuild) { $Forward += '-ForceRebuild' }
        if ($NoLaunch) { $Forward += '-NoLaunch' }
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

    # 3. Hash-gated build
    $script:Step = 'build dagi-cockpit'
    $CockpitExe = Join-Path $env:CARGO_TARGET_DIR 'release\dagi-cockpit.exe'
    $HashInputs = @(
        Get-ChildItem -LiteralPath $RepoRoot -File | Where-Object { $_.Name -in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml') }
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'cockpit') -Recurse -File -Include '*.rs', 'Cargo.toml'
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'crates') -Recurse -File -Include '*.rs', 'Cargo.toml'
        # Embedded into the cockpit for the attach path (include_str!).
        Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'extension') -File -Include 'content.js', 'cdp_shim.js'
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

    # 4. Extension deployment with a stable ID (fallback bridge until attach is proven on this PC)
    $script:Step = 'deploy extension'
    Write-Host '[3/5] Deploying the fallback Chrome extension...' -ForegroundColor Cyan
    $Identity = Get-ExtensionIdentity -IdentityFile (Join-Path $Root 'extension_identity.json')
    foreach ($Js in @('background.js', 'content.js')) {
        Copy-Item -LiteralPath (Join-Path $RepoRoot "extension\$Js") -Destination (Join-Path $ExtDir $Js) -Force
    }
    $Manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'extension\manifest.json') -Raw | ConvertFrom-Json -AsHashtable
    $Manifest['key'] = $Identity.PublicKeyBase64
    Write-Utf8LfText -Path (Join-Path $ExtDir 'manifest.json') -Content ($Manifest | ConvertTo-Json -Depth 8)

    # 5. Native messaging host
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
        Write-Host '[5/5] Launching cockpit...' -ForegroundColor Cyan
        $CockpitArgs = Get-CockpitArgumentList -Workspace $Workspace -GitMode $GitMode -WorkerTabs $WorkerTabs -BridgePort $BridgePort -ChromeUserDataDir $ChromeUserDataDir
        Start-Process -FilePath $CockpitExe -ArgumentList $CockpitArgs -WorkingDirectory $Workspace
    }
    Write-Host ''
    Write-Host 'Ready.' -ForegroundColor Green
    Write-Host (Get-ChromeAttachAdvice -Major $ChromeMajor -MinMajor $MinChromeMajor) -ForegroundColor Green
    Write-Host "Fallback only if attaching is not possible: chrome://extensions > Developer mode > Load unpacked > $ExtDir (extension ID $($Identity.ExtensionId))" -ForegroundColor DarkGray
} catch {
    $Report = Publish-FailureReport -ErrorRecord $_ -FactoryDir $FactoryDir -CompileLog $CompileLog
    Write-Host $Report -ForegroundColor Red
    # Pasted into a console there is no script file, and 'exit' would close the window (and the
    # report with it): set the exit code and fall through instead.
    if ($PSCommandPath) { exit 1 }
    $global:LASTEXITCODE = 1
}
