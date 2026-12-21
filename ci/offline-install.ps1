# Installs the built robotou with install.ps1 from a copied archive, as an offline machine would:
# checked against SHA256SUMS beside it, and refused when the sums do not match.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ("robotou-offline-" + [Guid]::NewGuid())
$name = 'robotou-x86_64-pc-windows-msvc'
$copy = Join-Path $work 'copy'
New-Item -ItemType Directory (Join-Path $copy $name) | Out-Null
Copy-Item (Join-Path $root 'target\debug\robotou.exe') (Join-Path $copy $name)
$zip = Join-Path $copy "$name.zip"
Compress-Archive -Path (Join-Path $copy $name) -DestinationPath $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
Set-Content -Path (Join-Path $copy 'SHA256SUMS') -Value "$hash  $name.zip"
$env:ROBOTOU_NO_MODIFY_PATH = '1'

$env:ROBOTOU_INSTALL_DIR = Join-Path $work 'good'
$log = & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $root 'install.ps1') $zip 2>&1 | Out-String
Write-Host $log
if ($LASTEXITCODE -ne 0 -or $log -notmatch "checked $name.zip against") { throw 'the offline install failed' }
& (Join-Path $env:ROBOTOU_INSTALL_DIR 'robotou.exe') --version

if ($log -match 'to your user PATH') { throw 'ROBOTOU_NO_MODIFY_PATH=1 still changed PATH' }

Set-Content -Path (Join-Path $copy 'SHA256SUMS') -Value ("0" * 64 + "  $name.zip")
$env:ROBOTOU_INSTALL_DIR = Join-Path $work 'bad'
# The refusal is written to stderr, which Stop would turn into this script's own error.
$ErrorActionPreference = 'Continue'
$log = & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $root 'install.ps1') $zip 2>&1 | Out-String
$ErrorActionPreference = 'Stop'
Write-Host $log
if ($LASTEXITCODE -eq 0) { throw 'a mismatched archive did not fail the install' }
if ($log -notmatch 'SHA-256 mismatch') { throw 'a mismatched archive was not refused' }
if (Test-Path (Join-Path $env:ROBOTOU_INSTALL_DIR 'robotou.exe')) { throw 'a mismatched archive was installed' }
Write-Host 'offline install: ok'

# Exercise online selection without using the network or an existing GitHub release.
$fixtureArchive = $zip
$fixtureDigest = $hash
function Invoke-RestMethod($Uri) {
    if ($Uri -cne 'https://api.github.com/repos/12Tall/robotou/releases/latest') { throw "Unexpected URL: $Uri" }
    return @{ tag_name = 'v0.1.0'; assets = @(@{ name = 'robotou-x86_64-pc-windows-msvc.zip'; digest = "sha256:$fixtureDigest" }) }
}
function Invoke-WebRequest([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
    if ($Uri -cne 'https://github.com/12Tall/robotou/releases/download/v0.1.0/robotou-x86_64-pc-windows-msvc.zip') {
        throw "Unexpected URL: $Uri"
    }
    Copy-Item -LiteralPath $fixtureArchive -Destination $OutFile
}
$env:ROBOTOU_ARCHIVE = ''
$env:ROBOTOU_INSTALL_DIR = Join-Path $work 'stable'
& (Join-Path $root 'install.ps1')
& (Join-Path $env:ROBOTOU_INSTALL_DIR 'robotou.exe') --version
if ($LASTEXITCODE -ne 0) { throw 'stable install failed' }
Write-Host 'stable install: ok'

# Both the saved installer and the README command must work without a download.
$installer = Join-Path $root 'install.ps1'
$exe = Join-Path $env:ROBOTOU_INSTALL_DIR 'robotou.exe'
$other = Join-Path $env:ROBOTOU_INSTALL_DIR 'keep.txt'
Copy-Item -LiteralPath $exe -Destination "$exe.old"
Set-Content -LiteralPath $other -Value 'keep'
& ([scriptblock]::Create((Get-Content -Raw -LiteralPath $installer))) -Uninstall
if ((Test-Path -LiteralPath $exe) -or (Test-Path -LiteralPath "$exe.old")) { throw 'client still installed' }
if ((Get-Content -LiteralPath $other) -ne 'keep') { throw 'other file lost' }
& $installer -Uninstall
Set-Content -LiteralPath $exe -Value 'different program'
$refused = $false
try { & $installer -Uninstall } catch { $refused = $_.Exception.Message -match 'Unrecognized file' }
if (-not $refused -or (Get-Content -LiteralPath $exe) -ne 'different program') { throw 'foreign file not protected' }
Write-Host 'uninstall: ok'
