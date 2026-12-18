$ErrorActionPreference = "Stop"

$Repo = "zennbuilds/kanso-lab"
$Target = "x86_64-pc-windows-msvc"
$BinDir = Join-Path $env:LOCALAPPDATA "kanso-lab\bin"
$BinPath = Join-Path $BinDir "kanso-lab.exe"

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

function Install-FromRelease {
    $Version = if ($env:KANSO_LAB_VERSION) { $env:KANSO_LAB_VERSION } else { "latest" }
    $Url = if ($Version -eq "latest") {
        "https://github.com/$Repo/releases/latest/download/kanso-lab-$Target.zip"
    } else {
        "https://github.com/$Repo/releases/download/$Version/kanso-lab-$Target.zip"
    }
    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("kanso-lab-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    try {
        $Zip = Join-Path $TmpDir "kanso-lab.zip"
        Invoke-WebRequest -Uri $Url -OutFile $Zip -UseBasicParsing
        Expand-Archive -Path $Zip -DestinationPath $TmpDir -Force
        Copy-Item -Path (Join-Path $TmpDir "kanso-lab.exe") -Destination $BinPath -Force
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
    $Manifest = Join-Path $PSScriptRoot "Cargo.toml"
    if (Test-Path $Manifest) {
        Write-Host "Building kanso-lab from local checkout..."
        cargo build --release --manifest-path $Manifest
        Copy-Item -Path (Join-Path $PSScriptRoot "target\release\kanso-lab.exe") -Destination $BinPath -Force
        return $true
    }
    Write-Host "Installing kanso-lab from GitHub source via cargo..."
    cargo install --git "https://github.com/$Repo.git" --locked
    $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin\kanso-lab.exe"
    if (Test-Path $CargoBin) {
        Copy-Item -Path $CargoBin -Destination $BinPath -Force
        return $true
    }
    return $false
}

$Installed = $false
if ($env:KANSO_LAB_FROM_SOURCE -ne "1") {
    $Installed = Install-FromRelease
}
if (-not $Installed) {
    $Installed = Install-FromSource
}
if (-not $Installed) {
    throw "Could not download prebuilt kanso-lab binary and cargo is not installed. Install Rust from https://rustup.rs/ or grab a release from https://github.com/$Repo/releases."
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($UserPath -notlike "*$BinDir*") {
    $NewPath = if ($UserPath) { "$UserPath;$BinDir" } else { $BinDir }
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    Write-Host "Added $BinDir to your user PATH (restart your terminal to pick it up)."
}

Write-Host "Installed kanso-lab to $BinPath"
& $BinPath setup @args
