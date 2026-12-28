<#
.SYNOPSIS
Sets up corefarm services from the unpacked Windows archive.

.DESCRIPTION
Run setup.cmd in the unpacked archive. It asks for every value that is not
given as an option, creates the certificates, starts the services and checks
that they work. Run it again to upgrade: config and certificates are kept.

Programs go to -InstallDir, settings and logs to C:\ProgramData\corefarm. The
services are installed by install-service.ps1. Join files go to the current
directory.

.PARAMETER Coordinator
Run the coordinator on this machine (-NoCoordinator: don't).

.PARAMETER Helper
Run a helper on this machine (-NoHelper: don't).

.PARAMETER InstallDir
Where to put the programs (default: C:\Program Files\corefarm).

.PARAMETER Address
Name or IP under which other machines reach this one (default: its main IP).

.PARAMETER Join
HOST:PORT of the helper's coordinator (default with -Coordinator: this machine).

.PARAMETER Slots
Jobs the helper runs at once (default: number of CPUs).

.PARAMETER Tls
Use existing certificates: a directory with ca.pem, helper.pem and helper.key,
or the helper-certs.tar of the coordinator.

.PARAMETER NewCerts
Create new certificates (default with -Coordinator).

.PARAMETER NoTls
No certificates: anyone on the network can run jobs here.

.PARAMETER User
Create the join file USER.tar for a developer machine (-NoUser: don't).

.PARAMETER Firewall
Open the ports in Windows Firewall (-NoFirewall: don't).

.PARAMETER NoStart
Install only, don't start the services.

.PARAMETER Yes
Don't ask, use the defaults.

.PARAMETER Uninstall
Stop and remove the services. Files are kept.

.PARAMETER OutDir
Where to put join files (default: the current directory).
#>
[CmdletBinding()]
param(
    [switch]$Coordinator, [switch]$NoCoordinator,
    [switch]$Helper, [switch]$NoHelper,
    [string]$InstallDir,
    [string]$Address,
    [string]$Join,
    [string]$Slots,
    [string]$Tls, [switch]$NewCerts, [switch]$NoTls,
    [string]$User, [switch]$NoUser,
    [switch]$Firewall, [switch]$NoFirewall,
    [switch]$NoStart,
    [switch]$Yes,
    [switch]$Uninstall,
    [string]$OutDir = (Get-Location -PSProvider FileSystem).ProviderPath,
    [switch]$Elevated   # set when the script restarts itself as administrator
)

$ErrorActionPreference = 'Stop'

function Stop-Setup([string]$message) {
    Write-Host "setup: $message" -ForegroundColor Red
    if ($Elevated) { Read-Host 'Press Enter to close' | Out-Null }
    exit 1
}
trap { Stop-Setup $_.Exception.Message }

if ($Tls) { $Tls = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Tls) }

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'corefarm setup needs administrator rights, it continues in a new window'
    $PSBoundParameters['OutDir'] = $OutDir
    $PSBoundParameters['Elevated'] = [switch]$true
    if ($Tls) { $PSBoundParameters['Tls'] = $Tls }
    $line = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    foreach ($p in $PSBoundParameters.GetEnumerator()) {
        if ($p.Value -is [switch]) { if ($p.Value) { $line += " -$($p.Key)" } }
        elseif ("$($p.Value)" -match '"') { Stop-Setup "-$($p.Key) must not contain quotes" }
        else { $line += " -$($p.Key) `"$("$($p.Value)".TrimEnd('\'))`"" }
    }
    $process = Start-Process powershell.exe -Verb RunAs -ArgumentList $line -Wait -PassThru
    exit $process.ExitCode
}

$installer = Join-Path $PSScriptRoot 'install-service.ps1'
if (-not $InstallDir -and $Uninstall) { $InstallDir = Join-Path $env:ProgramFiles 'corefarm' }
if ($Uninstall) {
    & $installer -Helper -Coordinator -Uninstall -InstallDir $InstallDir
    # Windows removes a service, and unlocks its program, only once it has stopped.
    for ($i = 0; $i -lt 30; $i++) {
        $left = @(Get-Service -Name 'corefarm-*' -ErrorAction SilentlyContinue) + @(Get-Process -Name 'corefarm-*' -ErrorAction SilentlyContinue)
        if (-not $left) { break }
        Start-Sleep -Seconds 1
    }
    Write-Host "Removed the services. $InstallDir and $env:ProgramData\corefarm are kept."
    if ($Elevated) { Read-Host 'Press Enter to close' | Out-Null }
    exit 0
}

# --- Checks: return what is wrong, or nothing ---
$checkDir = { param($v)
    if ($v -notmatch '^[A-Za-z]:\\[^"'']+$') { 'must be a full path, like C:\Program Files\corefarm' }
    elseif ($v.TrimEnd('\') -eq $PSScriptRoot.TrimEnd('\')) { 'must not be the unpacked archive itself' } }
$checkHost = { param($v) if ($v -notmatch '^[A-Za-z0-9._-]+$') { 'must be a host name or IP address' } }
$checkJoin = { param($v) if ($v -notmatch '^[A-Za-z0-9._-]+:[0-9]+$') { 'must be HOST:PORT, like buildbox1:7690' } }
$checkSlots = { param($v) if ($v -notmatch '^[1-9][0-9]{0,4}$') { 'must be a number above 0' } }
$checkYesNo = { param($v) if ($v -notmatch '^(yes|no|y|n)$') { 'please answer yes or no' } }
$checkUser = { param($v)
    if ($v -eq '-') { return }
    if ($v -notmatch '^[A-Za-z0-9_][A-Za-z0-9._-]*$' -or $v -eq 'helper-certs') { 'only letters, digits and . _ - are allowed' }
    elseif (Test-Path -LiteralPath (Join-Path $OutDir "$v.tar")) { "$(Join-Path $OutDir "$v.tar") exists already" } }
$certFiles = @('ca.pem', 'helper.pem', 'helper.key')
$tar = Join-Path $env:SystemRoot 'System32\tar.exe'
$checkTls = { param($v)
    if ($v -and (Test-Path -LiteralPath $v -PathType Container)) {
        foreach ($f in $certFiles) { if (-not (Test-Path -LiteralPath (Join-Path $v $f))) { "$v\$f is missing"; return } }
    } elseif ($v -and (Test-Path -LiteralPath $v -PathType Leaf)) {
        if (-not (Test-Path $tar)) { 'this Windows has no tar.exe; unpack the file and give the directory'; return }
        $list = @(& $tar -tf $v)
        foreach ($f in $certFiles) { if ($list -notcontains $f) { "$f is missing in $v"; return } }
    } else { "'$v' is not a directory or tar file" } }
$checkTlsOrNew = { param($v) if ($v -ne 'new') { & $checkTls $v } }

# Asks once; an empty answer means the default.
function Read-Answer([string]$question, [string]$default) {
    $prompt = $question
    if ($default) { $prompt += " [$default]" }
    $answer = "$(Read-Host $prompt)".Trim()
    if ($answer) { return $answer }
    return $default
}
# Returns $value if given, else asks; without questions, the default.
function Get-Answer([string]$value, [string]$question, [string]$default, [scriptblock]$check) {
    if ($value -or $Yes) {
        $name = $question
        if ($value) { $name = $value } else { $value = $default }
        $why = & $check $value
        if ($why) { throw "${name}: $why" }
        return $value
    }
    for ($i = 0; $i -lt 10; $i++) {
        $answer = Read-Answer $question $default
        $why = & $check $answer
        if (-not $why) { return $answer }
        Write-Warning "$why"
    }
    throw 'too many wrong answers'
}
function Get-YesNo([bool]$on, [bool]$off, [string]$question, [bool]$default) {
    if ($on -and $off) { throw "$question both yes and no are given" }
    if ($on) { return $true }
    if ($off) { return $false }
    $text = 'no'
    if ($default) { $text = 'yes' }
    return (Get-Answer '' "$question (yes/no)" $text $checkYesNo) -match '^y'
}

# --- 1. Ask for everything first; nothing is changed until then ---
$data = Join-Path $env:ProgramData 'corefarm'
$config = Join-Path $data 'config.toml'
$tlsDir = Join-Path $data 'tls'

# The uncommented lines of a config section, or $null if it is not there.
function Get-Section([string]$name) {
    if (-not (Test-Path $config)) { return $null }
    $found = $false
    $lines = @()
    foreach ($line in Get-Content $config) {
        if ($line -match '^\s*\[+([^\]]+)\]') { $in = $Matches[1].Trim() -eq $name; if ($in) { $found = $true }; continue }
        if ($in -and $line -match '^\s*[A-Za-z_]+\s*=') { $lines += $line }
    }
    if ($found) { return ,$lines }
    return $null
}
function Test-Configured([string]$name) {
    return [bool](@(Get-Section $name) -match '^\s*listen\s*=')
}
function Test-Service([string]$name) { return [bool](Get-Service -Name $name -ErrorAction SilentlyContinue) }

$InstallDir = (Get-Answer $InstallDir 'Install directory' (Join-Path $env:ProgramFiles 'corefarm') $checkDir).TrimEnd('\')
$caDir = Join-Path $InstallDir 'ca'
$fresh = -not (Test-Service 'corefarm-helper') -and -not (Test-Service 'corefarm-coordinator') -and -not $Yes
$isCoordinator = Get-YesNo $Coordinator $NoCoordinator 'Run the coordinator here? One machine per farm' ($fresh -or (Test-Service 'corefarm-coordinator'))
$isHelper = Get-YesNo $Helper $NoHelper 'Run build jobs here, as a helper?' ($fresh -or (Test-Service 'corefarm-helper'))
if (-not $isCoordinator -and -not $isHelper) { throw 'nothing to do: choose the coordinator, a helper or both' }

foreach ($s in @(Get-CimInstance Win32_Service -Filter "Name LIKE 'corefarm-%'")) {
    if ($s.PathName -notlike "*$InstallDir\*") { throw "$($s.Name) is installed from another directory; run setup.cmd -Uninstall first" }
}

if ($isCoordinator) {
    $ip = ''
    $route = Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue |
        Sort-Object { $_.RouteMetric + $_.InterfaceMetric } | Select-Object -First 1
    if ($route) {
        $ip = Get-NetIPAddress -InterfaceIndex $route.InterfaceIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Select-Object -First 1 -ExpandProperty IPAddress
    }
    $Address = Get-Answer $Address 'Name or IP under which other machines reach this one' $ip $checkHost
} elseif ($Address) { $Address = Get-Answer $Address '' '' $checkHost }

$askHelper = $isHelper -and -not (Test-Configured 'helper')
if ($askHelper) {
    # Over 127.0.0.1 the coordinator can't see our real address, so the helper
    # must announce it (advertise, below).
    if ($isCoordinator -and -not $Join) { $Join = '127.0.0.1:7690' }
    $Join = Get-Answer $Join 'Coordinator (HOST:PORT)' '' $checkJoin
    $Slots = Get-Answer $Slots 'Jobs to run at once' $env:NUMBER_OF_PROCESSORS $checkSlots
} elseif ($isHelper -and ($Join -or $Slots)) {
    Write-Host "note: $config already has [helper]; -Join and -Slots are ignored"
}

if (([int][bool]$Tls + [int][bool]$NewCerts + [int][bool]$NoTls) -gt 1) { throw 'use only one of -Tls, -NewCerts and -NoTls' }
$certs = 'path'
if ($NoTls) { $certs = 'none' }
elseif ($NewCerts) { $certs = 'new' }
elseif ($Tls) { $Tls = Get-Answer $Tls '' '' $checkTls }
elseif (Test-Path (Join-Path $tlsDir 'helper.key')) { $certs = 'keep' }
elseif ((Test-Configured 'helper') -or (Test-Configured 'coordinator')) { $certs = 'none' }   # set up with -NoTls before
elseif ($isCoordinator) {
    $Tls = Get-Answer '' "Certificates: 'new' to create them, or the path of existing ones" 'new' $checkTlsOrNew
    if ($Tls -eq 'new') { $certs = 'new' }
} else {
    $Tls = Get-Answer '' 'Path of helper-certs.tar from the coordinator (or a certificate directory)' '' $checkTls
}
$helperTar = Join-Path $OutDir 'helper-certs.tar'
if ($certs -eq 'new') {
    if (-not $isCoordinator) { throw '-NewCerts is for the coordinator; use its helper-certs.tar here' }
    if (Test-Path $caDir) { throw "$caDir exists already; leave out -NewCerts to keep the certificates" }
    if (Test-Path -LiteralPath $helperTar) { throw "$helperTar exists already" }
    if (-not (Test-Path $tar)) { throw 'this Windows has no tar.exe, which -NewCerts needs' }
}

# Join files need the CA key, which only -NewCerts leaves on this machine.
$canIssue = $isCoordinator -and ($certs -eq 'new' -or (Test-Path (Join-Path $caDir 'ca.key')))
if ($User) {
    if (-not $canIssue) { throw "-User needs the coordinator and its CA in $caDir" }
    $User = Get-Answer $User '' '' $checkUser
} elseif ($canIssue -and -not $NoUser -and -not $Yes) {
    $default = '-'
    if ($certs -eq 'new' -and -not (& $checkUser $env:USERNAME)) { $default = $env:USERNAME }
    $User = Get-Answer '' 'Create a join file for a developer: name (- for none)' $default $checkUser
}
if ($User -eq '-') { $User = '' }

$ports = @()
$roles = @{}
if ($isCoordinator) { $ports += 7690; $roles['Coordinator'] = $true }
if ($isHelper) { $ports += 7700; $roles['Helper'] = $true }
$openFirewall = Get-YesNo $Firewall $NoFirewall "Open TCP port(s) $($ports -join ', ') in Windows Firewall?" (-not $Yes)

# --- 2. Install ---
# Only administrators and SYSTEM may read $path (and $extra, if given).
function Protect-Path([string]$path, [string]$flags, [string[]]$extra = @()) {
    $grant = @("*S-1-5-32-544:${flags}F", "*S-1-5-18:${flags}F") + $extra
    & icacls.exe $path /inheritance:r /grant:r @grant /Q | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed for $path" }
}
# Join files hold private keys; the user who runs setup may read them.
function Protect-JoinFile([string]$path) {
    Protect-Path $path '' @("*$([Security.Principal.WindowsIdentity]::GetCurrent().User.Value):F")
}
function Invoke-Checked([string]$program, [string[]]$arguments) {
    & $program @arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$program $($arguments -join ' ') failed with exit code $LASTEXITCODE" }
}
# Adds "key = value" lines to a config section that has no listen line yet.
function Add-Settings([string]$section, [string[]]$settings) {
    if (Test-Configured $section) { return }
    $text = @(Get-Content $config)
    $have = Get-Section $section
    $new = @($settings | Where-Object { $key = ($_ -split '=')[0].Trim(); -not (@($have) -match "^\s*$key\s*=") })
    $at = -1
    for ($i = 0; $i -lt $text.Count; $i++) { if ($text[$i] -match "^\s*\[$section\]") { $at = $i; break } }
    if ($at -lt 0) { $text = $text + @('', "[$section]") + $new }
    elseif ($at + 1 -lt $text.Count) { $text = $text[0..$at] + $new + $text[($at + 1)..($text.Count - 1)] }
    else { $text = $text + $new }
    Set-Content -Path $config -Value $text -Encoding ascii
}

Write-Host ''
# Programs, protected data directory, config template and services.
& $installer @roles -InstallDir $InstallDir -OpenFirewall:$openFirewall -NoStart
$corefarm = Join-Path $InstallDir 'corefarm.exe'

if ($certs -eq 'new') {
    # Outside $data, which the services can read: they must not see the CA key.
    New-Item -ItemType Directory -Path $caDir | Out-Null
    Protect-Path $caDir '(OI)(CI)'
    Invoke-Checked $corefarm @('certs', 'init', $caDir)
    $Tls = $caDir
    New-Item -ItemType File -Path $helperTar | Out-Null
    Protect-JoinFile $helperTar
    Invoke-Checked $tar (@('-cf', $helperTar, '-C', $caDir) + $certFiles)
}
if ($certs -eq 'new' -or $certs -eq 'path') {
    New-Item -ItemType Directory -Force -Path $tlsDir | Out-Null
    if (Test-Path -LiteralPath $Tls -PathType Leaf) {
        Invoke-Checked $tar (@('-xf', $Tls, '-C', $tlsDir) + $certFiles)
    } else {
        foreach ($f in $certFiles + 'revoked.txt') {
            $from = Join-Path $Tls $f
            if (Test-Path -LiteralPath $from) { Copy-Item -Force -LiteralPath $from -Destination $tlsDir }
        }
    }
}
if ($User) {
    $userTar = Join-Path $OutDir "$User.tar"
    Invoke-Checked $corefarm @('certs', 'bundle', '--ca', $caDir, '--name', $User, '--coordinator', "${Address}:7690", '-o', $userTar)
    Protect-JoinFile $userTar
}

$tlsLine = @()
if ($certs -ne 'none') { $tlsLine = @("tls = '$tlsDir'") }
if ($isCoordinator) {
    Add-Settings 'coordinator' (@('listen = "0.0.0.0:7690"', 'ui = "127.0.0.1:7680"', "state = '$data\coordinator.json'") + $tlsLine)
}
if ($askHelper) {
    $settings = @('listen = "0.0.0.0:7700"', "slots = $Slots", "coordinator = `"$Join`"", "workdir = '$data\helper'")
    if ($Address) { $settings += "advertise = `"${Address}:7700`"" }
    Add-Settings 'helper' ($settings + $tlsLine)
}
Write-Host "Installed corefarm to $InstallDir"

# --- 3. Start, and check that it works ---
function Read-Log([string]$name, [long]$from) {
    $path = Join-Path $data "log\$name.log"
    if (-not (Test-Path $path)) { return '' }
    $stream = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        if ($from -le $stream.Length) { $stream.Position = $from }
        return (New-Object IO.StreamReader($stream)).ReadToEnd()
    } finally { $stream.Dispose() }
}
if ($NoStart) {
    Write-Host 'The services are not started; they start with Windows.'
} else {
    $services = @()
    if ($isCoordinator) { $services += 'corefarm-coordinator' }
    if ($isHelper) { $services += 'corefarm-helper' }
    $from = @{}
    foreach ($s in $services) {
        $log = Join-Path $data "log\$s.log"
        $from[$s] = [long]0
        if (Test-Path $log) { $from[$s] = (Get-Item $log).Length }
        Start-Service -Name $s
    }
    Start-Sleep -Seconds 2
    foreach ($s in $services) {
        if ((Get-Service -Name $s).Status -ne 'Running') {
            Write-Host (Read-Log $s $from[$s])
            throw "$s does not run, see the log above"
        }
        Write-Host "$s is running"
    }
    if ($isHelper) {
        $tries = 0
        while ((Read-Log 'corefarm-helper' $from['corefarm-helper']) -notmatch 'registered with coordinator') {
            if (++$tries -gt 15) {
                Write-Host (Read-Log 'corefarm-helper' $from['corefarm-helper'])
                throw "the helper can't reach its coordinator, see the log above; check [helper] in $config and the firewall"
            }
            Start-Sleep -Seconds 1
        }
        Write-Host 'The helper is registered with its coordinator'
    }
}

Write-Host ''
if (-not $openFirewall) { Write-Host "If there is a firewall, open TCP port(s) $($ports -join ', ')." }
if ($isCoordinator) { Write-Host 'Web UI, on this machine: http://127.0.0.1:7680/' }
if ($certs -eq 'new') {
    Write-Host "More helpers: copy $helperTar to the machine and run there:"
    Write-Host "  setup.cmd -NoCoordinator -Helper -Join ${Address}:7690 -Tls helper-certs.tar"
    Write-Host "  (Linux: ./setup.sh --no-coordinator --helper --join ${Address}:7690 --tls helper-certs.tar)"
    Write-Host "$caDir\ca.key signs new certificates: make a backup and keep it secret."
}
if ($User) {
    Write-Host "Developer machine: copy $userTar there, install corefarm and run:"
    Write-Host "  corefarm init --join $User.tar"
}
if ($certs -eq 'new' -or $User) { Write-Host 'The .tar files hold private keys: delete them when they are copied.' }
if ($Elevated) { Read-Host 'Press Enter to close' | Out-Null }
