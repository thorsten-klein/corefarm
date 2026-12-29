# Adds this machine to the corefarm farm of @BASE@.
#
#   irm @BASE@/install.ps1 | iex; corefarm-join CODE [OPTION...]
#
# The machine becomes a helper, which runs build jobs, and an initiator, which
# sends its builds to the farm. Switch them on and off in the web UI. To install
# only one of them: corefarm-join helper CODE, or corefarm-join initiator CODE.
# OPTIONs go to setup.cmd, or to `corefarm init` for only an initiator.
# CODE is a join code. In a farm without TLS it is the address of the coordinator.
function Install-CorefarmInitiator([string]$Unpacked) {
    # The programs of a helper on this machine are used, too.
    $programs = Join-Path $env:ProgramFiles 'corefarm'
    if (-not (Test-Path (Join-Path $programs 'corefarmd.exe'))) {
        $programs = Join-Path $env:LOCALAPPDATA 'Programs\corefarm'
        New-Item -ItemType Directory -Force $programs | Out-Null
        foreach ($f in 'corefarm.exe', 'corefarmd.exe') { Copy-Item (Join-Path $Unpacked $f) $programs -Force }
    }
    $path = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ("$path;$env:Path".Split(';') -notcontains $programs) {
        [Environment]::SetEnvironmentVariable('Path', "$path;$programs".Trim(';'), 'User')
        $env:Path += ";$programs"
    }
    return Join-Path $programs 'corefarm.exe'
}

function corefarm-join {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = 'Tls12'
    $role = 'both'
    $code, $options = $args
    if ($code -in 'helper', 'initiator') { $role = $code; $code, $options = $options }
    $options = @($options | Where-Object { $_ })
    if (-not $code) { throw 'the join code is missing' }
    if ($code -ceq 'CODE') { throw 'replace CODE with your join code' }
    $archive, $sha256 = '@WINDOWS@'.Split(' ')
    if (-not $archive) { throw 'the coordinator has no package for Windows' }

    $dir = Join-Path ([IO.Path]::GetTempPath()) "corefarm-$([Guid]::NewGuid())"
    New-Item -ItemType Directory $dir | Out-Null
    try {
        $zip = Join-Path $dir $archive
        Invoke-WebRequest "@BASE@/download/$archive" -OutFile $zip -UseBasicParsing
        if ((Get-FileHash $zip).Hash -ne $sha256) { throw "wrong checksum of $archive" }
        Expand-Archive $zip $dir
        $unpacked = Join-Path $dir ($archive -replace '\.zip$')
        if ($role -ne 'initiator') {
            & (Join-Path $unpacked 'setup.cmd') -Yes -NoCoordinator -Helper -Join $code @options
            if ($LASTEXITCODE) { throw 'the setup failed, see above' }
            if ($role -eq 'helper') { return }
        }
        $corefarm = Install-CorefarmInitiator $unpacked
        $from = '--coordinator'
        if ($code.Contains('/')) { $from = '--join' }
        if ($role -eq 'both') { $options = @('--keep') }
        & $corefarm init --yes $from $code @options
        if ($LASTEXITCODE) { throw 'corefarm init failed, see above' }
    } finally { Remove-Item -Recurse -Force $dir }
}
