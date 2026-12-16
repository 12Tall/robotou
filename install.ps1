# Installs the latest stable robotou release on Windows after checking its SHA-256 against GitHub.
#
#   irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
#
# Without internet, give it a release archive copied from elsewhere (with the release's
# SHA256SUMS beside it, it is checked against that):
#
#   powershell -ExecutionPolicy Bypass -File install.ps1 robotou-x86_64-pc-windows-msvc.zip
#
# (or set $env:ROBOTOU_ARCHIVE to it).
#
# Installs to %LOCALAPPDATA%\Programs\robotou (or $env:ROBOTOU_INSTALL_DIR), adds it to your
# user PATH and installs PowerShell completion. Later, `robotou update` updates it (or
# `robotou update --from <archive>` without internet).
# Not a param() block: `irm | iex` must keep working.
$Archive = if ($args.Count -gt 0) { [string]$args[0] } elseif ($env:ROBOTOU_ARCHIVE) { $env:ROBOTOU_ARCHIVE } else { '' }
$ErrorActionPreference = 'Stop'

$repo = '12Tall/robotou'
$target = 'x86_64-pc-windows-msvc'
$asset = "robotou-$target.zip"
$dir = if ($env:ROBOTOU_INSTALL_DIR) { $env:ROBOTOU_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\robotou' }

if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'robotou install: only 64-bit Windows has a published build'
}

$work = Join-Path ([IO.Path]::GetTempPath()) ("robotou-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory $work | Out-Null
try {
    if ($Archive) {
        # A copied archive: nothing is downloaded.
        if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) {
            throw "robotou install: no such file: $Archive"
        }
        $name = Split-Path -Leaf $Archive
        if ($name -notlike 'robotou-*.zip') {
            throw "robotou install: $name is not a robotou release archive (robotou-<target>.zip)"
        }
        $zip = Join-Path $work $name
        Copy-Item -LiteralPath $Archive $zip
        $sums = Join-Path (Split-Path -Parent (Resolve-Path -LiteralPath $Archive)) 'SHA256SUMS'
        if (Test-Path -LiteralPath $sums) {
            $line = Get-Content -LiteralPath $sums | Where-Object {
                $parts = $_ -split '\s+', 2
                $parts.Count -eq 2 -and ($parts[1] -eq $name -or $parts[1] -eq "*$name")
            } | Select-Object -First 1
            if (-not $line) { throw "robotou install: $sums does not list $name; nothing installed" }
            $expected = ($line -split '\s+')[0].ToLower()
            $got = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
            if ($got -ne $expected) {
                throw "robotou install: SHA-256 mismatch (got $got, expected $expected); nothing installed"
            }
            Write-Host "checked $name against $sums"
        } else {
            Write-Host "note: no SHA256SUMS beside $name, so it is not checked against the release's sums"
        }
    } else {
        $release = Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest"
        $tag = $release.tag_name
        if ($tag -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') {
            throw 'robotou install: invalid stable release tag'
        }
        $entry = $release.assets | Where-Object { $_.name -eq $asset } | Select-Object -First 1
        if (-not $entry -or -not $entry.digest -or -not $entry.digest.StartsWith('sha256:')) {
            throw "robotou install: the stable release has no $asset with a SHA-256"
        }
        $expected = $entry.digest.Substring(7).ToLower()
        Write-Host "downloading $asset..."
        $zip = Join-Path $work $asset
        Invoke-WebRequest "https://github.com/$repo/releases/download/$tag/$asset" -OutFile $zip -UseBasicParsing
        $got = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
        if ($got -ne $expected) {
            throw "robotou install: SHA-256 mismatch (got $got, expected $expected); nothing installed"
        }
    }
    $unpacked = Join-Path $work 'unpacked'
    Expand-Archive $zip -DestinationPath $unpacked
    $fresh = Get-ChildItem -Path $unpacked -Recurse -Filter 'robotou.exe' | Select-Object -First 1
    if (-not $fresh) { throw "robotou install: no robotou.exe in $(Split-Path -Leaf $zip)" }
    New-Item -ItemType Directory -Force $dir | Out-Null
    $exe = Join-Path $dir 'robotou.exe'
    # A running robotou cannot be overwritten, but it can be moved aside.
    if (Test-Path $exe) {
        Remove-Item "$exe.old" -ErrorAction SilentlyContinue
        Move-Item $exe "$exe.old"
    }
    Copy-Item $fresh.FullName $exe
    Write-Host "installed $(& $exe --version) to $exe"
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}

$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($env:ROBOTOU_NO_MODIFY_PATH -eq '1') {
    if (-not (($path -split ';') -contains $dir)) {
        Write-Host "note: $dir is not on your PATH (ROBOTOU_NO_MODIFY_PATH=1: PATH left alone)"
    }
} elseif (-not (($path -split ';') -contains $dir)) {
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
