# Installs the latest stable robotou release on Windows after checking its SHA-256 against GitHub.
#
#   irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
#
# Uninstall the client with: .\install.ps1 -Uninstall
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

if ($Archive -eq '-Uninstall' -or $Archive -eq '--uninstall') {
    if ($args.Count -ne 1) { throw 'Usage: .\install.ps1 -Uninstall' }
    $exe = Join-Path $dir 'robotou.exe'
    if (-not (Test-Path -LiteralPath $exe)) {
        Write-Host "robotou is not installed at $exe"
        return
    }

    # Older releases have no installer receipt. Recognize the embedded completion
    # scripts without running whatever happens to be in the selected directory.
    function Test-RobotouBinary($File) {
        $item = Get-Item -LiteralPath $File -Force
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return $false }
        # Scan in chunks with an overlap for a marker spanning a chunk boundary.
        $marker = '# robotou completion'
        $stream = [IO.File]::OpenRead($item.FullName)
        try {
            if ($stream.ReadByte() -ne 0x4d -or $stream.ReadByte() -ne 0x5a) { return $false }
            $buffer = New-Object byte[] 65536
            $tail = ''
            while (($count = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) {
                $text = $tail + [Text.Encoding]::ASCII.GetString($buffer, 0, $count)
                if ($text.Contains($marker)) { return $true }
                $tail = $text.Substring([Math]::Max(0, $text.Length - $marker.Length + 1))
            }
            return $false
        } finally { $stream.Dispose() }
    }
    if (-not (Test-RobotouBinary $exe)) { throw "Unrecognized file at $exe. Nothing removed." }

    function Remove-RobotouCompletion($Folder) {
        $scriptPath = Join-Path $Folder 'robotou-completion.ps1'
        $startup = Join-Path $Folder 'Microsoft.PowerShell_profile.ps1'
        if (Test-Path -LiteralPath $startup -PathType Leaf) {
            if ((Get-Item -LiteralPath $startup -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
                Write-Warning "Check the robotou lines in the linked profile $startup"
                return
            }
            # Preserve UTF-8 / UTF-16, the BOM and the existing line endings.
            $reader = [IO.StreamReader]::new($startup, [Text.UTF8Encoding]::new($false, $true), $true)
            try {
                $text = $reader.ReadToEnd()
                $encoding = $reader.CurrentEncoding
            } catch [Text.DecoderFallbackException] {
                Write-Warning "Could not decode $startup. Check the robotou completion manually."
                return
            } finally { $reader.Dispose() }
            $line = ". '" + $scriptPath.Replace("'", "''") + "' # robotou: completions"
            $updated = $text -creplace ('(?m)^' + [regex]::Escape($line) + '(?:\r?\n|\z)'), ''
            if ($updated -cne $text) {
                $temp = "$startup.$([Guid]::NewGuid())"
                try {
                    [IO.File]::WriteAllText($temp, $updated, $encoding)
                    [IO.File]::Replace($temp, $startup, "$temp.bak")
                    [IO.File]::Delete("$temp.bak")
                } finally {
                    if ([IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
                }
            }
        }
        if ((Test-Path -LiteralPath $scriptPath -PathType Leaf) -and
            -not ((Get-Item -LiteralPath $scriptPath -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -and
            (Get-Content -LiteralPath $scriptPath -TotalCount 1) -ceq '# robotou completion') {
            Remove-Item -LiteralPath $scriptPath
        }
    }

    if ($env:ROBOTOU_NO_MODIFY_PATH -ne '1') {
        $docs = [Environment]::GetFolderPath('MyDocuments')
        if (-not $docs) { $docs = Join-Path $HOME 'Documents' }
        foreach ($shell in 'PowerShell', 'WindowsPowerShell') {
            Remove-RobotouCompletion (Join-Path $docs $shell)
        }
    }
    if ((Test-Path -LiteralPath "$exe.old") -and (Test-RobotouBinary "$exe.old")) {
        Remove-Item -LiteralPath "$exe.old"
    }
    Remove-Item -LiteralPath $exe
    if ($env:ROBOTOU_NO_MODIFY_PATH -ne '1') {
        # Only the dedicated, empty default directory is safe to drop from PATH.
        if ($dir -eq (Join-Path $env:LOCALAPPDATA 'Programs\robotou') -and
            -not (Get-ChildItem -LiteralPath $dir -Force)) {
            $path = [Environment]::GetEnvironmentVariable('Path', 'User')
            if (($path -split ';') -contains $dir) {
                $kept = ($path -split ';') -ne $dir
                [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
            }
        }
    }
    Write-Host "Uninstalled $exe. Settings and data kept. Open a new terminal."
    return
}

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
