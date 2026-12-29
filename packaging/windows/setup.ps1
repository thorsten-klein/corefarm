<#
.SYNOPSIS
Sets up corefarm services from the unpacked Windows archive.

.DESCRIPTION
Run setup.cmd in the unpacked archive. It asks for every value that is not
given as an option, creates the certificates, starts the services and checks
that they work. Run it again to upgrade: config and certificates are kept.

Programs go to -InstallDir, settings and logs to C:\ProgramData\corefarm. The
services are installed by install-service.ps1.

.PARAMETER Coordinator
Run the coordinator on this machine (-NoCoordinator: don't).

.PARAMETER Helper
Run a helper on this machine (-NoHelper: don't).

.PARAMETER InstallDir
Where to put the programs (default: C:\Program Files\corefarm).

.PARAMETER Address
Name or IP under which other machines reach this one (default: its main IP).

.PARAMETER Join
Join code from the coordinator: gives its address and the certificates. Or just
HOST:PORT, with -Tls or -NoTls.

.PARAMETER PasswordFile
File with the password (first line). Coordinator: login of the web UI, as user
admin; the UI is then open to the network. Without a password, only this
machine can open it. Helper with -Join HOST:PORT: gets the certificates with it.

.PARAMETER Slots
Jobs the helper runs at once (default: number of CPUs).

.PARAMETER Tls
Use existing certificates: a directory with ca.pem, helper.pem and helper.key.

.PARAMETER NewCerts
Create new certificates (default with -Coordinator).

.PARAMETER NoTls
No certificates: anyone on the network can run jobs here.

.PARAMETER User
Create a join code for a developer machine (-NoUser: don't).

.PARAMETER Firewall
Open the ports in Windows Firewall (-NoFirewall: don't).

.PARAMETER NoStart
Install only, don't start the services.

.PARAMETER Yes
Don't ask, use the defaults.

.PARAMETER Upgrade
Replace the programs of the installation in -InstallDir. Services, settings and
certificates are kept. Used by: corefarm upgrade FILE

.PARAMETER Uninstall
Stop and remove the services. Files are kept.
#>
[CmdletBinding()]
param(
    [switch]$Coordinator, [switch]$NoCoordinator,
    [switch]$Helper, [switch]$NoHelper,
    [string]$InstallDir,
    [string]$Address,
    [string]$Join,
    [string]$PasswordFile,
    [string]$Slots,
    [string]$Tls, [switch]$NewCerts, [switch]$NoTls,
    [string]$User, [switch]$NoUser,
    [switch]$Firewall, [switch]$NoFirewall,
    [switch]$NoStart,
    [switch]$Yes,
    [switch]$Uninstall,
    [switch]$Upgrade,
    [switch]$Elevated   # set when the script restarts itself as administrator
)

$ErrorActionPreference = 'Stop'

function Stop-Setup([string]$message) {
    Write-Host "setup: $message" -ForegroundColor Red
    if ($Elevated) { Read-Host 'Press Enter to close' | Out-Null }
    exit 1
}
trap { Stop-Setup $_.Exception.Message }

if ($PasswordFile) { $PasswordFile = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($PasswordFile) }
if ($Tls) { $Tls = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Tls) }

if (-not $InstallDir -and $Upgrade) { $InstallDir = Join-Path $env:ProgramFiles 'corefarm' }
# An initiator can be installed for one user only.
$ownDir = $Upgrade -and $InstallDir -like "$env:LOCALAPPDATA\*"
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $ownDir -and -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'corefarm setup needs administrator rights, it continues in a new window'
    $PSBoundParameters['Elevated'] = [switch]$true
    if ($Tls) { $PSBoundParameters['Tls'] = $Tls }
    if ($PasswordFile) { $PSBoundParameters['PasswordFile'] = $PasswordFile }
    $line = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    foreach ($p in $PSBoundParameters.GetEnumerator()) {
        if ($p.Value -is [switch]) { if ($p.Value) { $line += " -$($p.Key)" } }
        elseif ("$($p.Value)" -match '"') { Stop-Setup "-$($p.Key) must not contain quotes" }
        else { $line += " -$($p.Key) `"$("$($p.Value)".TrimEnd('\'))`"" }
    }
    $process = Start-Process powershell.exe -Verb RunAs -ArgumentList $line -Wait -PassThru
    exit $process.ExitCode
}

# The archive for all systems has one package for each.
$source = $PSScriptRoot
$packages = Join-Path $PSScriptRoot 'packages'
$target = 'x86_64-pc-windows-msvc.zip'
$version = ''
$versionFile = Join-Path $PSScriptRoot 'VERSION'
if (Test-Path $versionFile) { $version = "$(Get-Content $versionFile -TotalCount 1)".Trim() }
if (Test-Path $packages) {
    $ProgressPreference = 'SilentlyContinue'
    $unpacked = Join-Path $env:TEMP 'corefarm-setup'
    if (Test-Path $unpacked) { Remove-Item -Recurse -Force $unpacked }
    $package = Get-ChildItem (Join-Path $packages "corefarm-*$target") | Select-Object -Last 1
    if (-not $package) { throw 'there is no package for Windows' }
    Expand-Archive -Path $package.FullName -DestinationPath $unpacked
    $source = Join-Path $unpacked $package.BaseName
}
function Get-Version([string]$dir) {
    $file = Join-Path $dir 'VERSION'
    if (Test-Path $file) { return "$(Get-Content $file -TotalCount 1)".Trim() }
    return "$(& (Join-Path $dir 'corefarm.exe') --version)".Split(' ')[-1]
}
if (-not $version) { $version = Get-Version $source }
if ($Upgrade) {
    if (-not (Test-Path (Join-Path $InstallDir 'corefarm.exe'))) { throw "there is no corefarm in $InstallDir" }
    $Yes = [switch]$true
    $NoUser = [switch]$true
    $oldVersion = Get-Version $InstallDir
    $installed = @(Get-CimInstance Win32_Service -Filter "Name LIKE 'corefarm-%'" | Where-Object { $_.PathName -like "*$InstallDir\*" })
    if (-not $installed) {
        # Only programs. A running one can't be overwritten, but renamed.
        foreach ($exe in Get-ChildItem (Join-Path $source '*.exe')) {
            $to = Join-Path $InstallDir $exe.Name
            if (-not (Test-Path $to)) { continue }
            Move-Item -Path $to -Destination "$to.$([Guid]::NewGuid().ToString('N')).old"
            Copy-Item -Path $exe.FullName -Destination $to
        }
        Get-ChildItem (Join-Path $InstallDir '*.exe.*.old') | Remove-Item -Force -ErrorAction SilentlyContinue
        Set-Content -Path (Join-Path $InstallDir 'VERSION') -Value $version -Encoding ascii
        Write-Host "Upgraded corefarm in ${InstallDir}: $oldVersion -> $version"
        exit 0
    }
}
$installer = Join-Path $source 'install-service.ps1'
if (-not $InstallDir -and $Uninstall) { $InstallDir = Join-Path $env:ProgramFiles 'corefarm' }
if ($Uninstall) {
    & $installer -Helper -Coordinator -Uninstall -InstallDir $InstallDir
    Get-NetFirewallRule -Name 'corefarm-coordinator-ui' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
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
$checkJoin = { param($v)
    if ($v -match '/' -and $v -notmatch '/[0-9a-f]{32}-[0-9a-f]{32}$') { 'the join code is not complete' }
    elseif ($v -notmatch '^[A-Za-z0-9._-]+:[0-9]+(/.*)?$') { 'must be a join code, or HOST:PORT like buildbox1:7690' } }
$checkSlots = { param($v) if ($v -notmatch '^[1-9][0-9]{0,4}$') { 'must be a number above 0' } }
$checkYesNo = { param($v) if ($v -notmatch '^(yes|no|y|n)$') { 'please answer yes or no' } }
$checkUser = { param($v)
    if ($v -ne '-' -and $v -notmatch '^[A-Za-z0-9_][A-Za-z0-9._-]*$') { 'only letters, digits and . _ - are allowed' } }
$certFiles = @('ca.pem', 'helper.pem', 'helper.key')
$checkTls = { param($v)
    if (-not $v) { 'a directory is needed'; return }
    foreach ($f in $certFiles) { if (-not (Test-Path -LiteralPath (Join-Path $v $f))) { "$v\$f is missing"; return } } }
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
# Asks for a password, which is not shown while typing.
function Read-Hidden([string]$question) {
    if ([Console]::IsInputRedirected) { return "$(Read-Host $question)" }
    return (New-Object Net.NetworkCredential('', (Read-Host $question -AsSecureString))).Password
}
# Passes $text to a program on stdin.
function Invoke-WithInput([string]$text, [string]$program, [string[]]$arguments) {
    $OutputEncoding = New-Object Text.UTF8Encoding $false
    $ErrorActionPreference = 'Continue'   # messages on stderr are no errors
    $text | & $program @arguments 2>&1 | ForEach-Object { "$_" }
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

# The uncommented lines of a config section. Use it as @(Get-Section ...).
function Get-Section([string]$name) {
    if (-not (Test-Path $config)) { return $null }
    $found = $false
    $lines = @()
    foreach ($line in Get-Content $config) {
        if ($line -match '^\s*\[+([^\]]+)\]') { $in = $Matches[1].Trim() -eq $name; if ($in) { $found = $true }; continue }
        if ($in -and $line -match '^\s*[A-Za-z_]+\s*=') { $lines += $line }
    }
    if ($found) { return $lines }
    return $null
}
function Test-Configured([string]$name) {
    return [bool](@(Get-Section $name) -match '^\s*listen\s*=')
}
# A string from [coordinator] in the config, or ''.
function Get-CoordinatorSetting([string]$key) {
    foreach ($line in @(Get-Section 'coordinator')) {
        if ($line -match "^\s*$key\s*=\s*[`"']([^`"']*)[`"']") { return $Matches[1] }
    }
    return ''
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

$password = ''
$usersFile = ''
if ($PasswordFile) {
    $password = "$(Get-Content -LiteralPath $PasswordFile -TotalCount 1 -Encoding UTF8)"
    if (-not $password) { throw "$PasswordFile is empty" }
}
if ($isCoordinator) {
    $ip = (Get-CoordinatorSetting 'advertise') -replace ':\d+$'   # keep the name that was chosen before
    $route = $null
    if (-not $ip) { $route = Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue |
        Sort-Object { $_.RouteMetric + $_.InterfaceMetric } | Select-Object -First 1 }
    if ($route) {
        $ip = Get-NetIPAddress -InterfaceIndex $route.InterfaceIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Select-Object -First 1 -ExpandProperty IPAddress
    }
    $Address = Get-Answer $Address 'Name or IP under which other machines reach this one' $ip $checkHost
    $usersFile = Get-CoordinatorSetting 'users'
    if (-not $password -and -not $usersFile -and -not $Yes) {
        Write-Host 'The web UI can have a password. Then the whole network can open it, and helpers can join with it.'
        for ($i = 0; $i -lt 10; $i++) {
            $password = Read-Hidden 'Web UI password (empty: none, only this machine can open the web UI)'
            if (-not $password) { break }
            if ($password.Length -lt 8) { Write-Warning 'must have at least 8 characters' }
            elseif ((Read-Hidden 'Password again') -cne $password) { Write-Warning 'not the same' }
            else { break }
            $password = ''
        }
    }
    if ($password -and $password.Length -lt 8) { throw 'the password must have at least 8 characters' }
} elseif ($Address) { $Address = Get-Answer $Address '' '' $checkHost }

$askHelper = $isHelper -and -not (Test-Configured 'helper')
if ($askHelper) {
    # Over 127.0.0.1 the coordinator can't see our real address, so the helper
    # must announce it (advertise, below).
    if ($isCoordinator -and -not $Join) { $Join = '127.0.0.1:7690' }
    $Join = Get-Answer $Join 'Join code from the coordinator (or its HOST:PORT)' '' $checkJoin
    $Slots = Get-Answer $Slots 'Jobs to run at once' $env:NUMBER_OF_PROCESSORS $checkSlots
} elseif ($isHelper -and ($Join -or $Slots)) {
    if ($Join) { $Join = Get-Answer $Join '' '' $checkJoin }
    Write-Host "note: $config already has [helper]; its coordinator and slots are kept"
}
$code = ''
if ($Join -match '/') {
    if ($isCoordinator) { throw 'a join code is for helpers of another coordinator' }
    if ($Tls -or $NewCerts -or $NoTls) { throw 'a join code brings the certificates; leave out -Tls, -NewCerts and -NoTls' }
    $code = $Join
    $Join = $Join.Split('/')[0]
}

if (([int][bool]$Tls + [int][bool]$NewCerts + [int][bool]$NoTls) -gt 1) { throw 'use only one of -Tls, -NewCerts and -NoTls' }
$certs = 'path'
if ($code) { $certs = 'code' }
elseif ($NoTls) { $certs = 'none' }
elseif ($NewCerts) { $certs = 'new' }
elseif ($Tls) { $Tls = Get-Answer $Tls '' '' $checkTls }
elseif ($password -and $Join -and -not $isCoordinator) { $certs = 'password' }
elseif (Test-Path (Join-Path $tlsDir 'helper.key')) { $certs = 'keep' }
elseif ((Test-Configured 'helper') -or (Test-Configured 'coordinator')) { $certs = 'none' }   # set up with -NoTls before
elseif ($isCoordinator) {
    $Tls = Get-Answer '' "Certificates: 'new' to create them, or the directory of existing ones" 'new' $checkTlsOrNew
    if ($Tls -eq 'new') { $certs = 'new' }
} else {
    if (-not $Yes) { $password = Read-Hidden 'Web UI password of the coordinator (empty: use existing certificates)' }
    if ($password) { $certs = 'password' }
    else { $Tls = Get-Answer '' 'Directory with ca.pem, helper.pem and helper.key' '' $checkTls }
}
if ($certs -eq 'new') {
    if (-not $isCoordinator) { throw '-NewCerts is for the coordinator; use a join code here' }
    if (Test-Path $caDir) { throw "$caDir exists already; leave out -NewCerts to keep the certificates" }
}

# Join codes need the CA, which only -NewCerts leaves on this machine.
$canIssue = $isCoordinator -and ($certs -eq 'new' -or (Test-Path (Join-Path $caDir 'ca.key')))
if ($User) {
    if (-not $canIssue) { throw "-User needs the coordinator and its CA in $caDir" }
    $User = Get-Answer $User '' '' $checkUser
} elseif ($canIssue -and -not $NoUser -and -not $Yes) {
    $default = '-'
    if ($certs -eq 'new' -and -not (& $checkUser $env:USERNAME)) { $default = $env:USERNAME }
    $User = Get-Answer '' 'Create a join code for a developer: name (- for none)' $default $checkUser
}
if ($User -eq '-') { $User = '' }

$ports = @()
$roles = @{}
if ($isCoordinator) { $ports += 7690; $roles['Coordinator'] = $true }
if ($isHelper) { $ports += 7700; $roles['Helper'] = $true }
$ui = Get-CoordinatorSetting 'ui'
if ($isCoordinator -and ($password -or $usersFile)) {
    # A login makes it safe to open the UI; an address of your own is kept.
    if ($password -and (-not $ui -or $ui -eq '127.0.0.1:7680')) { $ui = '0.0.0.0:7680' }
    if ($ui -eq '0.0.0.0:7680') { $ports += 7680 }
}
$openFirewall = Get-YesNo $Firewall $NoFirewall "Open TCP port(s) $($ports -join ', ') in Windows Firewall?" (-not $Yes)

# --- 2. Install ---
# Only administrators and SYSTEM may read this directory.
function Protect-Directory([string]$path) {
    & icacls.exe $path /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' /Q | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed for $path" }
}
function Invoke-Checked([string]$program, [string[]]$arguments) {
    & $program @arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$program $($arguments -join ' ') failed with exit code $LASTEXITCODE" }
}
# Adds "key = value" lines to a config section that has no listen line yet.
function Add-Settings([string]$section, [string[]]$settings) {
    if (Test-Configured $section) { return }
    $text = @(Get-Content $config)
    $have = @(Get-Section $section)
    $new = @($settings | Where-Object { $key = ($_ -split '=')[0].Trim(); -not ($have -match "^\s*$key\s*=") })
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
Set-Content -Path (Join-Path $InstallDir 'VERSION') -Value $version -Encoding ascii

if ($certs -eq 'new') {
    # Outside $data, which the services can read: they must not see the CA key.
    New-Item -ItemType Directory -Path $caDir | Out-Null
    Protect-Directory $caDir
    Invoke-Checked $corefarm @('certs', 'init', $caDir)
    $Tls = $caDir
}
$joined = Join-Path $data 'tls.new'
$joining = $certs -eq 'code' -or $certs -eq 'password'
if ($joining) {
    if (Test-Path $joined) { Remove-Item -Recurse -Force $joined }
    if ($code) { & $corefarm certs join $code --role helper --out $joined | Out-Null }
    else { Invoke-WithInput $password $corefarm @('certs', 'join', $Join, '--password-file', '-', '--out', $joined) | Write-Host }
    if ($LASTEXITCODE -ne 0) { throw "can't join with this $certs" }
    $Tls = $joined
}
if (@('new', 'path', 'code', 'password') -contains $certs) {
    New-Item -ItemType Directory -Force -Path $tlsDir | Out-Null
    foreach ($f in $certFiles + 'revoked.txt') {
        $from = Join-Path $Tls $f
        if (Test-Path -LiteralPath $from) { Copy-Item -Force -LiteralPath $from -Destination $tlsDir }
    }
}
if ($joining) { Remove-Item -Recurse -Force $joined }

# What `corefarm certs invite` needs to know, now and later.
if ($isCoordinator -and (Test-Path $caDir)) {
    $invite = @("coordinator = `"${Address}:7690`"", "join_dir = '$(Join-Path $data 'join')'")
    if ($ui -eq '0.0.0.0:7680') { $invite += "web = `"http://${Address}:7680`"" }
    Set-Content -Path (Join-Path $caDir 'invite.toml') -Encoding ascii -Value $invite
}
# For the join codes of the web UI: one certificate for all initiators added there.
# The service can hand it out, but can't make others: only administrators read the CA key.
$bundle = Join-Path $tlsDir 'initiator'
$bundleConfig = Join-Path $bundle 'config.toml'
if ($isCoordinator -and (Test-Path (Join-Path $caDir 'ca.key')) -and
    -not ((Test-Path $bundleConfig) -and (Select-String -Quiet -SimpleMatch "`"${Address}:7690`"" $bundleConfig))) {
    if (Test-Path $bundle) { Remove-Item -Recurse -Force $bundle }
    Invoke-Checked $corefarm @('certs', 'bundle', '--ca', $caDir, '--name', 'web-ui', '--coordinator', "${Address}:7690", '-o', $bundle)
}
# Returns a join code.
function New-JoinCode([string[]]$for) {
    $new = & $corefarm certs invite --ca $caDir @for
    if ($LASTEXITCODE -ne 0) { throw "can't create a join code" }
    return "$new".Trim()
}
$helperCode = ''
$userCode = ''
if ($certs -eq 'new') { $helperCode = New-JoinCode @('--helper-machine') }
if ($User) { $userCode = New-JoinCode @('--name', $User) }

$docs = Join-Path $PSScriptRoot 'docs'
if ($isCoordinator -and (Test-Path $docs)) {
    # Served by the web UI.
    $served = Join-Path $InstallDir 'docs'
    if (Test-Path $served) { Remove-Item -Recurse -Force $served }
    Copy-Item -Recurse -Path $docs -Destination $served
}

# Packages for the "Add a machine" dialog of the web UI: all, or this one again.
if ($isCoordinator) {
    $downloads = Join-Path $data 'downloads'
    New-Item -ItemType Directory -Force -Path $downloads | Out-Null
    $before = @(Get-ChildItem (Join-Path $downloads 'corefarm-*'))
    if (Test-Path $packages) {
        $before | Remove-Item -Force
        Copy-Item -Force -Path (Join-Path $packages 'corefarm-*') -Destination $downloads
    } else {
        $before | Where-Object { $_.Name -like "*$target" } | Remove-Item -Force
        $package = "corefarm-$version-$($target -replace '\.zip$')"
        $pack = Join-Path $data 'downloads.new'
        if (Test-Path $pack) { Remove-Item -Recurse -Force $pack }
        New-Item -ItemType Directory -Force -Path (Join-Path $pack $package) | Out-Null
        foreach ($f in 'corefarm.exe', 'corefarmd.exe', 'corefarm-helper.exe', 'corefarm-coordinator.exe',
            'setup.cmd', 'setup.ps1', 'install-service.ps1', 'README.md', 'VERSION') {
            $from = Join-Path $source $f
            if (Test-Path -LiteralPath $from) { Copy-Item -LiteralPath $from -Destination (Join-Path $pack $package) }
        }
        $ProgressPreference = 'SilentlyContinue'
        Compress-Archive -Path (Join-Path $pack $package) -DestinationPath (Join-Path $downloads "$package.zip") -Force
        Remove-Item -Recurse -Force $pack
    }
}

$tlsLine = @()
if ($certs -ne 'none') { $tlsLine = @("tls = '$tlsDir'") }
if ($isCoordinator) {
    $settings = @('listen = "0.0.0.0:7690"', 'ui = "127.0.0.1:7680"', "state = '$data\coordinator.json'")
    if ($Address) { $settings += "advertise = `"${Address}:7690`"" }
    Add-Settings 'coordinator' ($settings + $tlsLine)
}
if ($isCoordinator -and $password) {
    # In the data directory, so that the web UI can change the password.
    if (-not $usersFile) { $usersFile = Join-Path $data 'users.toml' }
    $message = Invoke-WithInput $password (Join-Path $InstallDir 'corefarm-coordinator.exe') @('set-password', $usersFile, 'admin')
    if ($LASTEXITCODE -ne 0) { throw "can't set the password: $message" }
    $inside = $false
    $text = foreach ($line in Get-Content $config) {
        if ($line -match '^\s*\[') { $inside = $line -match '^\s*\[coordinator\]' }
        if ($inside -and $line -match '^\s*(ui|users)\s*=') { continue }
        $line
        if ($inside -and $line -match '^\s*\[') { "ui = `"$ui`""; "users = '$usersFile'" }
    }
    Set-Content -Path $config -Value $text -Encoding ascii
}
if ($openFirewall -and $ports -contains 7680 -and -not (Get-NetFirewallRule -Name 'corefarm-coordinator-ui' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name 'corefarm-coordinator-ui' -DisplayName 'corefarm-coordinator-ui' -Direction Inbound `
        -Protocol TCP -LocalPort 7680 -Action Allow | Out-Null
}
if ($askHelper) {
    $settings = @('listen = "0.0.0.0:7700"', "slots = $Slots", "coordinator = `"$Join`"", "workdir = '$data\helper'")
    if ($Address) { $settings += "advertise = `"${Address}:7700`"" }
    Add-Settings 'helper' ($settings + $tlsLine)
}
if ($Upgrade) { Write-Host "Upgraded corefarm in ${InstallDir}: $oldVersion -> $version" }
else { Write-Host "Installed corefarm $version to $InstallDir" }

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
        # It first looks at all compilers. That can take a while on a slow disk.
        $steps = @(
            @{ Text = 'listening on'; Seconds = 90; Problem = 'the helper did not start in time' },
            @{ Text = 'registered with coordinator'; Seconds = 15
               Problem = "the helper can't reach its coordinator, see the log above; check [helper] in $config and the firewall" }
        )
        foreach ($step in $steps) {
            $tries = 0
            while ((Read-Log 'corefarm-helper' $from['corefarm-helper']) -notmatch $step.Text) {
                $stopped = (Get-Service -Name 'corefarm-helper').Status -ne 'Running'
                if ($stopped -or ++$tries -gt $step.Seconds) {
                    Write-Host (Read-Log 'corefarm-helper' $from['corefarm-helper'])
                    if ($stopped) { throw 'corefarm-helper stopped, see the log above' }
                    throw $step.Problem
                }
                Start-Sleep -Seconds 1
            }
        }
        Write-Host 'The helper is registered with its coordinator'
    }
}

if ($Upgrade) { exit 0 }
Write-Host ''
if (-not $openFirewall) { Write-Host "If there is a firewall, open TCP port(s) $($ports -join ', ')." }
if ($isCoordinator -and $ui -eq '0.0.0.0:7680') {
    Write-Host "Web UI: http://${Address}:7680/"
    if ($password) { Write-Host 'Its user is: admin' }
    Write-Host "It is not encrypted. In a network you don't trust, put an HTTPS proxy in front of it."
} elseif ($isCoordinator) { Write-Host 'Web UI, on this machine: http://127.0.0.1:7680/' }
if ($helperCode) {
    Write-Host "`nMore helpers: run setup there and paste this join code (valid for 24 hours):"
    Write-Host "  $helperCode"
}
if ($userCode) {
    Write-Host "`nMachine of ${User}, as helper and initiator (once, within 24 hours):"
    if ($ui -eq '0.0.0.0:7680') { Write-Host "  irm http://${Address}:7680/install.ps1 | iex; corefarm-join $userCode" }
    else { Write-Host "  run setup there and paste $userCode, then: corefarm init --join $userCode" }
}
if ($canIssue) {
    Write-Host "`nNew codes, as administrator: corefarm certs invite --helper-machine   (or --name DEVELOPER)"
    Write-Host 'Codes are secret, like passwords.'
}
if ($certs -eq 'new') { Write-Host "$caDir\ca.key signs new certificates: make a backup and keep it secret." }
if ($Elevated) { Read-Host 'Press Enter to close' | Out-Null }
