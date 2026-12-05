# Starts OpenSSH Server on a throwaway Windows machine (a CI runner) for the current user, with
# a fresh key, and writes an ssh_config with a `Host win` entry for it into $Dir.
# Never run it on a machine of your own: it installs and starts a system service.
param([Parameter(Mandatory = $true)][string]$Dir)
$ErrorActionPreference = 'Stop'

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) {
    Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0 | Out-Null
}
# `cmd` is the shell remote commands run in (OpenSSH's default; set it in case the image did not).
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Force `
    -Value "$env:WINDIR\System32\cmd.exe" -PropertyType String | Out-Null
Start-Service sshd

$key = Join-Path $Dir 'id_ed25519'
& ssh-keygen -q -t ed25519 -N '' -f $key
if ($LASTEXITCODE -ne 0) { throw 'ssh-keygen failed' }
# The runner's user is an administrator: sshd reads its keys from ProgramData, which must be
# writable by Administrators and SYSTEM only.
$auth = "$env:ProgramData\ssh\administrators_authorized_keys"
Get-Content "$key.pub" | Set-Content -Encoding ascii $auth
& icacls $auth /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

$known = Join-Path $Dir 'known_hosts'
for ($i = 0; $i -lt 30; $i++) {
    $keys = & ssh-keyscan -t ed25519 localhost 2>$null
    if ($keys) { break }
    Start-Sleep -Seconds 1
}
if (-not $keys) { throw 'sshd does not answer on localhost:22' }
$keys | Set-Content -Encoding ascii $known

$slash = { param($p) $p -replace '\\', '/' }
@"
Host win
  HostName localhost
  User $env:USERNAME
  IdentityFile $(& $slash $key)
  IdentitiesOnly yes
  UserKnownHostsFile $(& $slash $known)
  StrictHostKeyChecking yes
"@ | Set-Content -Encoding ascii (Join-Path $Dir 'ssh_config')

& ssh -F (Join-Path $Dir 'ssh_config') -o BatchMode=yes win -- echo ssh-ok
if ($LASTEXITCODE -ne 0) { throw 'cannot log in to the local sshd' }
