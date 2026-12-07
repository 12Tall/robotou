# Starts OpenSSH Server on a throwaway Windows machine (a CI runner) for the current user, with
# a fresh key, and writes an ssh_config with these hosts for it into $Dir:
#   win            this user, by key
#   win-new        the same, with no host key on record, where ssh asks whether to trust it
#   win-locked     this user, by a key whose passphrase is in $Dir\passphrase
#   win-password   the user robotou-pw, made here, who takes only the password in $Dir\password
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
$phrase = [guid]::NewGuid().ToString('N')
Set-Content -NoNewline -Encoding ascii -Path (Join-Path $Dir 'passphrase') -Value $phrase
$locked = Join-Path $Dir 'id_locked'
& ssh-keygen -q -t ed25519 -N $phrase -f $locked
if ($LASTEXITCODE -ne 0) { throw 'ssh-keygen failed' }
# The runner's user is an administrator: sshd reads its keys from ProgramData, which must be
# writable by Administrators and SYSTEM only.
$auth = "$env:ProgramData\ssh\administrators_authorized_keys"
Get-Content "$key.pub", "$locked.pub" | Set-Content -Encoding ascii $auth
& icacls $auth /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

# Letters of both cases, digits and a sign, as Windows wants of a password.
$password = 'Rb1-' + [guid]::NewGuid().ToString('N')
Set-Content -NoNewline -Encoding ascii -Path (Join-Path $Dir 'password') -Value $password
New-LocalUser -Name 'robotou-pw' -PasswordNeverExpires `
    -Password (ConvertTo-SecureString $password -AsPlainText -Force) | Out-Null
# Windows Server 2025 lets only administrators and `OpenSSH Users` in (AllowGroups).
foreach ($group in 'Users', 'OpenSSH Users') {
    if (Get-LocalGroup $group -ErrorAction SilentlyContinue) {
        Add-LocalGroupMember -Group $group -Member 'robotou-pw'
    }
}
Select-String -Path "$env:ProgramData\ssh\sshd_config" -Pattern '^\s*(Allow|Deny|Password|Match)' |
    ForEach-Object { $_.Line }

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
Host win-new
  HostKeyAlias robotou-new
  UserKnownHostsFile $(& $slash (Join-Path $Dir 'known_new'))
  StrictHostKeyChecking ask
Host win-password
  User robotou-pw
Host win-locked
  IdentityFile $(& $slash $locked)
Host win win-new win-password
  IdentityFile $(& $slash $key)
Host win win-new win-password win-locked
  HostName localhost
  User $env:USERNAME
  IdentitiesOnly yes
  UserKnownHostsFile $(& $slash $known)
  StrictHostKeyChecking yes
"@ | Set-Content -Encoding ascii (Join-Path $Dir 'ssh_config')

& ssh -F (Join-Path $Dir 'ssh_config') -o BatchMode=yes win -- echo ssh-ok
if ($LASTEXITCODE -ne 0) { throw 'cannot log in to the local sshd' }

# The password works without robotou, so that a test that fails is about robotou.
$ask = Join-Path $Dir 'ask.cmd'
"@type ""$(Join-Path $Dir 'password')""" | Set-Content -Encoding ascii $ask
$env:SSH_ASKPASS = $ask
$env:SSH_ASKPASS_REQUIRE = 'force'
& ssh -F (Join-Path $Dir 'ssh_config') -o NumberOfPasswordPrompts=1 win-password -- echo password-ok
$code = $LASTEXITCODE
Remove-Item Env:SSH_ASKPASS, Env:SSH_ASKPASS_REQUIRE
if ($code -ne 0) {
    Get-WinEvent -LogName OpenSSH/Operational -MaxEvents 15 | Format-List TimeCreated, Message
    throw 'robotou-pw cannot log in with its password'
}
