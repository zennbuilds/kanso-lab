$ErrorActionPreference = "Stop"

$Repo = "zennbuilds/kanso-lab"
$Target = "x86_64-pc-windows-msvc"
$BinDir = Join-Path $env:LOCALAPPDATA "kanso-try\bin"
$BinPath = Join-Path $BinDir "kanso-try.exe"

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

function Install-FromRelease {
    $Version = if ($env:KANSO_TRY_VERSION) { $env:KANSO_TRY_VERSION } else { "latest" }
    $Url = if ($Version -eq "latest") {
        "https://github.com/$Repo/releases/latest/download/kanso-try-$Target.zip"
    } else {
        "https://github.com/$Repo/releases/download/$Version/kanso-try-$Target.zip"
    }
    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("kanso-try-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    try {
        $Zip = Join-Path $TmpDir "kanso-try.zip"
        Invoke-WebRequest -Uri $Url -OutFile $Zip -UseBasicParsing
        Expand-Archive -Path $Zip -DestinationPath $TmpDir -Force
        Copy-Item -Path (Join-Path $TmpDir "kanso-try.exe") -Destination $BinPath -Force
        return $true
    } catch {
        return $false
    } finally {
        Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    }
}

function Install-FromSource {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        return $false
    }
    if ($PSScriptRoot) {
        $Manifest = Join-Path $PSScriptRoot "Cargo.toml"
        if (Test-Path $Manifest) {
            Write-Host "Building kanso-try from local checkout..."
            cargo build --release --bin kanso-try --manifest-path $Manifest
            Copy-Item -Path (Join-Path $PSScriptRoot "target\release\kanso-try.exe") -Destination $BinPath -Force
            return $true
        }
    }
    Write-Host "Installing kanso-try from GitHub source via cargo..."
    cargo install --git "https://github.com/$Repo.git" --bin kanso-try --locked
    $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin\kanso-try.exe"
    if (Test-Path $CargoBin) {
        Copy-Item -Path $CargoBin -Destination $BinPath -Force
        return $true
    }
    return $false
}

$Installed = $false
if ($env:KANSO_TRY_FROM_SOURCE -ne "1") {
    $Installed = Install-FromRelease
}
if (-not $Installed) {
    $Installed = Install-FromSource
}
if (-not $Installed) {
    throw "Could not download prebuilt kanso-try binary and cargo is not installed. Install Rust from https://rustup.rs/ or grab a release from https://github.com/$Repo/releases."
}

function Add-ToPathSafe([string]$Existing, [string]$Dir) {
    $Normalized = $Dir.TrimEnd('\')
    $Entries = @()
    if ($Existing) {
        $Entries = $Existing.Split(';', [System.StringSplitOptions]::RemoveEmptyEntries) | ForEach-Object { $_.TrimEnd('\') }
    }
    if ($Entries -notcontains $Normalized) {
        $Updated = (@($Entries) + $Normalized) -join ';'
        return @{ Changed = $true; Value = $Updated }
    }
    return @{ Changed = $false; Value = $Existing }
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$PathUpdate = Add-ToPathSafe $UserPath $BinDir
if ($PathUpdate.Changed) {
    [Environment]::SetEnvironmentVariable("Path", $PathUpdate.Value, "User")
    Write-Host "Added $BinDir to your user PATH (new terminals will pick it up automatically)."
}
$SessionUpdate = Add-ToPathSafe $env:Path $BinDir
if ($SessionUpdate.Changed) {
    $env:Path = $SessionUpdate.Value
}

Write-Host ""
Write-Host "Installed kanso-try to $BinPath"
Write-Host "Next time you want to open your Kanso OS VM (or try live again),"
Write-Host "just open PowerShell or Windows Terminal and run: kanso-try"
Write-Host ""
& $BinPath @args
