#Requires -Version 7.0

# Tests for the Windows bootstrap scripts. The functions are loaded from each script's AST, so the
# scripts' main bodies (which install software) never run. Works with pwsh on Windows and Linux.
# Usage: pwsh -NoProfile -File tests/ps/bootstrap.test.ps1

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = Split-Path -Path (Split-Path -Path $PSScriptRoot -Parent) -Parent
$Installer = Join-Path $RepoRoot 'bootstrap/Install-GoogleDagi.ps1'
$Getter = Join-Path $RepoRoot 'bootstrap/Get-GoogleDagi.ps1'
$script:Failures = [System.Collections.Generic.List[string]]::new()
$script:Passed = 0

function Assert-True {
    param([bool]$Condition, [string]$Name)
    if ($Condition) { $script:Passed++ } else { $script:Failures.Add($Name) }
}

function Import-ScriptFunctions {
    param([string]$Path)
    $Tokens = $null
    $Errors = $null
    $Ast = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref]$Tokens, [ref]$Errors)
    Assert-True ($Errors.Count -eq 0) "$([IO.Path]::GetFileName($Path)) parses without errors"
    $Ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $false) |
        ForEach-Object { . ([scriptblock]::Create($_.Extent.Text)) ; Set-Item -Path "function:script:$($_.Name)" -Value (Get-Item "function:$($_.Name)").ScriptBlock }
}

Import-ScriptFunctions -Path $Installer
$RequiredRepoFiles = @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'extension\manifest.json', 'extension\background.js', 'extension\content.js', 'extension\cdp_shim.js')
Import-ScriptFunctions -Path $Getter
$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$Pwsh = Join-Path $PSHOME 'pwsh'
$Tmp = Join-Path ([IO.Path]::GetTempPath()) ("dagi-ps-test-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Tmp | Out-Null

try {
    # Both scripts: #Requires alone on line 1, then a blank line; no here-strings.
    foreach ($Path in @($Installer, $Getter)) {
        $Lines = [IO.File]::ReadAllLines($Path)
        $Name = [IO.Path]::GetFileName($Path)
        Assert-True ($Lines[0] -eq '#Requires -Version 7.0' -and $Lines[1] -eq '') "$Name starts with #Requires and a blank line"
        Assert-True (-not ((Get-Content -LiteralPath $Path -Raw) -match "@'|@`"")) "$Name has no here-strings"
        Assert-True (-not ((Get-Content -LiteralPath $Path -Raw) -match 'Invoke-Expression|WindowStyle\s+Hidden')) "$Name avoids AV-flagged patterns"
    }

    # Invoke-NativeChecked: stderr output must not abort under ErrorActionPreference=Stop.
    $Log = Join-Path $Tmp 'native.log'
    $Out = Invoke-NativeChecked -FilePath $Pwsh -Arguments @('-NoProfile', '-Command', "[Console]::Error.WriteLine('progress on stderr'); 'result on stdout'") -WorkingDirectory $Tmp -LogPath $Log -Quiet
    Assert-True ($Out -match 'progress on stderr' -and $Out -match 'result on stdout') 'native call captures stderr and stdout'
    $LogBytes = [IO.File]::ReadAllBytes($Log)
    Assert-True (-not ($LogBytes.Length -ge 3 -and $LogBytes[0] -eq 0xEF -and $LogBytes[1] -eq 0xBB)) 'compile log has no BOM'
    Assert-True (-not ([Text.Encoding]::UTF8.GetString($LogBytes).Contains("`r"))) 'compile log uses LF'
    $Threw = $false
    try {
        $null = Invoke-NativeChecked -FilePath $Pwsh -Arguments @('-NoProfile', '-Command', "'boom detail'; exit 7") -WorkingDirectory $Tmp -Quiet
    } catch {
        $Threw = $_.Exception.Message -match 'exit 7' -and $_.Exception.Message -match 'boom detail'
    }
    Assert-True $Threw 'non-zero exit throws with exit code and output'
    Assert-True ((Get-Location).Path -ne $Tmp) 'working directory is restored'

    # Toolchain pin is read from rust-toolchain.toml.
    $Pin = Get-PinnedToolchain -ToolchainFile (Join-Path $RepoRoot 'rust-toolchain.toml')
    Assert-True ($Pin -match '^\d+\.\d+\.\d+$') "pinned toolchain parsed ($Pin)"
    $BadToml = Join-Path $Tmp 'bad.toml'
    [IO.File]::WriteAllText($BadToml, "[toolchain]`nprofile = `"minimal`"`n", $Utf8NoBom)
    $Threw = $false
    try { $null = Get-PinnedToolchain -ToolchainFile $BadToml } catch { $Threw = $true }
    Assert-True $Threw 'missing channel throws'

    # Checksum files: bare hash or sha256sum style; anything else is rejected.
    $Hash = '0DC87B5146CAE6CC2F7DD73BA0C44D5937CDBB50B3937D6A5BB3B9A8F303876B'
    $ShaA = Join-Path $Tmp 'a.sha256'
    $ShaB = Join-Path $Tmp 'b.sha256'
    $ShaC = Join-Path $Tmp 'c.sha256'
    [IO.File]::WriteAllText($ShaA, "$Hash`n", $Utf8NoBom)
    [IO.File]::WriteAllText($ShaB, "$Hash  *rustup-init.exe`n", $Utf8NoBom)
    [IO.File]::WriteAllText($ShaC, '<html>not found</html>', $Utf8NoBom)
    Assert-True ((Read-Sha256File -Path $ShaA) -eq $Hash.ToLowerInvariant()) 'bare checksum file'
    Assert-True ((Read-Sha256File -Path $ShaB) -eq $Hash.ToLowerInvariant()) 'sha256sum-style checksum file'
    $Threw = $false
    try { $null = Read-Sha256File -Path $ShaC } catch { $Threw = $true }
    Assert-True $Threw 'non-checksum content is rejected'

    Assert-True ((Get-RustupInitUrl) -match '^https://static\.rust-lang\.org/rustup/dist/(x86_64|aarch64)-pc-windows-msvc/rustup-init\.exe$') 'rustup-init URL'

    # Extension ID: Chrome maps the first 16 bytes of SHA-256(SPKI) to 'a'..'p'.
    $IdFile = Join-Path $Tmp 'extension_identity.json'
    $Id = Get-ExtensionIdentity -IdentityFile $IdFile
    $Spki = [Convert]::FromBase64String($Id.PublicKeyBase64)
    $Hex = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Spki)).Substring(0, 32).ToLowerInvariant()
    $Expected = -join ($Hex.ToCharArray() | ForEach-Object { [char]([int][char]'a' + [Convert]::ToInt32([string]$_, 16)) })
    Assert-True ($Id.ExtensionId -eq $Expected) 'extension ID follows the Chrome algorithm'
    Assert-True ($Id.ExtensionId -match '^[a-p]{32}$') 'extension ID shape'
    $Again = Get-ExtensionIdentity -IdentityFile $IdFile
    Assert-True ($Again.ExtensionId -eq $Id.ExtensionId -and $Again.PublicKeyBase64 -eq $Id.PublicKeyBase64) 'identity persists across runs'

    # Build hash: independent of input order, sensitive to content.
    $A = Join-Path $Tmp 'a.rs'
    $B = Join-Path $Tmp 'b.rs'
    [IO.File]::WriteAllText($A, 'fn a() {}', $Utf8NoBom)
    [IO.File]::WriteAllText($B, 'fn b() {}', $Utf8NoBom)
    $H1 = Get-CompositeSha256 -Paths @($A, $B)
    Assert-True ($H1 -eq (Get-CompositeSha256 -Paths @($B, $A))) 'build hash ignores input order'
    [IO.File]::WriteAllText($B, 'fn b() { 1; }', $Utf8NoBom)
    Assert-True ($H1 -ne (Get-CompositeSha256 -Paths @($A, $B))) 'build hash changes with content'

    # Write-Utf8LfText normalises CRLF and appends a final newline, without BOM.
    $T = Join-Path $Tmp 'sub/t.txt'
    Write-Utf8LfText -Path $T -Content "x`r`ny"
    $TB = [IO.File]::ReadAllBytes($T)
    Assert-True ([Text.Encoding]::UTF8.GetString($TB) -eq "x`ny`n" -and $TB[0] -ne 0xEF) 'UTF-8 LF writer'

    # Chrome detection looks in Program Files and LOCALAPPDATA.
    $SavedLocal = $env:LOCALAPPDATA
    $SavedPf = $env:ProgramFiles
    $SavedPf86 = ${env:ProgramFiles(x86)}
    try {
        $env:ProgramFiles = Join-Path $Tmp 'pf'
        ${env:ProgramFiles(x86)} = Join-Path $Tmp 'pf86'
        $env:LOCALAPPDATA = Join-Path $Tmp 'local'
        Assert-True (-not (Test-ChromeInstalled)) 'no Chrome detected in empty folders'
        $ChromeDir = Join-Path $env:LOCALAPPDATA 'Google/Chrome/Application'
        New-Item -ItemType Directory -Path $ChromeDir -Force | Out-Null
        [IO.File]::WriteAllText((Join-Path $ChromeDir 'chrome.exe'), '', $Utf8NoBom)
        Assert-True (Test-ChromeInstalled) 'per-user Chrome detected'
        Assert-True ((Get-ChromeExePath) -eq (Join-Path $ChromeDir 'chrome.exe')) 'Chrome path is returned'
        # An empty placeholder exe has no version resource: the version reads as unknown.
        Assert-True ((Get-ChromeMajorVersion -ExePath (Get-ChromeExePath)) -eq 0) 'unreadable Chrome version is 0'
    } finally {
        $env:LOCALAPPDATA = $SavedLocal
        $env:ProgramFiles = $SavedPf
        ${env:ProgramFiles(x86)} = $SavedPf86
    }

    # vswhere lookup must survive an unset ProgramFiles(x86) and fall back to ProgramFiles.
    $SavedPf = $env:ProgramFiles
    $SavedPf86 = ${env:ProgramFiles(x86)}
    try {
        ${env:ProgramFiles(x86)} = $null
        $env:ProgramFiles = Join-Path $Tmp 'pf-vs'
        Assert-True ((Get-VsWherePath) -eq '') 'no vswhere found, no exception, with ProgramFiles(x86) unset'
        Assert-True (-not (Test-MsvcBuildTools)) 'MSVC reported missing instead of throwing'
        $VsDir = Join-Path $env:ProgramFiles 'Microsoft Visual Studio/Installer'
        New-Item -ItemType Directory -Path $VsDir -Force | Out-Null
        $FakeVsWhere = Join-Path $VsDir 'vswhere.exe'
        [IO.File]::WriteAllText($FakeVsWhere, '', $Utf8NoBom)
        Assert-True ((Get-VsWherePath) -eq $FakeVsWhere) 'vswhere found under ProgramFiles when x86 is unset'
    } finally {
        $env:ProgramFiles = $SavedPf
        ${env:ProgramFiles(x86)} = $SavedPf86
    }

    # The failure report names the step, the exact source line, the stack and the host.
    $script:Step = 'unit-test step'
    function Invoke-FailingStep { $null = Join-Path '' 'child' }
    $Record = $null
    try { Invoke-FailingStep } catch { $Record = $_ }
    $ReportDir = Join-Path $Tmp 'report'
    New-Item -ItemType Directory -Path $ReportDir | Out-Null
    $Report = Publish-FailureReport -ErrorRecord $Record -FactoryDir $ReportDir 3>$null
    Assert-True ($Report -match 'Step: unit-test step') 'report names the step'
    Assert-True ($Report -match "Join-Path ''") 'report shows the failing source line'
    Assert-True ($Report -match 'Invoke-FailingStep') 'report includes the stack'
    Assert-True ($Report -match 'Host: PowerShell \d') 'report includes the host'
    Assert-True (-not ($Report -match 'Script line:')) 'misleading line-number field is gone'
    Assert-True (Test-Path -LiteralPath (Join-Path $ReportDir 'last_bootstrap_error.txt')) 'report is saved to .factory'

    # Repository discovery without a script path (installer pasted into a console or run from a
    # string). Functions loaded here have no $PSScriptRoot, exactly like that case.
    $SavedLocal = $env:LOCALAPPDATA
    Push-Location $RepoRoot
    try {
        Assert-True ((Find-RepoRoot) -eq $RepoRoot) 'repository found from the current folder'
        Push-Location (Join-Path $RepoRoot 'bootstrap')
        try { Assert-True ((Find-RepoRoot) -eq $RepoRoot) 'repository found from its bootstrap folder' } finally { Pop-Location }
    } finally {
        Pop-Location
    }
    $Elsewhere = Join-Path $Tmp 'elsewhere'
    New-Item -ItemType Directory -Path $Elsewhere | Out-Null
    Push-Location $Elsewhere
    try {
        $env:LOCALAPPDATA = Join-Path $Tmp 'local-clone'
        Assert-True ((Find-RepoRoot) -eq '') 'no repository anywhere gives an empty result'
        $Clone = Join-Path $env:LOCALAPPDATA 'DarkFactoryBuild/src/GOOGLE-DAGI'
        foreach ($Rel in @('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'extension/manifest.json', 'extension/background.js', 'extension/content.js', 'extension/cdp_shim.js')) {
            $F = Join-Path $Clone $Rel
            New-Item -ItemType Directory -Path (Split-Path -Path $F -Parent) -Force | Out-Null
            [IO.File]::WriteAllText($F, '', $Utf8NoBom)
        }
        $Found = Find-RepoRoot
        Assert-True (($Found -replace '\\', '/') -like '*/local-clone/DarkFactoryBuild/src/GOOGLE-DAGI') "Get-GoogleDagi clone location found ($Found)"
        Remove-Item -LiteralPath (Join-Path $Clone 'Cargo.lock')
        Assert-True ((Find-RepoRoot) -eq '') 'an incomplete clone is not accepted'
    } finally {
        Pop-Location
        $env:LOCALAPPDATA = $SavedLocal
    }

    # Run as pasted text (no script file), a failing script must not exit the host process.
    # The installer fails fast on a missing -RepoRoot before installing anything.
    $Code = "& ([scriptblock]::Create([IO.File]::ReadAllText('$Installer'))) -RepoRoot '$(Join-Path $Tmp 'no-such-repo')' -NoLaunch *> `$null; 'STILL-HERE ' + `$LASTEXITCODE"
    $Out = & $Pwsh -NoProfile -Command $Code
    Assert-True ("$Out" -match 'STILL-HERE 1') "pasted installer keeps the console open and sets exit code 1 ($Out)"
    if (-not $IsWindows) {
        # Off Windows, Get-GoogleDagi fails at its first check, before any git or network use.
        $Code = "& ([scriptblock]::Create([IO.File]::ReadAllText('$Getter'))) *> `$null; 'STILL-HERE ' + `$LASTEXITCODE"
        $Out = & $Pwsh -NoProfile -Command $Code
        Assert-True ("$Out" -match 'STILL-HERE 1') "pasted Get-GoogleDagi keeps the console open ($Out)"
    }
    $Out = & $Pwsh -NoProfile -File $Installer -RepoRoot (Join-Path $Tmp 'no-such-repo') -NoLaunch *> $null
    Assert-True ($LASTEXITCODE -eq 1) 'installer run as a file exits 1 on failure'

    # Self-acquisition: the installer can clone or update the repository on its own.
    $PwshPath = Get-PwshPath
    Assert-True ((Test-Path -LiteralPath $PwshPath) -and [IO.Path]::GetFileNameWithoutExtension($PwshPath) -eq 'pwsh') "pwsh executable resolved ($PwshPath)"
    $DefaultSrc = Get-DefaultSourceDir
    Assert-True (($DefaultSrc -replace '\\', '/') -match '/DarkFactoryBuild/src/GOOGLE-DAGI$') "default source dir ($DefaultSrc)"
    if (Get-Command 'git' -ErrorAction SilentlyContinue) {
        $Bare = Join-Path $Tmp 'remote.git'
        & git clone -q --bare $RepoRoot $Bare 2>$null
        $CloneDir = Join-Path $Tmp 'src/GOOGLE-DAGI'
        $First = Sync-SourceClone -RepoUrl $Bare -SourceDir $CloneDir 6>$null
        Assert-True ($First -is [string] -and (Test-RepoRoot -Path $First)) "fresh clone returns one clean path ($First)"
        $Second = Sync-SourceClone -RepoUrl $Bare -SourceDir $CloneDir 6>$null
        Assert-True ($Second -is [string] -and $Second -eq $First) 'second run updates the same clone without polluting the result'
        $Squatter = Join-Path $Tmp 'occupied'
        New-Item -ItemType Directory -Path $Squatter | Out-Null
        [IO.File]::WriteAllText((Join-Path $Squatter 'notes.txt'), 'mine', $Utf8NoBom)
        $Threw = $false
        try { $null = Sync-SourceClone -RepoUrl $Bare -SourceDir $Squatter 6>$null } catch { $Threw = $_.Exception.Message -match 'not empty' }
        Assert-True $Threw 'a non-empty folder that is not a clone is never overwritten'
    }

    # E3: Chrome 144+ can be attached to; older or unknown versions get the extension fallback.
    Assert-True ((ConvertTo-ChromeMajor -Version '146.0.7680.31') -eq 146) 'Chrome major from a full version'
    Assert-True ((ConvertTo-ChromeMajor -Version '144') -eq 144) 'Chrome major from a bare number'
    Assert-True ((ConvertTo-ChromeMajor -Version '') -eq 0) 'empty Chrome version is 0'
    Assert-True ((ConvertTo-ChromeMajor -Version 'beta') -eq 0) 'garbage Chrome version is 0'
    Assert-True ((Get-ChromeMajorVersion -ExePath '') -eq 0) 'no Chrome path is version 0'
    Assert-True ((Get-ChromeMajorVersion -ExePath (Join-Path $Tmp 'missing.exe')) -eq 0) 'missing Chrome is version 0'
    $Advice = Get-ChromeAttachAdvice -Major 146
    Assert-True ($Advice -match 'chrome://inspect/#remote-debugging' -and $Advice -match 'Allow') 'Chrome 146 gets the one-time attach step'
    Assert-True ((Get-ChromeAttachAdvice -Major 143) -match 'too old' ) 'Chrome 143 is too old to attach'
    Assert-True ((Get-ChromeAttachAdvice -Major 0) -match 'not found') 'missing Chrome is reported'

    # The cockpit command line: positional arguments, then the optional Chrome folder.
    $CockpitArgs = Get-CockpitArgumentList -Workspace 'D:\ws one' -GitMode 'use-git' -WorkerTabs 4 -BridgePort 49300
    Assert-True ($CockpitArgs.Count -eq 4 -and $CockpitArgs[0] -eq '"D:\ws one"' -and $CockpitArgs[3] -eq '49300') 'cockpit arguments without a Chrome folder'
    $CockpitArgs = Get-CockpitArgumentList -Workspace 'D:\ws' -GitMode 'no-git' -ChromeUserDataDir 'C:\Users\u\AppData\Local\Google\Chrome\User Data\'
    Assert-True ($CockpitArgs.Count -eq 5) 'Chrome folder is forwarded'
    Assert-True ($CockpitArgs[4] -eq '"--chrome-user-data-dir=C:\Users\u\AppData\Local\Google\Chrome\User Data"') "Chrome folder is quoted without a trailing backslash ($($CockpitArgs[4]))"

    # The cockpit embeds these files, so the build hash and the repo check must cover them.
    $InstallerText = Get-Content -LiteralPath $Installer -Raw
    Assert-True ($InstallerText -match "'content\.js', 'cdp_shim\.js'") 'build hash covers the embedded page scripts'
    Assert-True ($InstallerText -match "'extension\\cdp_shim\.js'") 'repo check requires cdp_shim.js'

    # Drive probing never throws and returns plain paths.
    $Drives = @(Get-FixedDataDrive -MinFree 1)
    Assert-True (@($Drives | Where-Object { $_ -isnot [string] }).Count -eq 0) 'fixed-drive probe returns strings'

    # The clone must never land in the installer's build root (Windows paths ignore case).
    $Saved = $env:LOCALAPPDATA
    try {
        $env:LOCALAPPDATA = $Tmp
        $Src = Resolve-SourceDir
    } finally {
        $env:LOCALAPPDATA = $Saved
    }
    Assert-True (($Src -replace '\\', '/') -match '/DarkFactoryBuild/src/GOOGLE-DAGI$') "source dir is under DarkFactoryBuild/src ($Src)"
    Assert-True (-not (($Src -replace '\\', '/') -imatch '/DarkFactoryBuild/google-dagi$')) 'source dir differs from build root ignoring case'
} finally {
    Remove-Item -LiteralPath $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}

if ($script:Failures.Count -gt 0) {
    Write-Host "bootstrap tests: $($script:Passed) passed, $($script:Failures.Count) FAILED" -ForegroundColor Red
    $script:Failures | ForEach-Object { Write-Host "  FAIL: $_" -ForegroundColor Red }
    exit 1
}
Write-Host "bootstrap tests: $($script:Passed) passed" -ForegroundColor Green
