<#
.SYNOPSIS
Installs corefarm-helper and/or corefarm-coordinator as Windows services.

.DESCRIPTION
Run from an elevated PowerShell in the unpacked release archive:

    powershell -ExecutionPolicy Bypass -File .\install-service.ps1 -Helper

Copies the corefarm binaries to -InstallDir (and adds it to the system PATH),
creates C:\ProgramData\corefarm with a config file, work directory and log
directory that only Administrators, SYSTEM and the service account can read,
registers the services (running as NT AUTHORITY\LocalService, started with
Windows, restarted on failure) and starts them.

Settings go into C:\ProgramData\corefarm\config.toml; restart the service
after changing it. Logs: C:\ProgramData\corefarm\log\<service>.log.

.PARAMETER Helper
Install corefarm-helper (the default when neither -Helper nor -Coordinator is given).

.PARAMETER Coordinator
Install corefarm-coordinator.

.PARAMETER Uninstall
Stop and remove the selected services. Binaries and C:\ProgramData\corefarm are kept.

.PARAMETER InstallDir
Where to put the binaries (default: C:\Program Files\corefarm).

.PARAMETER OpenFirewall
Allow inbound TCP 7700 (helper) / 7690 (coordinator) in Windows Firewall.

.PARAMETER NoStart
Register the services without starting them.
#>
[CmdletBinding()]
param(
    [switch]$Helper,
    [switch]$Coordinator,
    [switch]$Uninstall,
    [string]$InstallDir = (Join-Path $env:ProgramFiles 'corefarm'),
    [switch]$OpenFirewall,
    [switch]$NoStart
)

$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script from an elevated PowerShell (Run as administrator).'
}
if (-not $Helper -and -not $Coordinator) { $Helper = $true }

$services = @()
if ($Helper) { $services += 'corefarm-helper' }
if ($Coordinator) { $services += 'corefarm-coordinator' }
$data = Join-Path $env:ProgramData 'corefarm'
$config = Join-Path $data 'config.toml'

function Invoke-Corefarm([string]$exe, [string[]]$arguments) {
    & (Join-Path $InstallDir "$exe.exe") @arguments
    if ($LASTEXITCODE -ne 0) { throw "$exe $($arguments -join ' ') failed with exit code $LASTEXITCODE" }
}

if ($Uninstall) {
    foreach ($s in $services) {
        if (Get-Service -Name $s -ErrorAction SilentlyContinue) { Invoke-Corefarm $s @('service', 'uninstall') }
        Get-NetFirewallRule -Name $s -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    }
    return
}

# Binaries. Stop running services first: Windows locks running executables.
foreach ($s in $services) {
    if ((Get-Service -Name $s -ErrorAction SilentlyContinue).Status -eq 'Running') {
        Stop-Service -Name $s
        # The program ends a moment after the service reports "stopped".
        Wait-Process -Name $s -Timeout 30 -ErrorAction SilentlyContinue
    }
}
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
foreach ($exe in Get-ChildItem -Path (Join-Path $PSScriptRoot '*.exe')) {
    $target = Join-Path $InstallDir $exe.Name
    # A running program (corefarmd, the other service) can't be overwritten, but
    # renamed. It goes on with the old file until its next start.
    if (Test-Path $target) {
        $old = "$target.$([Guid]::NewGuid().ToString('N')).old"
        Move-Item -Path $target -Destination $old
    }
    Copy-Item -Path $exe.FullName -Destination $target
}
# Old files that are still in use stay until the next run.
Get-ChildItem -Path (Join-Path $InstallDir '*.exe.*.old') | Remove-Item -Force -ErrorAction SilentlyContinue
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
if (($machinePath -split ';') -notcontains $InstallDir) {
    [Environment]::SetEnvironmentVariable('Path', "$machinePath;$InstallDir", 'Machine')
}

# Data directory: Administrators and SYSTEM full control, LocalService (the
# services' account) modify. Not readable by other users, because the
# helper's control token (helper\control.addr) lives here.
foreach ($d in @($data, (Join-Path $data 'helper'), (Join-Path $data 'log'))) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
}
& icacls.exe $data /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' '*S-1-5-19:(OI)(CI)M' /Q | Out-Null
if ($LASTEXITCODE -ne 0) { throw "icacls failed with exit code $LASTEXITCODE" }
# Everything inside inherits this. (OI)(CI) is for directories only: set on
# existing files, it would lock everybody out.
& icacls.exe (Join-Path $data '*') /reset /T /Q | Out-Null
if ($LASTEXITCODE -ne 0) { throw "icacls failed with exit code $LASTEXITCODE" }

if (-not (Test-Path $config)) {
    # TOML literal strings ('...') keep the backslashes as they are.
    $text = @"
# corefarm configuration for the Windows services. Every setting is optional.
# Reference: https://thorsten-klein.github.io/corefarm/configuration/config-file.html
# Restart the services after changes (Restart-Service corefarm-helper).

[helper]
workdir = '$data\helper'
# listen = "0.0.0.0:7700"        # default 127.0.0.1:7700 only serves this machine
# slots = 8
# tls = 'C:\ProgramData\corefarm\tls'
# coordinator = "coord.example.com:7690"
# schedule = ["18:00-08:00"]

[coordinator]
state = '$data\coordinator.json'
# listen = "0.0.0.0:7690"
# ui = "127.0.0.1:7680"
"@
    Set-Content -Path $config -Value $text -Encoding ascii
    Write-Host "Created $config"
}

$ports = @{ 'corefarm-helper' = 7700; 'corefarm-coordinator' = 7690 }
foreach ($s in $services) {
    if (-not (Get-Service -Name $s -ErrorAction SilentlyContinue)) {
        Invoke-Corefarm $s @('service', 'install', '--', '--config', $config)
    }
    if ($OpenFirewall -and -not (Get-NetFirewallRule -Name $s -ErrorAction SilentlyContinue)) {
        New-NetFirewallRule -Name $s -DisplayName $s -Direction Inbound -Protocol TCP `
            -LocalPort $ports[$s] -Program (Join-Path $InstallDir "$s.exe") -Action Allow | Out-Null
    }
    if (-not $NoStart) {
        Start-Service -Name $s
        Write-Host "Started $s"
    }
}
Write-Host "Settings: $config, logs: $(Join-Path $data 'log')"
if ($Helper) { Write-Host 'Check the helper with: corefarm-helper status' }
