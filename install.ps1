$ErrorActionPreference = "Stop"

$InstallDir = "$env:USERPROFILE\.hyprlayer"
$BinDir = "$InstallDir\bin"

$Repo = "BrightBlock/hyprlayer-cli"
$Web = "https://github.com"
$GitHubAPI = "https://api.github.com/repos/$Repo/releases/tags"

Write-Host "Fetching latest release..." -ForegroundColor Cyan

# Windows PowerShell 5.1 doesn't read this variable itself.
if ($env:HTTPS_PROXY) {
    [System.Net.WebRequest]::DefaultWebProxy = New-Object System.Net.WebProxy($env:HTTPS_PROXY)
}

# The page redirects to the latest release's tag, without the API's hourly limit.
try {
    $Request = [System.Net.WebRequest]::Create("$Web/$Repo/releases/latest")
    $Request.Method = "HEAD"
    $Response = $Request.GetResponse()
    $ReleasePage = $Response.ResponseUri.AbsoluteUri
    $Response.Close()
} catch {
    Write-Host "Error: Could not reach GitHub to find the latest release" -ForegroundColor Red
    Write-Host $_.Exception.Message -ForegroundColor Red
    exit 1
}

if ($ReleasePage -notmatch ('^' + [regex]::Escape($Web) + '/[\w.-]+/[\w.-]+/releases/tag/(v\d+\.\d+\.\d+)$')) {
    Write-Host "Error: Could not determine latest release version" -ForegroundColor Red
    exit 1
}
$Version = $Matches[1]

$Binary = "hyprlayer-x86_64-pc-windows-msvc.exe"

Write-Host "Installing HyprLayer $Version..." -ForegroundColor Green

if (Test-Path $InstallDir) {
    Write-Host "Warning: HyprLayer is already installed at $InstallDir" -ForegroundColor Yellow
    $Response = Read-Host "Do you want to reinstall? [y/N]"
    if ($Response -notmatch '^[Yy]$') {
        Write-Host "Installation cancelled."
        exit 0
    }
}

$BinaryPath = "$BinDir\hyprlayer.exe"
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("hyprlayer-install-" + [guid]::NewGuid().ToString("N"))
$TempBinaryPath = Join-Path $TempDir "hyprlayer.exe"
# Beside the old binary, so that replacing it doesn't copy across drives.
$StagedPath = "$BinDir\.hyprlayer-$([guid]::NewGuid().ToString("N"))-new.exe"
$SumsPath = Join-Path $TempDir "SHA256SUMS"
$DownloadUrl = "$Web/$Repo/releases/download/$Version"

New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
try {
    $Digests = @()
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$DownloadUrl/SHA256SUMS" -OutFile $SumsPath
        $Digests = @(Get-Content $SumsPath | Where-Object {
            $_ -match ('^[A-Fa-f0-9]{64} [ *]' + [regex]::Escape($Binary) + '$')
        } | ForEach-Object { $_.Substring(0, 64) })
    } catch {
        # Releases up to 1.6.5 have no checksum file. Any other failure must stop here.
        if (-not $_.Exception.Response -or [int]$_.Exception.Response.StatusCode -ne 404) { throw }
        $Release = Invoke-RestMethod -UseBasicParsing -Uri "$GitHubAPI/$Version"
        $Digests = @($Release.assets | Where-Object {
            $_.name -eq $Binary -and $_.digest -match '^sha256:[A-Fa-f0-9]{64}$'
        } | ForEach-Object { $_.digest.Substring(7) })
    }
    if ($Digests.Count -ne 1) {
        Write-Host "Error: GitHub release $Version lists no valid sha256 digest for $Binary" -ForegroundColor Red
        Write-Host "       Refusing to install an unverified binary." -ForegroundColor Red
        throw "No sha256 digest for $Binary"
    }
    $Expected = $Digests[0].ToLower()

    Write-Host "Downloading $Binary ($Version)..." -ForegroundColor Cyan
    Invoke-WebRequest -UseBasicParsing -Uri "$DownloadUrl/$Binary" -OutFile $TempBinaryPath

    $Actual = (Get-FileHash -Algorithm SHA256 $TempBinaryPath).Hash.ToLower()
    if ($Actual -ne $Expected) {
        Write-Host "Error: SHA256 mismatch for $Binary" -ForegroundColor Red
        Write-Host "  expected: $Expected" -ForegroundColor Red
        Write-Host "  actual:   $Actual" -ForegroundColor Red
        # `throw` (not `exit`) so PowerShell runs the `finally` block below
        # and the unverified binary is removed from $TempDir before exit.
        throw "SHA256 mismatch for $Binary"
    }
    Write-Host "Checksum verified ($Expected)" -ForegroundColor Green

    # Replaces only the installer's own files: the folder can hold a person's files too.
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    Move-Item $TempBinaryPath $StagedPath
    try {
        Move-Item -Force $StagedPath $BinaryPath
    } catch {
        Write-Host "Error: Could not replace $BinaryPath" -ForegroundColor Red
        Write-Host "       Close other hyprlayer programs and try again." -ForegroundColor Red
        throw
    }
    Set-Content -Path "$BinDir\hyprlayer.install-method" -Value "windows-installer" -NoNewline -Encoding ascii
}
finally {
    if (Test-Path $StagedPath) {
        Remove-Item -Force $StagedPath -ErrorAction SilentlyContinue
    }
    if (Test-Path $TempDir) {
        Remove-Item -Recurse -Force $TempDir -ErrorAction SilentlyContinue
    }
}

Write-Host ""
Write-Host "Claude and Codex agent files will be provisioned automatically on first use." -ForegroundColor Yellow

$VCRuntimeInstalled = Test-Path "$env:SystemRoot\System32\vcruntime140.dll"
if (-not $VCRuntimeInstalled) {
    Write-Host ""
    Write-Host "Warning: Visual C++ Runtime not found!" -ForegroundColor Red
    Write-Host "HyprLayer requires the Visual C++ Redistributable to run." -ForegroundColor Yellow
    Write-Host ""
    Write-Host "Download and install from:" -ForegroundColor Yellow
    Write-Host "  https://aka.ms/vs/17/release/vc_redist.x64.exe" -ForegroundColor Cyan
    Write-Host ""
}

Write-Host ""
Write-Host "Installation successful!" -ForegroundColor Green
Write-Host ""
Write-Host "HyprLayer has been installed to: $BinDir"

$UserPath = [Environment]::GetEnvironmentVariable('PATH', 'User')
if ($UserPath -notlike "*$BinDir*") {
    [Environment]::SetEnvironmentVariable('PATH', "$UserPath;$BinDir", 'User')
    $env:PATH = "$env:PATH;$BinDir"
    Write-Host ""
    Write-Host "Added $BinDir to your PATH." -ForegroundColor Green
    Write-Host "Restart your terminal for PATH changes to take effect." -ForegroundColor Yellow
} else {
    Write-Host "$BinDir is already in your PATH." -ForegroundColor Green
}

Write-Host ""
Write-Host "Run 'hyprlayer --version' to verify the installation." -ForegroundColor Green
Write-Host ""
Write-Host "To uninstall, remove $BinaryPath and $BinDir\hyprlayer.install-method" -ForegroundColor Yellow
