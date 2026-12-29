# Adds this machine to the corefarm farm of @BASE@.
#
#   irm @BASE@/install.ps1 | iex; corefarm-join CODE [OPTION...]
#
# The machine becomes a helper, which runs build jobs, and an initiator, which
# sends its builds to the farm. Switch them on and off in the web UI.
# OPTIONs go to setup.cmd, for example -Slots 8.
# CODE is a join code. In a farm without TLS it is the address of the coordinator.
function corefarm-join {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = 'Tls12'
    $code, $options = $args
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
        $from = '--join'
        if (-not $code.Contains('/')) { $from = '--coordinator'; $options += '-NoTls' }
        & (Join-Path $unpacked 'setup.cmd') -Yes -NoCoordinator -Helper -Join $code @options
        if ($LASTEXITCODE) { throw 'the setup failed, see above' }
        # The setup runs as administrator. This part is for your own user.
        & (Join-Path $env:ProgramFiles 'corefarm\corefarm.exe') init --yes --keep $from $code
        if ($LASTEXITCODE) { throw 'corefarm init failed, see above' }
    } finally { Remove-Item -Recurse -Force $dir }
}
