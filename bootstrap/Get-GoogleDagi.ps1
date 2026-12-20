#Requires -Version 7.0

<#
.SYNOPSIS
    First-run entry point on Windows: gets the GOOGLE-DAGI source, then runs the installer.
.DESCRIPTION
    1. Installs Git for Windows through winget when git is missing.
    2. Clones the repository (the private repo opens a GitHub sign-in in your browser once) or,
       when the clone already exists, fast-forwards it.
    3. Runs bootstrap\Install-GoogleDagi.ps1 from that clone with the same options.
    The clone lives in <drive>:\DarkFactoryBuild\src\GOOGLE-DAGI. It must not be
    <drive>:\DarkFactoryBuild\google-dagi: Windows paths ignore case, and that folder is the
    installer's build root, where the deployed extension would overwrite the repository's files.
    Safe to rerun: later runs update the clone and rebuild only when sources changed.
    This is also the everyday launcher: a new build only replaces the running one after it built
    and passed the checks (-Checks Quick|Full|None), otherwise the last good build starts. Offline,
    the pull is skipped and the cockpit starts from the current build.
    One-time automation, all optional and reversible:
      -InstallShortcut          Start menu and desktop entries that run this launcher.
      -RegisterNightlyUpdate    Task Scheduler updates and rebuilds daily (-NightlyAt 03:00), as you,
                                without admin rights. -UnregisterNightlyUpdate removes it.
      -PublishRelease           Zips the checked build and uploads it with the GitHub CLI (gh).
.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File .\Get-GoogleDagi.ps1
.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File .\Get-GoogleDagi.ps1 -InstallShortcut -RegisterNightlyUpdate
#>
[CmdletBinding()]
param(
    [string]$RepoUrl = 'https://github.com/schluegge/GOOGLE-DAGI.git',
    [string]$SourceDir = '',
    [string]$Workspace = '',
    [ValidateRange(1, 12)][int]$WorkerTabs = 3,
    [ValidateRange(1024, 65535)][int]$BridgePort = 49222,
    [switch]$DisableShadowGit,
    [switch]$ForceRebuild,
    [switch]$NoLaunch,
    [string]$ChromeUserDataDir = '',
    [ValidateSet('Quick', 'Full', 'None')][string]$Checks = 'Quick',
    [ValidateRange(1, 20)][int]$KeepBuilds = 3,
    [switch]$RegisterNightlyUpdate,
    [ValidatePattern('^([01]\d|2[0-3]):[0-5]\d$')][string]$NightlyAt = '03:00',
    [switch]$UnregisterNightlyUpdate,
    [switch]$InstallShortcut,
    [switch]$PublishRelease
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Resolve-SourceDir {
    $SysDrive = "$env:SystemDrive".TrimEnd('\')
    $Drive = [System.IO.DriveInfo]::GetDrives() |
        Where-Object { $_.IsReady -and $_.DriveType -eq [System.IO.DriveType]::Fixed } |
        Where-Object { $_.AvailableFreeSpace -gt 5GB -and $_.RootDirectory.FullName.TrimEnd('\') -ne $SysDrive } |
        Sort-Object AvailableFreeSpace -Descending |
        Select-Object -First 1
    $Base = if ($Drive) { $Drive.RootDirectory.FullName } else { $env:LOCALAPPDATA }
    return Join-Path $Base 'DarkFactoryBuild\src\GOOGLE-DAGI'
}

function Initialize-Git {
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

function Get-InstallerArgumentList {
    # Everything this launcher was given, forwarded to the clone's installer as plain tokens.
    param(
        [Parameter(Mandatory)][string]$Installer,
        [Parameter(Mandatory)][string]$SourceDir,
        [Parameter(Mandatory)][System.Collections.IDictionary]$Bound
    )
    $Forward = [System.Collections.Generic.List[string]]::new()
    $Forward.AddRange([string[]]@('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $Installer, '-RepoRoot', $SourceDir))
    foreach ($Name in @('Workspace', 'WorkerTabs', 'BridgePort', 'ChromeUserDataDir', 'Checks', 'KeepBuilds', 'NightlyAt')) {
        if ($Bound.Contains($Name) -and "$($Bound[$Name])") { $Forward.AddRange([string[]]@("-$Name", "$($Bound[$Name])")) }
    }
    foreach ($Name in @('DisableShadowGit', 'ForceRebuild', 'NoLaunch', 'RegisterNightlyUpdate', 'UnregisterNightlyUpdate', 'InstallShortcut', 'PublishRelease')) {
        if ($Bound.Contains($Name) -and $Bound[$Name]) { $Forward.Add("-$Name") }
    }
    return , $Forward.ToArray()
}

function Invoke-Git {
    param([Parameter(Mandatory)][string[]]$Arguments)
    & git @Arguments
    if ($LASTEXITCODE -ne 0) { throw "git $($Arguments -join ' ') failed (exit $LASTEXITCODE)." }
}

try {
    if (-not $IsWindows) { throw 'GOOGLE-DAGI installs on Windows only.' }
    Initialize-Git
    if ([string]::IsNullOrWhiteSpace($SourceDir)) { $SourceDir = Resolve-SourceDir }

    if (Test-Path -LiteralPath (Join-Path $SourceDir '.git')) {
        Write-Host "[source] Updating $SourceDir" -ForegroundColor Cyan
        try {
            Invoke-Git -Arguments @('-C', $SourceDir, 'pull', '--ff-only')
        } catch {
            # Offline, or local edits that block a fast-forward: start with the files already here.
            Write-Warning "Could not update $SourceDir, continuing with its current files. $($_.Exception.Message)"
        }
    } else {
        if ((Test-Path -LiteralPath $SourceDir) -and @(Get-ChildItem -LiteralPath $SourceDir -Force).Count -gt 0) {
            throw "$SourceDir exists, is not empty and is not a git clone. Move it away or pass -SourceDir."
        }
        $Parent = Split-Path -Path $SourceDir -Parent
        if (-not (Test-Path -LiteralPath $Parent)) { New-Item -ItemType Directory -Path $Parent -Force | Out-Null }
        Write-Host "[source] Cloning $RepoUrl into $SourceDir" -ForegroundColor Cyan
        Write-Host '         A private repository opens a GitHub sign-in window the first time.' -ForegroundColor Cyan
        Invoke-Git -Arguments @('clone', $RepoUrl, $SourceDir)
    }

    $Installer = Join-Path $SourceDir 'bootstrap\Install-GoogleDagi.ps1'
    $Forward = Get-InstallerArgumentList -Installer $Installer -SourceDir $SourceDir -Bound $PSBoundParameters
    # A child pwsh keeps the installer's own error handling and exit code intact.
    $Pwsh = [Environment]::ProcessPath
    if (-not $Pwsh -or [IO.Path]::GetFileNameWithoutExtension($Pwsh) -ne 'pwsh') { $Pwsh = Join-Path $PSHOME 'pwsh.exe' }
    & $Pwsh @Forward
    # Pasted into a console, 'exit' would close the window: only a script file exits.
    if ($PSCommandPath) { exit $LASTEXITCODE }
} catch {
    $Runtime = [System.Runtime.InteropServices.RuntimeInformation]
    $Message = @(
        "GOOGLE-DAGI SOURCE SETUP FAILURE $(Get-Date -Format o)"
        "Error: $($_.Exception.Message)"
        "Where: $("$($_.InvocationInfo.PositionMessage)".Trim())"
        "Stack: $("$($_.ScriptStackTrace)".Trim())"
        "Host: PowerShell $($PSVersionTable.PSVersion) | $($Runtime::OSDescription) | $($Runtime::OSArchitecture)"
    ) -join "`n"
    Write-Host $Message -ForegroundColor Red
    try {
        $Message | Set-Clipboard
        Write-Host '(This message is on your clipboard.)' -ForegroundColor Red
    } catch {
        Write-Warning "Clipboard unavailable: $($_.Exception.Message)"
    }
    if ($PSCommandPath) { exit 1 }
    $global:LASTEXITCODE = 1
}
