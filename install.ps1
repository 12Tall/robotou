# Installs robotou on Windows from the rolling `nightly` release (a build of the newest commit on
# main that passed CI), after checking its SHA-256 against the digest GitHub lists for it.
#
#   irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
#
# Installs to %LOCALAPPDATA%\Programs\robotou (or $env:ROBOTOU_INSTALL_DIR), adds it to your
# user PATH and installs PowerShell completion. Later, `robotou update` updates it.
$ErrorActionPreference = 'Stop'

$repo = '12Tall/robotou'
$target = 'x86_64-pc-windows-msvc'
$asset = "robotou-$target.zip"
$dir = if ($env:ROBOTOU_INSTALL_DIR) { $env:ROBOTOU_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\robotou' }

if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'robotou install: only 64-bit Windows has a published build'
}

$release = Invoke-RestMethod "https://api.github.com/repos/$repo/releases/tags/nightly"
$entry = $release.assets | Where-Object { $_.name -eq $asset } | Select-Object -First 1
if (-not $entry -or -not $entry.digest -or -not $entry.digest.StartsWith('sha256:')) {
    throw "robotou install: the nightly release has no $asset with a SHA-256"
}
$expected = $entry.digest.Substring(7).ToLower()

$work = Join-Path ([IO.Path]::GetTempPath()) ("robotou-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory $work | Out-Null
try {
    Write-Host "downloading $asset..."
    $zip = Join-Path $work $asset
    Invoke-WebRequest "https://github.com/$repo/releases/download/nightly/$asset" -OutFile $zip -UseBasicParsing
    $got = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    if ($got -ne $expected) {
        throw "robotou install: SHA-256 mismatch (got $got, expected $expected); nothing installed"
    }
    Expand-Archive $zip -DestinationPath $work
    New-Item -ItemType Directory -Force $dir | Out-Null
    $exe = Join-Path $dir 'robotou.exe'
    # A running robotou cannot be overwritten, but it can be moved aside.
    if (Test-Path $exe) {
        Remove-Item "$exe.old" -ErrorAction SilentlyContinue
        Move-Item $exe "$exe.old"
    }
    Copy-Item (Join-Path $work "robotou-$target\robotou.exe") $exe
    Write-Host "installed $(& $exe --version) to $exe"
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}

$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not (($path -split ';') -contains $dir)) {
    [Environment]::SetEnvironmentVariable('Path', ($(if ($path) { "$path;" } else { '' }) + $dir), 'User')
    Write-Host "added $dir to your user PATH; open a new terminal to use it"
}
if ($env:ROBOTOU_NO_MODIFY_PATH -ne '1') {
    try {
        & $exe completions install
        if ($LASTEXITCODE -ne 0) {
            Write-Host 'note: shell completion was not installed; run: robotou completions install'
        }
    } catch {
        Write-Host 'note: shell completion was not installed; run: robotou completions install'
    }
}
Write-Host 'update later with: robotou update'
