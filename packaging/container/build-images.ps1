# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Builds the two images of Alyvix Server from the values of images.env, with no compiler: the
# server comes out of its .deb package, the runtime is a wheel. The same as build-images.sh, for
# Windows with Docker Desktop and Linux containers.
#
#   powershell -ExecutionPolicy Bypass -File .\build-images.ps1
#
# The package is opened in a container of the base image, so Windows needs no dpkg. images.env
# is read as KEY=VALUE lines and never run as code; every value is checked before it is used.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$here = $PSScriptRoot
$envFile = Join-Path $here 'images.env'
$keys = 'SERVER_PACKAGE', 'SERVER_PACKAGE_SHA256', 'RUNTIME_WHEEL', 'SERVER_IMAGE', 'RUNNER_IMAGE', 'BROWSERS',
    'EXTRA_PYTHON_PACKAGES', 'HOST_FILES_DIR', 'MAPPING_FILE', 'JWT_PUBLIC_KEY_FILE', 'RUNNER_MEMORY', 'RUNNER_TENANT', 'RUNNER_NAME',
    'RUNNER_LOCATION', 'RUNNER_SLOTS'
# Where an administrator finds the checksum of the server package.
$sha256Help = 'Take it from the file SHA256SUMS published next to the package, or compute it on a copy you trust with: Get-FileHash -Algorithm SHA256 FILE (Windows) or sha256sum FILE (Linux).'

function Stop-Build([string] $message) {
    [Console]::Error.WriteLine("Error: $message")
    exit 1
}

# --- images.env --------------------------------------------------------------------------------

if (-not (Test-Path -LiteralPath $envFile -PathType Leaf)) {
    Stop-Build "$envFile is missing. Take it again from packaging/container of the repository alyvix/alyvix-server."
}
$values = @{}
$number = 0
foreach ($line in Get-Content -LiteralPath $envFile) {
    $number++
    if ($line -match '^\s*(#|$)') { continue }
    if ($line -notmatch '^([A-Z][A-Z0-9_]*)=(.*)$') { Stop-Build "$envFile, line ${number}: write KEY=VALUE, with no spaces around `"=`"." }
    $key = $Matches[1]
    if ($keys -notcontains $key) { Stop-Build "$envFile, line ${number}: $key is not a key of images.env. The keys are: $($keys -join ' ')." }
    $values[$key] = $Matches[2].TrimEnd()
}
foreach ($key in $keys) {
    if (-not $values.ContainsKey($key)) { Stop-Build "$envFile has no line for $key. Take that line again from the images.env of the repository." }
}

# Letters, digits, . _ / \ : + - * ? and spaces: a file of this machine, maybe with "*" or "?".
$globPattern = '^[A-Za-z0-9._/\\:+*? -]+$'
$urlPattern = '^https://[A-Za-z0-9._~:/?#@!$&()*+,;=%-]+$'
$imagePattern = '^[A-Za-z0-9][A-Za-z0-9._/:-]{0,254}$'
$pythonPackagePattern = '^[A-Za-z0-9][][A-Za-z0-9._,<>=!~+-]*$'

$serverPackage = $values['SERVER_PACKAGE']
$isUrl = $serverPackage.StartsWith('https://')
if ($isUrl -and $serverPackage -cnotmatch $urlPattern) {
    Stop-Build "SERVER_PACKAGE in $envFile is not a valid address. Write the https:// address of the .deb, or a file name."
}
if (-not $isUrl -and $serverPackage -cnotmatch $globPattern) {
    Stop-Build "SERVER_PACKAGE in $envFile must name the .deb of the server, with letters, digits, spaces and . _ / \ : + - * ? only."
}
$serverPackageSha256 = $values['SERVER_PACKAGE_SHA256'].ToLowerInvariant()
if ($serverPackageSha256 -cnotmatch '^([0-9a-f]{64})?$') {
    Stop-Build "SERVER_PACKAGE_SHA256 in $envFile must be empty or the SHA-256 checksum of the server package: 64 hexadecimal digits. $sha256Help"
}
if ($isUrl -and $serverPackageSha256 -ceq '') {
    Stop-Build "SERVER_PACKAGE in $envFile is an https:// address, so SERVER_PACKAGE_SHA256 must hold the SHA-256 checksum of that package. $sha256Help"
}
if ($values['RUNTIME_WHEEL'] -cnotmatch $globPattern) {
    Stop-Build "RUNTIME_WHEEL in $envFile must name the wheel of the runtime, with letters, digits, spaces and . _ / \ : + - * ? only."
}
foreach ($key in 'SERVER_IMAGE', 'RUNNER_IMAGE') {
    if ($values[$key] -cnotmatch $imagePattern) {
        Stop-Build "$key in $envFile is not an image name. Write a name such as alyvix-server:latest or registry.example.com/alyvix-server:2.9.1."
    }
}
if ($values['SERVER_IMAGE'] -ceq $values['RUNNER_IMAGE']) {
    Stop-Build "SERVER_IMAGE and RUNNER_IMAGE in $envFile are the same name. Give each image its own name."
}
$browsers = @($values['BROWSERS'] -split '\s+' | Where-Object { $_ })
if ($browsers -cnotcontains 'chromium') {
    Stop-Build "BROWSERS in $envFile must hold chromium: the runner checks its browser with it when it starts."
}
foreach ($word in $browsers) {
    if (@('chromium', 'firefox', 'webkit') -cnotcontains $word) {
        Stop-Build "BROWSERS in $envFile holds `"$word`". Write some of: chromium firefox webkit."
    }
}
foreach ($word in @($values['EXTRA_PYTHON_PACKAGES'] -split '\s+' | Where-Object { $_ })) {
    if ($word -cnotmatch $pythonPackagePattern) {
        Stop-Build "EXTRA_PYTHON_PACKAGES in $envFile holds `"$word`". Write packages as pip does, for example requests==2.32.3, separated by spaces."
    }
}

# The one file that a value of images.env names; a relative path is taken from this folder.
function Get-OneFile([string] $pattern, [string] $key, [string] $help) {
    $path = if ([IO.Path]::IsPathRooted($pattern)) { $pattern } else { Join-Path $here $pattern }
    $found = @(Get-ChildItem -Path $path -File -ErrorAction SilentlyContinue)
    if ($found.Count -eq 0) { Stop-Build "No file matches $pattern, $key in images.env. $help" }
    if ($found.Count -gt 1) {
        Stop-Build "More than one file matches $pattern, $key in images.env: $(($found | ForEach-Object FullName) -join ', '). Keep one, or write its whole name in images.env."
    }
    $found[0].FullName
}

# --- Docker ------------------------------------------------------------------------------------

if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
    Stop-Build 'Docker is not installed. Install Docker Desktop (https://docs.docker.com/desktop/) and run this script again.'
}
# Native programs write to stderr freely: only their exit code counts.
$ErrorActionPreference = 'Continue'
docker info --format '{{.OSType}}' *> $null
$dockerAnswers = $LASTEXITCODE -eq 0
$ErrorActionPreference = 'Stop'
if (-not $dockerAnswers) { Stop-Build 'Docker does not answer. Start Docker Desktop and run this script again.' }

# The wheel is looked for first: nothing is built when it is missing.
$wheel = Get-OneFile $values['RUNTIME_WHEEL'] 'RUNTIME_WHEEL' 'Download the artifact wheel-linux-x64 of the workflow "Wheels" of the repository alyvix/alyvix and put the .whl next to images.env.'
if ((Split-Path -Leaf $wheel) -notlike 'alyvix_alpha-*.whl') {
    Stop-Build "$wheel is not a wheel of the runtime: its name must start with alyvix_alpha- and end with .whl. Keep the name the wheel was built with."
}

$work = Join-Path ([IO.Path]::GetTempPath()) ('alyvix-images-' + [Guid]::NewGuid().ToString('N'))
$context = Join-Path $work 'context'
New-Item -ItemType Directory -Path (Join-Path $context 'wheels'), (Join-Path $context 'certs') | Out-Null
try {
    # --- The server, out of its package ------------------------------------------------------------

    $package = Join-Path $work 'alyvix-server.deb'
    if ($isUrl) {
        Write-Host "== downloading the server package from $serverPackage"
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        try {
            Invoke-WebRequest -Uri $serverPackage -OutFile $package -UseBasicParsing
        } catch {
            Stop-Build "The server package could not be downloaded from $serverPackage. Check SERVER_PACKAGE in images.env."
        }
    } else {
        $localPackage = Get-OneFile $serverPackage 'SERVER_PACKAGE' 'Download the artifact alyvix-server-linux-packages of the workflow "Linux packages" of the repository alyvix/alyvix-server (Actions > Linux packages > the last run > Artifacts), unzip it and put the .deb next to images.env.'
        Copy-Item -LiteralPath $localPackage -Destination $package
    }
    # The executable of the package runs as root in the server image: take only the package expected.
    if ($serverPackageSha256 -cne '') {
        $checksum = (Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($checksum -cne $serverPackageSha256) {
            Stop-Build "The server package does not match SERVER_PACKAGE_SHA256 in images.env, so it is not used: it is damaged or not the package expected. Download it again from a source you trust. If the package is right, the checksum in images.env is wrong. $sha256Help"
        }
        Write-Host '== the server package has the checksum of SERVER_PACKAGE_SHA256'
    }

    Write-Host '== opening the server package'
    $ErrorActionPreference = 'Continue'
    docker run --rm --network none --volume "${work}:/work" ubuntu:24.04 dpkg-deb --extract /work/alyvix-server.deb /work/package
    $opened = $LASTEXITCODE -eq 0
    $ErrorActionPreference = 'Stop'
    if (-not $opened) { Stop-Build 'The file of SERVER_PACKAGE is not a .deb package. Download it again.' }
    $executable = Join-Path $work 'package\usr\lib\alyvix\server\alyvix-server'
    $certs = Join-Path $work 'package\etc\alyvix\certs\alyvix'
    if (-not (Test-Path -LiteralPath $executable -PathType Leaf) -or -not (Test-Path -LiteralPath $certs -PathType Container)) {
        Stop-Build 'The file of SERVER_PACKAGE is not a package of Alyvix Server: it has no /usr/lib/alyvix/server/alyvix-server. Take the .deb of the workflow "Linux packages".'
    }

    # --- The build context: only the files that the Dockerfile copies --------------------------
    # The Dockerfile sets the modes of the files it copies, so the files of Windows need none.

    Copy-Item -LiteralPath $executable -Destination (Join-Path $context 'alyvix-server')
    Copy-Item -LiteralPath $certs -Destination (Join-Path $context 'certs\alyvix') -Recurse
    Copy-Item -LiteralPath (Join-Path $here 'entrypoint.sh'), (Join-Path $here 'runner.json') -Destination $context
    Copy-Item -LiteralPath $wheel -Destination (Join-Path $context 'wheels')

    # --- The two images ------------------------------------------------------------------------

    # Two plain builds: the second one takes the shared first stage from the cache of the first.
    $env:DOCKER_BUILDKIT = '1'
    $dockerfile = Join-Path $here 'Dockerfile'
    $builds = @(
        @{ Image = $values['SERVER_IMAGE']; Arguments = @('--target', 'server') },
        @{ Image = $values['RUNNER_IMAGE']; Arguments = @('--target', 'runner',
                '--build-arg', "BROWSERS=$($browsers -join ' ')",
                '--build-arg', "EXTRA_PYTHON_PACKAGES=$($values['EXTRA_PYTHON_PACKAGES'])") }
    )
    foreach ($build in $builds) {
        Write-Host "== building $($build.Image)"
        $ErrorActionPreference = 'Continue'
        docker build --file $dockerfile @($build.Arguments) --tag $build.Image $context
        $built = $LASTEXITCODE -eq 0
        $ErrorActionPreference = 'Stop'
        if (-not $built) { Stop-Build "The image $($build.Image) could not be built: see the output of Docker above." }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
Write-Host "Built $($values['SERVER_IMAGE']) and $($values['RUNNER_IMAGE'])."
Write-Host 'Start them on a Linux host with start.sh: the Compose deployment needs the owners and modes of Linux files.'
