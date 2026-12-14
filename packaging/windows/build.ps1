# Builds the Windows installers into target\release:
#   sftp-folders-<version>-x64.msi        SFTP Folders alone; needs WinFsp installed
#   sftp-folders-<version>-x64-setup.exe  installs WinFsp if needed, then the MSI
#
# Needs the Rust toolchain and the WiX command-line tool, version 5:
#   dotnet tool install --global wix --version 5.0.2
# (or pass -Wix with the path to wix.exe). WiX 6 and later also work but ask
# you to accept their licence first.
#
# The setup program carries the WinFsp installer, which is downloaded from
# the WinFsp releases on GitHub and checked against the hash below. Pass
# -MsiOnly to skip the download and the setup program.
param(
    [string]$Wix = "wix",
    [switch]$MsiOnly
)
$ErrorActionPreference = "Stop"
$root = Resolve-Path "$PSScriptRoot\..\.."

# The WinFsp release carried by the setup program. To update: change all three.
$winfspTag = "v2.2"
$winfspFile = "winfsp-2.2.26323.msi"
$winfspSha256 = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19"

cargo build --release --manifest-path "$root\Cargo.toml" -p sftp-folders -p sf-menu
if ($LASTEXITCODE -ne 0) { throw "the release build failed" }

$version = (cargo metadata --no-deps --format-version 1 --manifest-path "$root\Cargo.toml" |
    ConvertFrom-Json).packages | Where-Object name -eq "sftp-folders" | ForEach-Object version
$msi = "$root\target\release\sftp-folders-$version-x64.msi"

& $Wix build "$PSScriptRoot\sftp-folders.wxs" -arch x64 `
    -d "Version=$version" -d "BinDir=$root\target\release" -o $msi
if ($LASTEXITCODE -ne 0) { throw "wix failed building the MSI" }
Write-Host "Built $msi"
if ($MsiOnly) { return }

# Everything the setup program needs beyond the MSI is kept under target\.
$work = "$root\target\installer"
New-Item -ItemType Directory -Force $work | Out-Null

$winfsp = "$work\$winfspFile"
function Test-WinFsp { (Test-Path $winfsp) -and ((Get-FileHash $winfsp -Algorithm SHA256).Hash -eq $winfspSha256) }
if (-not (Test-WinFsp)) {
    $url = "https://github.com/winfsp/winfsp/releases/download/$winfspTag/$winfspFile"
    Write-Host "Downloading $url"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest $url -OutFile $winfsp -UseBasicParsing
    if (-not (Test-WinFsp)) {
        Remove-Item $winfsp
        throw "$winfspFile does not have the expected SHA-256 hash; not using it"
    }
}

# The bootstrapper extension must match the WiX version. It is added to
# target\installer\.wix rather than to your user profile.
$wixPath = (Get-Command $Wix).Source
$wixVersion = ((& $wixPath --version) -split '\+')[0]
$ext = "WixToolset.BootstrapperApplications.wixext"
$setup = "$root\target\release\sftp-folders-$version-x64-setup.exe"
Push-Location $work
try {
    if (-not ((& $wixPath extension list) -match [regex]::Escape("$ext $wixVersion"))) {
        & $wixPath extension add "$ext/$wixVersion"
        if ($LASTEXITCODE -ne 0) { throw "could not add the WiX extension $ext" }
    }
    & $wixPath build "$PSScriptRoot\bundle.wxs" -arch x64 -ext $ext `
        -d "Version=$version" -d "WinFspMsi=$winfsp" -d "AppMsi=$msi" -o $setup
    if ($LASTEXITCODE -ne 0) { throw "wix failed building the setup program" }
}
finally { Pop-Location }
Write-Host "Built $setup"
