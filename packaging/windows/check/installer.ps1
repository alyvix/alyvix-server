# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the Windows installer on a machine of the build service (workflow installer.yml), without
# its pages:
#
#  1. A first installation without the role of the database is refused before anything is
#     changed. One with a wrong value is undone: no file, no service and no configuration stay.
#     A program folder that a user who is not an administrator made beforehand is refused
#     before anything is changed. An installation that fails after `--configure` wrote
#     config.json is undone, and config.json, which holds the password in clear, goes with it.
#  2. A first installation with its answers writes config.json through `alyvix-server
#     --configure`, registers the two services and starts them; the web server answers on HTTPS.
#     The password is in no log and, once the orchestrator has started, in no file of the data
#     folder; the orchestrator notes in the registry that it closed the data folder.
#     A file left in the folder by an installation made by an administrator is replaced.
#  3. A new version with a wrong value is undone: the installed version runs again. A new version
#     installs over it, in its own folder: the services stop, are replaced and run again. An
#     answer given to the new version is written; a value changed by hand in config.json stays.
#  4. The installed version run again with two answers changes those values only; one of them
#     turns the new test cases on, and their API answers. The same run started by a user who
#     is not an administrator is refused and changes nothing.
#  5. The removal takes away the services, the logon tasks of the agents and the files, and
#     keeps the configuration and the data.
#  6. An installation for a runner only puts the program there and registers no service of the
#     server; its removal takes the program away.
#
# Runs as an administrator. PostgreSQL is a new cluster made with the programs of the machine
# (the folder in PGBIN) and with the certificates of `alyvix-server --db-tls-init`.
#
# Usage: installer.ps1 -Package <.msi> -Upgrade <.msi of a higher version> -Server <alyvix-server.exe>
param(
    [Parameter(Mandatory = $true)][string] $Package,
    [Parameter(Mandatory = $true)][string] $Upgrade,
    [Parameter(Mandatory = $true)][string] $Server
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$work = Join-Path $env:RUNNER_TEMP 'installer-check'
$home_folder = Join-Path $env:ProgramFiles 'Alyvix'
$data = Join-Path $env:ProgramData 'Alyvix'
$config = Join-Path $data 'config.json'
$installed = Join-Path $home_folder 'server\alyvix-server.exe'
$services = 'AlyvixOrchestrator', 'AlyvixWebServer'
$pg_port = 54329
# A user who is not an administrator, made for this run only.
$standard_user = 'alyvix-check-user'
$standard_password = ConvertTo-SecureString ([guid]::NewGuid().ToString('N') + 'aA1!') -AsPlainText -Force
# The name of the logon task of an agent, as the orchestrator makes it.
$agent_task = 'alyvix_client_check_agent'
New-Item -ItemType Directory -Force $work | Out-Null

function Log([string] $text) { Write-Host "`n== $text" }
function Ok([string] $text) { Write-Host "ok      $text" }

# Runs msiexec without pages and gives its exit code; the whole log of the run goes to a file.
function Invoke-Installer([string] $name, [string[]] $arguments) {
    $log = Join-Path $work "$name.log"
    $process = Start-Process msiexec.exe -ArgumentList ($arguments + '/qn', '/norestart', '/l*v', "`"$log`"") -Wait -PassThru
    Write-Host "msiexec $name ended with $($process.ExitCode)"
    $process.ExitCode
}

# Runs a program as the user who is not an administrator and gives its exit code.
function Invoke-AsStandardUser([string] $program, [string[]] $arguments) {
    $credential = [pscredential]::new("$env:COMPUTERNAME\$standard_user", $standard_password)
    $process = Start-Process $program -ArgumentList $arguments -Credential $credential -WorkingDirectory $env:SystemRoot -PassThru
    # Without the handle the exit code of a process of another user cannot be read.
    $null = $process.Handle
    if (-not $process.WaitForExit(300000)) {
        $process.Kill()
        throw "$program did not end in 5 minutes"
    }
    $process.ExitCode
}

# The same as the user who is not an administrator. Windows Installer works with full rights
# also for such a user when the product is installed for the machine.
function Invoke-InstallerAsStandardUser([string] $name, [string[]] $arguments) {
    # msiexec writes its log as that user.
    $folder = Join-Path $work 'standard-user'
    New-Item -ItemType Directory -Force $folder | Out-Null
    $rights = Get-Acl $folder
    $rights.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($standard_user, 'Modify', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
    Set-Acl $folder $rights
    $log = Join-Path $folder "$name.log"
    $code = Invoke-AsStandardUser msiexec.exe ($arguments + '/qn', '/norestart', '/l*v', "`"$log`"")
    Copy-Item $log $work -ErrorAction SilentlyContinue
    Write-Host "msiexec $name ended with $code"
    $code
}

function Assert-NothingInstalled([string] $after) {
    foreach ($service in $services) {
        if (Get-Service $service -ErrorAction SilentlyContinue) { throw "$after left the service $service" }
    }
    if (Test-Path $installed) { throw "$after left $installed" }
    if (Test-Path $config) { throw "$after left $config" }
    Ok "$after left no service, no program and no configuration"
}

function Wait-ForApi([int] $port, [string] $what, [string] $path = '/v6/openapi.json') {
    $address = "https://127.0.0.1:$port$path"
    for ($waited = 0; $waited -lt 180; $waited += 3) {
        # The certificate is the self-signed one that the orchestrator makes at its first start.
        $PSNativeCommandUseErrorActionPreference = $false
        $status = curl.exe --silent --insecure --max-time 5 --output NUL --write-out '%{http_code}' $address
        $PSNativeCommandUseErrorActionPreference = $true
        if ($status -eq '200') { Ok "GET $address answers 200 $what"; return }
        Start-Sleep -Seconds 3
    }
    throw "GET $address did not answer 200 $what (waited 180 s)"
}

function Assert-Running {
    foreach ($service in $services) {
        $state = (Get-Service $service).Status
        if ($state -ne 'Running') { throw "$service is $state" }
    }
    Ok "$($services -join ' and ') run"
}

function Get-ServiceProcess([string] $name) { (Get-CimInstance Win32_Service -Filter "Name='$name'").ProcessId }
function Read-Config { Get-Content $config -Raw | ConvertFrom-Json }
function Get-Proposed([string] $name) { (Get-ItemProperty 'HKLM:\SOFTWARE\Alyvix\Server\Setup').$name }

if ($PSVersionTable.PSEdition -eq 'Core') {
    # The commands of the local accounts are a module of Windows PowerShell.
    Import-Module Microsoft.PowerShell.LocalAccounts -UseWindowsPowerShell -WarningAction SilentlyContinue
}
New-LocalUser -Name $standard_user -Password $standard_password | Out-Null
try {
    # The group of the users: a new account is in no group, and cannot log on without one.
    Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $standard_user

    # --- 1. What must not install -------------------------------------------------------------

    Log 'a first installation without the role of the database'
    $code = Invoke-Installer 'refused' @('/i', "`"$Package`"")
    if ($code -ne 1603) { throw "the installation without DB_USERNAME ended with $code, not 1603" }
    if (-not (Select-String -Path "$work\refused.log" -Pattern 'needs the role and the password' -Quiet)) {
        throw 'the log does not say what the installation needs'
    }
    Assert-NothingInstalled 'the refused installation'

    Log 'a first installation with a wrong value'
    $code = Invoke-Installer 'undone' @('/i', "`"$Package`"", 'DB_USERNAME=alyvix', 'DB_PASSWORD=not-used', 'SERVER_PORT=0')
    if ($code -ne 1603) { throw "the installation with SERVER_PORT=0 ended with $code, not 1603" }
    if (-not (Select-String -Path "$work\undone.log" -Pattern 'server.port must be a port number' -Quiet)) {
        throw 'the log does not name the wrong value'
    }
    Assert-NothingInstalled 'the undone installation'

    Log 'a program folder that a user who is not an administrator made beforehand'
    # Every user may make a folder at the root of the disk, and owns what it makes there.
    $planted = Join-Path $env:SystemDrive 'AlyvixPlanted'
    $code = Invoke-AsStandardUser cmd.exe @('/c', "mkdir $planted\server && echo planted> $planted\server\version.dll")
    if ($code -ne 0 -or -not (Test-Path "$planted\server\version.dll")) { throw "the user who is not an administrator could not make $planted ($code)" }
    $code = Invoke-Installer 'planted' @('/i', "`"$Package`"", "INSTALLFOLDER=`"$planted`"", 'DB_USERNAME=alyvix', 'DB_PASSWORD=not-used')
    if ($code -ne 1603) { throw "the installation into $planted ended with $code, not 1603" }
    if (-not (Select-String -Path "$work\planted.log" -Pattern "belongs to .*$standard_user" -Quiet)) {
        throw 'the log does not say which item of the folder belongs to the other user'
    }
    if (Test-Path "$planted\server\alyvix-server.exe") { throw "the refused installation copied the program into $planted" }
    Assert-NothingInstalled 'the installation into a folder of another user'
    Remove-Item -Recurse -Force $planted

    Log 'a first installation that fails after the configuration was written'
    # A file of the program folder that every user may change: --install-service refuses it,
    # and it runs after --configure.
    $open = "$home_folder\server\open.txt"
    New-Item -ItemType Directory -Force (Split-Path $open) | Out-Null
    Set-Content -Encoding ascii $open 'every user may change this file'
    icacls $open /grant '*S-1-5-32-545:(M)' | Out-Null
    $code = Invoke-Installer 'configured-undone' @('/i', "`"$Package`"", 'DB_USERNAME=alyvix', 'DB_PASSWORD=written-then-undone')
    if ($code -ne 1603) { throw "the installation with a program folder open to every user ended with $code, not 1603" }
    if (-not (Select-String -Path "$work\configured-undone.log" -SimpleMatch 'can be changed by' -Quiet)) {
        throw 'the log does not say that --install-service refused the program folder'
    }
    if (-not (Select-String -Path "$work\configured-undone.log" -SimpleMatch 'which this installation wrote' -Quiet)) {
        throw 'the log does not say that the undone installation removed config.json'
    }
    Assert-NothingInstalled 'the installation undone after --configure'
    Remove-Item -Recurse -Force $home_folder
    if ((Get-ItemProperty 'HKLM:\SOFTWARE\Alyvix\Server' -ErrorAction SilentlyContinue).DataFolderClosed) {
        throw 'the registry says that the data folder was closed before the orchestrator ever started'
    }

    # --- 2. Installation and first start ------------------------------------------------------

    Log 'PostgreSQL with the certificates of alyvix-server --db-tls-init'
    if (-not $env:PGBIN) { throw 'PGBIN is not set: where are the programs of PostgreSQL?' }
    $password = -join ((1..24) | ForEach-Object { '{0:x2}' -f (Get-Random -Maximum 256) })
    Set-Content -Encoding ascii -NoNewline -Path "$work\pg-password" -Value $password
    & "$env:PGBIN\initdb.exe" "--pgdata=$work\pg" --username=alyvix "--pwfile=$work\pg-password" --auth=scram-sha-256 --encoding=UTF8 | Out-Null
    & $Server --db-tls-init "$work\pgtls"
    $rights = (Get-Acl "$work\pgtls\server.key").Access | ForEach-Object { $_.IdentityReference.Value }
    if (Compare-Object ($rights | Sort-Object) @('BUILTIN\Administrators', 'NT AUTHORITY\SYSTEM')) {
        throw "the key of PostgreSQL can be reached by: $($rights -join ', ')"
    }
    Ok 'only the system and the administrators can read the new key of PostgreSQL'
    # As the command says: the account that runs PostgreSQL is given the right to read the key.
    # pg_ctl starts PostgreSQL as this user without the rights of an administrator.
    icacls "$work\pgtls\server.key" /grant "${env:USERNAME}:R" | Out-Null
    # The role of Alyvix only over TLS, as the lines that --db-tls-init prints.
    Set-Content -Encoding ascii "$work\pg\pg_hba.conf" @(
        'hostssl   all  alyvix  127.0.0.1/32  scram-sha-256'
        'hostnossl all  all     0.0.0.0/0     reject'
    )
    $tls = "$work\pgtls" -replace '\\', '/'
    & "$env:PGBIN\pg_ctl.exe" "--pgdata=$work\pg" "--log=$work\pg.log" --wait start `
        "--options=-p $pg_port -c listen_addresses=127.0.0.1 -c ssl=on -c ssl_cert_file=$tls/server.crt -c ssl_key_file=$tls/server.key"
    Ok "PostgreSQL listens on 127.0.0.1:$pg_port with TLS"

    Log "first installation of $(Split-Path -Leaf $Package)"
    # An agent left by an installation made by hand, changed after it was copied.
    $agent = "$home_folder\alyvix_client\alyvix_client.py"
    New-Item -ItemType Directory -Force (Split-Path $agent) | Out-Null
    Set-Content -Encoding ascii $agent '# an older agent'
    (Get-Item $agent).LastWriteTime = (Get-Date).AddMinutes(10)
    $code = Invoke-Installer 'install' @(
        '/i', "`"$Package`"", 'DB_USERNAME=alyvix', "DB_PASSWORD=$password", 'DB_HOST=127.0.0.1', "DB_PORT=$pg_port",
        "DB_SSL_ROOT_CERT=`"$work\pgtls\root.crt`"", 'SERVER_PORT=8443'
    )
    if ($code -ne 0) { throw "the installation ended with $code" }
    if (Select-String -Path "$work\install.log" -SimpleMatch $password -Quiet) { throw 'the log of the installation holds the password' }
    Ok 'the log of the installation does not hold the password'
    foreach ($file in $installed, $agent, "$data\certs\alyvix\public.pem", "$data\certs\alyvix\signature\public.pem") {
        if (-not (Test-Path $file)) { throw "$file is not installed" }
    }
    if (Select-String -Path $agent -SimpleMatch 'an older agent' -Quiet) { throw 'the installation kept the agent that was in the folder' }
    Ok 'the program, the agent and the keys of the license service are installed, and the older agent is replaced'
    $permissions = Get-Acl $home_folder
    $changing = [System.Security.AccessControl.FileSystemRights]'Write, Delete, DeleteSubdirectoriesAndFiles, ChangePermissions, TakeOwnership'
    $others = $permissions.Access | Where-Object {
        $_.AccessControlType -eq 'Allow' -and $_.IdentityReference.Value -notin 'NT AUTHORITY\SYSTEM', 'BUILTIN\Administrators' -and
        ($_.FileSystemRights -band $changing)
    }
    if (-not $permissions.AreAccessRulesProtected -or $others) { throw "others can change the program folder: $($permissions.Sddl)" }
    Ok 'only the system and the administrators can change the program folder'
    Wait-ForApi 8443 'after the installation'
    Assert-Running
    $owner = Invoke-CimMethod -InputObject (Get-CimInstance Win32_Process -Filter "ProcessId=$(Get-ServiceProcess 'AlyvixWebServer')") -MethodName GetOwner
    if ("$($owner.Domain)\$($owner.User)" -ne 'NT SERVICE\AlyvixWebServer') { throw "the web server runs as $($owner.Domain)\$($owner.User)" }
    Ok 'the web server runs as NT SERVICE\AlyvixWebServer'
    $database = (Read-Config).server.database
    if (-not $database.encrypted_password -or $database.password) { throw 'config.json does not hold the password encrypted' }
    Ok 'the orchestrator replaced the password with encrypted_password'
    $holding = Get-ChildItem $data -Recurse -File | Select-String -SimpleMatch $password -List
    if ($holding) { throw "the password is in clear in $($holding.Path -join ', ')" }
    Ok 'no file of the data folder holds the password in clear'
    # The orchestrator prepares its folders before the web server starts.
    # The mark is the identifier of this machine, so that a restored copy of the registry does not carry it.
    $machine = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Cryptography').MachineGuid
    if ((Get-ItemProperty 'HKLM:\SOFTWARE\Alyvix\Server').DataFolderClosed -ne $machine) {
        throw 'the orchestrator did not note in the registry that it closed the data folder'
    }
    Ok 'the orchestrator noted in the registry that it closed the data folder'
    if ((Get-Proposed 'SERVER_PORT') -ne '8443' -or (Get-Proposed 'DB_USERNAME') -ne 'alyvix') { throw 'the registry does not hold the values for the next installer' }
    Ok 'the registry holds the values that the installer proposes next time'

    # --- 3. A new version ---------------------------------------------------------------------

    Log 'an upgrade with a wrong value'
    $code = Invoke-Installer 'upgrade-undone' @('/i', "`"$Upgrade`"", 'SERVER_PORT=0')
    if ($code -ne 1603) { throw "the upgrade with SERVER_PORT=0 ended with $code, not 1603" }
    $products = @(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' | Where-Object DisplayName -EQ 'Alyvix Server')
    if ($products.Count -ne 1) { throw "$($products.Count) versions of Alyvix Server are installed after the undone upgrade" }
    $first_version = $products[0].DisplayVersion
    Ok "version $first_version is still the one installed"
    Wait-ForApi 8443 'after the undone upgrade'
    Assert-Running
    if ((Read-Config).server.port -ne 8443) { throw 'the undone upgrade changed config.json' }
    Ok 'the undone upgrade started the installed version again and left config.json as it was'

    Log "upgrade to $(Split-Path -Leaf $Upgrade)"
    # As an administrator does with an editor, without starting the server again.
    $edited = Read-Config
    $edited.server | Add-Member -NotePropertyName log_level -NotePropertyValue debug -Force
    $edited | ConvertTo-Json -Depth 20 | Set-Content -Encoding utf8NoBOM $config
    $before = $services | ForEach-Object { Get-ServiceProcess $_ }
    $code = Invoke-Installer 'upgrade' @('/i', "`"$Upgrade`"", 'SERVER_PORT=9443')
    if ($code -ne 0) { throw "the upgrade ended with $code" }
    $products = @(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' | Where-Object DisplayName -EQ 'Alyvix Server')
    if ($products.Count -ne 1 -or $products[0].DisplayVersion -eq $first_version) {
        throw "installed after the upgrade: $($products.DisplayVersion -join ', ')"
    }
    Ok "version $($products[0].DisplayVersion) is the only one installed"
    Wait-ForApi 9443 'after the upgrade'
    Assert-Running
    $after = $services | ForEach-Object { Get-ServiceProcess $_ }
    if ($before[0] -eq $after[0] -or $before[1] -eq $after[1]) { throw 'the upgrade did not start the services again' }
    Ok 'the upgrade started the services again'
    $written = (Read-Config).server
    if ($written.port -ne 9443) { throw "server.port is $($written.port) after the upgrade" }
    if ($written.log_level -ne 'debug') { throw "the upgrade put server.log_level back to $($written.log_level)" }
    if (-not $written.database.encrypted_password) { throw 'the upgrade lost the password' }
    Ok 'the upgrade wrote the new port and kept the value changed by hand and the password'

    # --- 4. A change of the installed version -------------------------------------------------

    Log 'the installed version again, with two answers'
    $code = Invoke-Installer 'change' @('/i', "`"$Upgrade`"", 'LOG_LEVEL=error', 'ALPHA_ENABLED=1')
    if ($code -ne 0) { throw "the change ended with $code" }
    Wait-ForApi 9443 'after the change'
    # The route that says how to sign in needs no token.
    Wait-ForApi 9443 'with the new test cases on' '/alpha/v1/sign-in'
    Assert-Running
    $changed = Read-Config
    if ($changed.server.log_level -ne 'error' -or $changed.server.port -ne 9443 -or $changed.alpha.enabled -ne $true) {
        throw "after the change: log_level $($changed.server.log_level), port $($changed.server.port), alpha.enabled $($changed.alpha.enabled)"
    }
    Ok 'the change wrote the log level and the switch of the new test cases, and nothing else'

    Log 'a change started by a user who is not an administrator'
    $before = Get-Content $config -Raw
    $orchestrator = Get-ServiceProcess 'AlyvixOrchestrator'
    $code = Invoke-InstallerAsStandardUser 'standard-user' @('/i', "`"$Upgrade`"", 'LOG_LEVEL=debug', 'SERVER_PORT=9444')
    if ($code -eq 0) { throw 'a user who is not an administrator changed the installation' }
    if ((Get-Content $config -Raw) -cne $before) { throw 'the refused change wrote config.json' }
    Assert-Running
    if ((Get-ServiceProcess 'AlyvixOrchestrator') -ne $orchestrator) { throw 'the refused change restarted the orchestrator' }
    $refusal = Select-String -Path "$work\standard-user.log" -Pattern 'Only an administrator can change or repair' -Quiet
    if ($refusal) { Ok 'the installer refused the change and nothing was written or stopped' }
    else { Ok 'Windows refused the change before the installer was asked, and nothing was written or stopped' }

    # --- 5. Removal ---------------------------------------------------------------------------

    Log 'removal'
    # A logon task as the orchestrator makes one for an agent.
    Register-ScheduledTask -TaskName $agent_task -Action (New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c exit') `
        -Trigger (New-ScheduledTaskTrigger -AtLogOn) | Out-Null
    $code = Invoke-Installer 'remove' @('/x', "`"$Upgrade`"")
    if ($code -ne 0) { throw "the removal ended with $code" }
    # The Service Control Manager removes a service when the last handle to it is closed.
    for ($wait = 0; (Get-Service $services -ErrorAction SilentlyContinue) -and $wait -lt 30; $wait++) { Start-Sleep -Seconds 1 }
    foreach ($service in $services) {
        if (Get-Service $service -ErrorAction SilentlyContinue) { throw "the service $service is still there" }
    }
    if (Test-Path "$home_folder\server") { throw "$home_folder\server is still there" }
    if (Get-Process alyvix-server -ErrorAction SilentlyContinue) { throw 'a process of alyvix-server still runs' }
    Ok 'the services and the program are removed'
    $tasks = @(Get-ScheduledTask -TaskName 'alyvix_client_*' -ErrorAction SilentlyContinue)
    if ($tasks) { throw "the removal left the logon tasks $($tasks.TaskName -join ', ')" }
    Ok 'the removal took the logon tasks of the agents away'
    foreach ($kept in $config, "$data\secrets", "$data\certs\alyvix\public.pem") {
        if (-not (Test-Path $kept)) { throw "the removal took $kept away" }
    }
    Ok 'config.json, the secrets store and the keys of the license service are kept'
    if (Test-Path 'HKLM:\SOFTWARE\Alyvix\Server\Installer') { throw 'the removal left HKLM\SOFTWARE\Alyvix\Server\Installer' }
    if ((Get-Proposed 'SERVER_PORT') -ne '9443') { throw 'the removal took away the values that the installer proposes' }
    Ok 'the registry keeps the values that a later installation proposes, and nothing else'

    # --- 6. Only a runner ---------------------------------------------------------------------

    Log 'the files for a runner only'
    $code = Invoke-Installer 'runner' @('/i', "`"$Upgrade`"", 'INSTALL_ROLE=runner')
    if ($code -ne 0) { throw "the installation for a runner ended with $code" }
    if (-not (Test-Path $installed)) { throw "$installed is not installed" }
    foreach ($service in $services) {
        if (Get-Service $service -ErrorAction SilentlyContinue) { throw "the installation for a runner registered the service $service" }
    }
    $role = (Get-ItemProperty 'HKLM:\SOFTWARE\Alyvix\Server\Installer').Role
    if ($role -ne 'runner') { throw "the registry says that this machine is '$role', not a runner" }
    Ok 'the program is installed, the services of the server are not, and the registry says runner'
    $code = Invoke-Installer 'runner-remove' @('/x', "`"$Upgrade`"")
    if ($code -ne 0) { throw "the removal of the files of a runner ended with $code" }
    if (Test-Path $installed) { throw "$installed is still there" }
    Ok 'the removal took the program away'

    Log 'all checks passed'
}
catch {
    Log 'the end of the logs of msiexec'
    Get-ChildItem $work -Filter '*.log' | Where-Object Name -NE 'pg.log' | ForEach-Object {
        Write-Host "--- $($_.Name)"
        Get-Content $_.FullName | Where-Object { $_ -match 'alyvix|Alyvix|Return value 3|Error ' } | Select-Object -Last 80
    }
    Log 'the logs of the server'
    Get-ChildItem "$data\logs" -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object {
        Write-Host "--- $($_.FullName)"
        Get-Content $_.FullName -Tail 60
    }
    Log 'the log of PostgreSQL'
    Get-Content "$work\pg.log" -Tail 60 -ErrorAction SilentlyContinue
    throw
}
finally {
    Remove-LocalUser -Name $standard_user -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $agent_task -Confirm:$false -ErrorAction SilentlyContinue
    if (Test-Path "$work\pg\postmaster.pid") {
        $PSNativeCommandUseErrorActionPreference = $false
        & "$env:PGBIN\pg_ctl.exe" "--pgdata=$work\pg" --mode=fast --wait stop | Out-Null
    }
}
