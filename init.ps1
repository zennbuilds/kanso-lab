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
    if ($PSScriptRoot) {
        $Manifest = Join-Path $PSScriptRoot "Cargo.toml"
        if (Test-Path $Manifest) {
            Write-Host "Building kanso-lab from local checkout..."
            cargo build --release --manifest-path $Manifest
            Copy-Item -Path (Join-Path $PSScriptRoot "target\release\kanso-lab.exe") -Destination $BinPath -Force
            return $true
        }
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

Write-Host "Installed kanso-lab to $BinPath"
& $BinPath setup @args
