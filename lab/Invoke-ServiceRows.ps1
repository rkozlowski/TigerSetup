#Requires -Version 7.0
<#
    .SYNOPSIS
    TigerWinLab proof of `[[services]]` against the real Service Control
    Manager, with the TigerSetupTestService package.

    .DESCRIPTION
    The process-level tests walk every interruption against a stand-in for
    the Service Control Manager; these rows are what it cannot stand in for.

      cycle              install; an administrator's choices; an upgrade of a
                         server that starts and stops slower than its
                         timeouts but says that it gets on; a rerun that
                         leaves it running; an upgrade whose server crashes
                         as it starts, rolled back without a recovery action
                         getting in the way; an uninstall while another
                         program holds the service open, and an installation
                         that waits for it to be gone
      adopt              a service a script registered is taken over with its
                         account and arguments, and removed
      administrator      an account with a password chosen on the command line:
                         a wrong password refused, a failed run that takes the
                         right to log on as a service back, and an upgrade
                         that says nothing keeping the account and everything
                         an administrator changed since
      migrate-nsis       the installation a real NSIS installer made, whose
                         service has another name, arguments somebody added
                         and an environment
      migrate-inno       the same for Inno Setup, the service stopped, manual
                         and with somebody's recovery
      poweroff-held      the power goes with both services held: Windows does
                         not start them at boot, and the same installer
                         finishes the upgrade
      poweroff-released  the power goes with the new version's services
                         released: Windows starts them at boot, and the old
                         installer rolls the upgrade back under them

    Build the packages first: pwsh -File packages\test-service\Build-Package.ps1

    .EXAMPLE
    pwsh -File lab\Invoke-ServiceRows.ps1 -Rows cycle,adopt
#>
[CmdletBinding()]
param(
    [string[]] $Rows = @('all'),
    # The directory with the TigerSetupTestService installers.
    [string] $InstallerDirectory,
    [string] $BuilderPath,
    [string] $Baseline = 'TigerWinLab-Win11-Clean',
    [string] $TigerWinLabRoot,
    [string] $ResultsRoot,
    [string] $SessionId,
    [int] $JobTimeoutMinutes = 15,
    [int] $ScenarioTimeoutMinutes = 30
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'TigerSetupLab.psm1') -Force

$AllRows = @('cycle', 'adopt', 'administrator', 'migrate-nsis', 'migrate-inno', 'poweroff-held', 'poweroff-released')
$Rows = @($Rows | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
if ($Rows -contains 'all') { $Rows = $AllRows }
$unknown = @($Rows | Where-Object { $AllRows -notcontains $_ })
if ($unknown.Count -gt 0) { throw "Unknown row(s): $($unknown -join ', '). Known rows: $($AllRows -join ', ')." }

$repoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($BuilderPath)) { $BuilderPath = Join-Path $repoRoot 'target\x86_64-pc-windows-msvc\release\tiger-setup.exe' }
if ([string]::IsNullOrWhiteSpace($InstallerDirectory)) { $InstallerDirectory = Join-Path $repoRoot 'artifacts\test-service' }
$stage = 'C:\TigerSetupLab'
$recoveryStage = 'C:\TigerWinLab\recovery'
$installers = @{}
$guest = @{}
foreach ($version in @('0.9.0', '1.0.0', '1.1.0', '1.2.0', '1.3.0', '1.4.0')) {
    $installers[$version] = (Resolve-Path -LiteralPath (Join-Path $InstallerDirectory "TigerSetupTestService-$version-Setup.exe")).Path
    $guest[$version] = Join-Path $stage (Split-Path -Leaf $installers[$version])
    Assert-TigerSetupEngineIsCurrent -BuilderPath $BuilderPath -InstallerPath $installers[$version] `
        -Facts (Get-TigerSetupPackageFacts -BuilderPath $BuilderPath -InstallerPath $installers[$version])
}
foreach ($old in @('nsis', 'inno')) {
    $installers[$old] = (Resolve-Path -LiteralPath (Join-Path $InstallerDirectory "TigerSetupOldService-$old.exe")).Path
    $guest[$old] = Join-Path $stage (Split-Path -Leaf $installers[$old])
}
$probe = Join-Path $PSScriptRoot 'guest\Invoke-ServiceProbe.ps1'
$guestProbe = Join-Path $stage 'Invoke-ServiceProbe.ps1'

$labRoot = Get-TigerSetupLabRoot -TigerWinLabRoot $TigerWinLabRoot
if ([string]::IsNullOrWhiteSpace($ResultsRoot)) { $ResultsRoot = Join-Path $PSScriptRoot ('results\services-' + [DateTimeOffset]::Now.ToString('yyyyMMdd-HHmmss')) }
$ResultsRoot = [System.IO.Path]::GetFullPath($ResultsRoot)
$null = New-Item -ItemType Directory -Path $ResultsRoot -Force
$labOutputRoot = Join-Path $ResultsRoot 'lab'
$server = 'TigerSetupTestServer'
$worker = 'TigerSetupTestWorker'

function Get-Member2 {
    param([object] $Object, [string] $Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { return $null }
    $Object.$Name
}

$script:checks = $null
$script:environment = $null
function Add-Check {
    param([string] $Name, [bool] $Pass, [string] $Message = '')
    $code = 'service.' + ($Name -replace '[^A-Za-z0-9]+', '.').Trim('.').ToLowerInvariant()
    $script:checks.Add((New-TigerSetupCheck -Name $Name -Code $code -Status $(if ($Pass) { 'PASS' } else { 'FAIL' }) -Message $Message))
}

function New-Setup {
    param([string] $Name, [string] $Version, [string] $Command = 'install', [string[]] $More = @())
    $quiet = $(if ($Command -in @('install', 'uninstall', 'repair')) { @('--quiet', '--log', "$stage\$Name.log") } else { @() })
    @{ name = $Name; executable = $guest[$Version]; arguments = @($Command, '--scope', 'machine', '--json') + $quiet + $More; timeoutSeconds = 600 }
}
function New-Probe {
    param([string] $Name, [string] $Do = '', [string] $Until = '')
    $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $guestProbe)
    if ($Do) { $arguments += @('-Do', $Do) }
    if ($Until) { $arguments += @('-Until', $Until) }
    @{ name = $Name; executable = 'powershell.exe'; arguments = $arguments; timeoutSeconds = 120 }
}
function Invoke-Job {
    <# Runs the commands in one guest job; the first of a row brings the installers. #>
    param([string] $Name, [object[]] $Commands, [string[]] $Logs = @(), [switch] $First)
    $request = @{ commands = @($Commands); runAs = 'job'; logs = @($Logs) }
    $files = @()
    if ($First) {
        $files = @($installers.Values) + @($probe)
        $request.stage = @($files | ForEach-Object { @{ source = (Split-Path -Leaf $_); destination = (Join-Path $stage (Split-Path -Leaf $_)) } })
    }
    $policy = Get-TigerSetupRowStepPolicy -FromBaseline:$First
    $run = Invoke-TigerSetupGuestCommands -LabRoot $labRoot -Baseline $Baseline -Request $request -PayloadFiles $files -Name "ts-svc-$Name" @policy `
        -ResultPath (Join-Path $ResultsRoot "runs\$Name.json") -OutputRoot $labOutputRoot -TimeoutMinutes $JobTimeoutMinutes
    foreach ($check in ConvertTo-TigerSetupFlattenedChecks -Prefix $Name -LabRun $run) { $script:checks.Add($check) }
    if ($run.status -ne 'OK') { throw "The lab job $Name ended $($run.status)." }
    $script:environment = Get-Member2 $run.result 'environment'
    $run
}
function Get-Json {
    param([object] $Run, [string] $Command)
    Get-Member2 (Get-TigerSetupCommandResult -JobRun $Run -CommandName $Command) 'json'
}
function Get-Codes {
    param([object] $Document)
    @(@(Get-Member2 $Document 'findings') | Where-Object { $null -ne $_ } | ForEach-Object { [string] $_.code })
}
function Test-Outcome {
    param([object] $Run, [string] $Command, [string] $Outcome, [string] $Code = '')
    $document = Get-Json $Run $Command
    $actual = [string] (Get-Member2 $document 'outcome')
    $actualCode = [string] (Get-Member2 $document 'code')
    Add-Check "$Command/$Outcome" ($actual -eq $Outcome -and (-not $Code -or $actualCode -eq $Code)) "outcome=$actual code=$actualCode findings=$((Get-Codes $document) -join ',') $(Get-Member2 $document 'message')"
    $document
}
function Test-Service {
    <# One service against the members the row expects it to have. #>
    param([object] $Run, [string] $Command, [string] $Name, [hashtable] $Expected)
    $service = Get-Member2 (Get-Member2 (Get-Json $Run $Command) 'services') $Name
    foreach ($member in $Expected.Keys) {
        $actual = Get-Member2 $service $member
        $pass = $(if ($member -eq 'command') { "$actual" -like $Expected[$member] } else { "$actual" -eq "$($Expected[$member])" })
        Add-Check "$Command/$Name $member" $pass "$member=$actual; expected $($Expected[$member])"
    }
    $service
}
function Get-ServiceLog {
    param([object] $Run, [string] $Command, [string] $Log)
    , @(@(Get-Member2 (Get-Member2 (Get-Json $Run $Command) 'logs') $Log) | Where-Object { $null -ne $_ } | ForEach-Object { [string] $_ })
}
function Get-StartCount { param([string[]] $Lines) @($Lines | Where-Object { $_ -match ' starting ' }).Count }

$automatic = @{ state = 'Running'; start = 'Auto'; delayed = $false; recoveryActions = 3 }

function Invoke-CycleRow {
    $first = Invoke-Job -Name 'cycle-install' -First -Commands @(
        (New-Setup 'install' '1.0.0'), (New-Setup 'verify' '1.0.0' 'verify'), (New-Probe 'installed'), (New-Probe 'operator' 'operator'))
    $null = Test-Outcome $first 'install' 'installed'
    Add-Check 'verify/ok' ([string] (Get-Member2 (Get-Json $first 'verify') 'status') -eq 'ok')
    $null = Test-Service $first 'installed' $server ($automatic + @{ account = "NT SERVICE\$server"; description = 'Serves 1.0.0'; displayName = 'TigerSetup test server' })
    $null = Test-Service $first 'installed' $worker @{ state = 'Running'; start = 'Auto'; delayed = $true; account = 'NT AUTHORITY\LocalService'; recoveryActions = 0 }
    $null = Test-Service $first 'operator' $worker @{ state = 'Stopped'; start = 'Manual' }

    $second = Invoke-Job -Name 'cycle-upgrade' -Logs @("$stage\upgrade.log") -Commands @(
        (New-Setup 'upgrade' '1.1.0'), (New-Probe 'upgraded'), (New-Setup 'repair' '1.1.0' 'repair'), (New-Probe 'repaired'),
        (New-Probe 'recovery' 'reboot-recovery'), (New-Setup 'broken' '1.2.0'), (New-Probe 'rolled-back' 'wait'), (New-Setup 'verify-after' '1.1.0' 'verify'))
    $null = Test-Outcome $second 'upgrade' 'installed'
    $upgraded = Test-Service $second 'upgraded' $server ($automatic + @{ description = 'Serves 1.1.0'; command = '*--start-seconds 8*' })
    # The administrator's start type and recovery stay.
    $null = Test-Service $second 'upgraded' $worker @{ state = 'Stopped'; start = 'Manual'; recoveryActions = 1 }
    $repaired = Get-Member2 (Get-Member2 (Get-Json $second 'repaired') 'services') $server
    Add-Check 'repair/a rerun leaves the service running' ((Get-Member2 $upgraded 'processId') -gt 0 -and (Get-Member2 $upgraded 'processId') -eq (Get-Member2 $repaired 'processId')) "process $(Get-Member2 $upgraded 'processId') then $(Get-Member2 $repaired 'processId')"
    $null = Test-Outcome $second 'broken' 'rolled_back' 'service_start_failed'
    $back = Test-Service $second 'rolled-back' $server @{ state = 'Running'; start = 'Auto'; recoveryActions = 1; description = 'Serves 1.1.0'; command = '*--start-seconds 8*' }
    Add-Check 'rolled-back/verify ok' ([string] (Get-Member2 (Get-Json $second 'verify-after') 'status') -eq 'ok')
    $lines = Get-ServiceLog $second 'rolled-back' 'server'
    # Installed, upgraded, crashed once, back: a recovery action would have
    # started the crashed one again.
    Add-Check 'rolled-back/started four times in all' ((Get-StartCount $lines) -eq 4 -and @($lines | Where-Object { $_ -match 'crashing' }).Count -eq 1) ($lines -join ' | ')
    Add-Check 'rolled-back/the last start is the one that runs' ($null -ne $back -and @($lines | Where-Object { $_ -match "starting pid=$($back.processId)$" }).Count -eq 1) "process $(Get-Member2 $back 'processId')"

    $third = Invoke-Job -Name 'cycle-uninstall' -Logs @("$stage\install-again.log") -Commands @(
        (New-Probe 'held-open' 'hold-open' "$stage\install-again.log"), (New-Setup 'uninstall' '1.1.0' 'uninstall'), (New-Setup 'install-again' '1.0.0'), (New-Probe 'again'),
        (New-Setup 'uninstall-again' '1.0.0' 'uninstall'), (New-Probe 'gone'))
    $document = Test-Outcome $third 'uninstall' 'uninstalled'
    Add-Check 'uninstall/says the service goes when it is let go' ((Get-Codes $document) -contains 'service_delete_pending') ((Get-Codes $document) -join ',')
    $null = Test-Outcome $third 'install-again' 'installed'
    # The holder lets go only once the installation says that it waits.
    $logs = Get-Member2 (Get-Member2 $third.result 'result') 'logs'
    $log = @($logs.PSObject.Properties | Where-Object { $_.Name -like '*install-again.log' } | ForEach-Object { $_.Value }) -join "`n"
    Add-Check 'install-again/waited for the old service to go' ($log -match 'service_waited_for') ''
    $null = Test-Service $third 'again' $server $automatic
    $document = Test-Outcome $third 'uninstall-again' 'uninstalled'
    Add-Check 'uninstall-again/the service is gone at once' ((Get-Codes $document) -notcontains 'service_delete_pending') ((Get-Codes $document) -join ',')
    $left = Get-Member2 (Get-Json $third 'gone') 'services'
    Add-Check 'gone/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
}

function Invoke-AdoptRow {
    $run = Invoke-Job -Name 'adopt' -First -Commands @(
        (New-Setup 'before' '0.9.0'), (New-Probe 'script' 'script-install'), (New-Setup 'upgrade' '1.0.0'), (New-Probe 'adopted'),
        (New-Setup 'uninstall' '1.0.0' 'uninstall'), (New-Probe 'gone'))
    $null = Test-Outcome $run 'before' 'installed'
    $null = Test-Service $run 'script' $server @{ state = 'Running'; account = 'LocalSystem'; displayName = 'Registered by a script' }
    $document = Test-Outcome $run 'upgrade' 'installed'
    Add-Check 'upgrade/says what it kept' (@((Get-Codes $document) | Where-Object { $_ -eq 'service_setting_preserved' }).Count -eq 2) ((Get-Codes $document) -join ',')
    $null = Test-Service $run 'adopted' $server ($automatic + @{ account = 'LocalSystem'; displayName = 'TigerSetup test server'; command = '*adopted.log*' })
    $null = Test-Service $run 'adopted' $worker @{ state = 'Running' }
    $document = Test-Outcome $run 'uninstall' 'uninstalled'
    Add-Check 'uninstall/the services are gone at once' ((Get-Codes $document) -notcontains 'service_delete_pending') ((Get-Codes $document) -join ',')
    $left = Get-Member2 (Get-Json $run 'gone') 'services'
    Add-Check 'gone/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
}

function Invoke-AdministratorRow {
    $account = @('--service', $server, 'account', '.\TigerSetupSvc')
    $password = @('--service', $server, 'password-file', "$stage\password.txt")
    $first = Invoke-Job -Name 'administrator-install' -First -Logs @("$stage\install.log") -Commands @(
        (New-Probe 'account' 'account'), (New-Setup 'refused' '1.0.0' -More ($account + @('--service', $server, 'password-file', "$stage\wrong.txt"))),
        (New-Setup 'failed' '1.0.0' -More ($account + $password + @('--fault', 'before_commit:fail'))), (New-Probe 'taken-back'),
        (New-Setup 'install' '1.0.0' -More ($account + $password)), (New-Probe 'installed'), (New-Probe 'hardened' 'harden'))
    $null = Test-Outcome $first 'refused' 'failed' 'service_account_refused'
    $null = Test-Outcome $first 'failed' 'rolled_back'
    $left = Get-Member2 (Get-Json $first 'taken-back') 'services'
    Add-Check 'taken-back/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
    Add-Check 'taken-back/the right to log on is gone' ((Get-Member2 (Get-Json $first 'taken-back') 'logonRight') -eq $false)
    $null = Test-Outcome $first 'install' 'installed'
    $mine = @{ state = 'Running'; account = '.\TigerSetupSvc' }
    $null = Test-Service $first 'installed' $server $mine
    Add-Check 'installed/the account may log on as a service' ((Get-Member2 (Get-Json $first 'installed') 'logonRight') -eq $true)
    $hardened = Get-Member2 (Get-Member2 (Get-Json $first 'hardened') 'services') $server

    $second = Invoke-Job -Name 'administrator-upgrade' -Commands @(
        (New-Setup 'upgrade' '1.1.0'), (New-Probe 'upgraded'), (New-Setup 'inspect' '1.1.0' 'inspect'),
        (New-Setup 'broken' '1.2.0'), (New-Probe 'rolled-back'),
        (New-Setup 'given-back' '1.1.0' 'repair' @('--service', $server, 'recovery', 'default')), (New-Probe 'after'),
        (New-Setup 'uninstall' '1.1.0' 'uninstall'), (New-Probe 'gone'))
    $null = Test-Outcome $second 'upgrade' 'installed'
    $kept = $mine + @{ dependsOn = 'Winmgmt'; onErrorExit = 1; recoveryActions = 2; description = 'Ask the server team first'; access = Get-Member2 $hardened 'access' }
    Add-Check 'hardened/the access rules were changed' ((Get-Member2 $hardened 'access') -like '*S-1-5-32-547*' -or (Get-Member2 $hardened 'access') -like '*;;;PU)*') (Get-Member2 $hardened 'access')
    $null = Test-Service $second 'upgraded' $server ($kept + @{ command = '*--start-seconds 8*' })
    $settings = @(@(Get-Member2 (Get-Member2 (Get-Json $second 'inspect') 'owned') 'services') | Where-Object { $_.name -eq $server } | ForEach-Object { $_.administrator_settings }) -join ','
    Add-Check 'inspect/names what is the administrators' ($settings -eq 'account,recovery,description') $settings
    $null = Test-Outcome $second 'broken' 'rolled_back' 'service_start_failed'
    $null = Test-Service $second 'rolled-back' $server $kept
    $document = Test-Outcome $second 'given-back' 'installed'
    Add-Check 'given-back/says so' ((Get-Codes $document) -contains 'service_setting_reset') ((Get-Codes $document) -join ',')
    $null = Test-Service $second 'after' $server ($mine + @{ recoveryActions = 3; onErrorExit = 0; dependsOn = 'Winmgmt' })
    $null = Test-Outcome $second 'uninstall' 'uninstalled'
    $left = Get-Member2 (Get-Json $second 'gone') 'services'
    Add-Check 'gone/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
}

function Invoke-MigrateRow {
    param([string] $Old, [string] $Version, [string] $OldName, [string] $Change, [string[]] $Silent, [hashtable] $Expected)
    $run = Invoke-Job -Name "migrate-$Old" -First -Logs @("$stage\migrate.log") -Commands @(
        @{ name = 'old'; executable = $guest[$Old]; arguments = $Silent; timeoutSeconds = 300 }, (New-Probe 'before'), (New-Probe 'changed' $Change),
        (New-Setup 'failed' $Version -More @('--fault', 'before_commit:fail')), (New-Probe 'between'),
        (New-Setup 'migrate' $Version), (New-Probe 'migrated'), (New-Setup 'verify' $Version 'verify'),
        (New-Setup 'uninstall' $Version 'uninstall'), (New-Probe 'gone'))
    $null = Test-Service $run 'before' $OldName @{ state = 'Running'; start = 'Auto'; account = 'LocalSystem' }
    # The old installer's part cannot be taken back; what it had is kept for
    # the next run.
    $null = Test-Outcome $run 'failed' 'rolled_back'
    $left = Get-Member2 (Get-Json $run 'between') 'services'
    Add-Check 'between/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
    Add-Check 'between/the old installation is gone' ((Get-Member2 (Get-Json $run 'between') 'oldInstallation') -eq $false)
    $null = Test-Outcome $run 'migrate' 'installed'
    $null = Test-Service $run 'migrated' $server ($Expected + @{ account = "NT SERVICE\$server"; displayName = 'TigerSetup test server' })
    $null = Test-Service $run 'migrated' $worker @{ state = 'Running' }
    Add-Check 'verify/ok' ([string] (Get-Member2 (Get-Json $run 'verify') 'status') -eq 'ok') ((Get-Codes (Get-Json $run 'verify')) -join ',')
    $null = Test-Outcome $run 'uninstall' 'uninstalled'
    $left = Get-Member2 (Get-Json $run 'gone') 'services'
    Add-Check 'gone/no service left' ($null -ne $left -and @($left.PSObject.Properties).Count -eq 0) ($left | ConvertTo-Json -Compress)
}

function Invoke-PowerOffRow {
    param([string] $Row, [string] $Fault, [string] $RecoverWith, [string] $Direction)
    $prepare = Invoke-Job -Name "$Row-prepare" -First -Commands @((New-Setup 'install' '1.0.0'), (New-Probe 'installed'))
    $null = Test-Outcome $prepare 'install' 'installed'
    $signal = "$stage\boundary-$Row.signal"
    $specPath = New-TigerSetupRecoverySpec -Name "svc-$Row" -DisplayName 'TigerSetupTestService' -InstallRoot '%ProgramFiles%\TigerSetupTestService' `
        -InstallerPath $installers['1.1.0'] -InstallerArguments @('install', '--quiet', '--scope', 'machine', '--fault', $Fault, '--fault-signal', $signal) `
        -Method 'powerOff' -Trigger @{ kind = 'signal'; path = $signal; timeoutSeconds = 300 } -StatePaths @('%ProgramData%\TigerSetup\IT-Tiger.TigerSetupTestService') `
        -RecoveryCommand 'path' -RecoveryPath $guestProbeRunner -RecoveryArguments @('/c', "$stage\recover-$Row.cmd") `
        -RecoveryTimeoutMinutes 10 -ExpectInstallRootExists $true -OutputPath (Join-Path $ResultsRoot "specs\$Row.json")
    # The recovery reads the services before it runs the installer, so what
    # Windows did with them at boot is on record.
    $installer = $(if ($RecoverWith -eq '1.1.0') { "$recoveryStage\$(Split-Path -Leaf $installers['1.1.0'])" } else { $guest[$RecoverWith] })
    $script = "@powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$guestProbe`" -Do wait > `"$stage\at-boot.json`"`r`n" +
        "@`"$installer`" install --quiet --json --scope machine --log `"$stage\recovery.log`" > `"$stage\recovery.json`"`r`n"
    $null = Invoke-Job -Name "$Row-script" -Commands @(
        @{ name = 'write'; executable = 'powershell.exe'; timeoutSeconds = 60; arguments = @('-NoProfile', '-Command',
                "[IO.File]::WriteAllBytes('$stage\recover-$Row.cmd', [Convert]::FromBase64String('$([Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes($script)))'))") })
    $policy = Get-TigerSetupRowStepPolicy
    $recovery = Invoke-TigerWinLabEntryPoint -LabRoot $labRoot -EntryPoint 'Invoke-TigerWinLabRecoveryScenario.ps1' `
        -Parameters (@{ SpecPath = $specPath; Baseline = $Baseline } + $policy) `
        -ResultPath (Join-Path $ResultsRoot "runs\$Row-recovery.json") -OutputRoot $labOutputRoot -TimeoutMinutes $ScenarioTimeoutMinutes
    foreach ($check in ConvertTo-TigerSetupFlattenedChecks -Prefix 'recovery' -LabRun $recovery) { $script:checks.Add($check) }
    if ($recovery.status -ne 'OK') { throw "The recovery scenario ended $($recovery.status)." }
    $read = Invoke-Job -Name "$Row-read" -Logs @("$stage\recovery.log") -Commands @(
        @{ name = 'at-boot'; executable = 'cmd.exe'; arguments = @('/c', 'type', "$stage\at-boot.json"); timeoutSeconds = 30 },
        @{ name = 'recovered'; executable = 'cmd.exe'; arguments = @('/c', 'type', "$stage\recovery.json"); timeoutSeconds = 30 },
        (New-Setup 'verify' $RecoverWith 'verify'), (New-Probe 'after'))
    $document = Get-Json $read 'recovered'
    $actual = [string] (Get-Member2 (Get-Member2 $document 'recovery') 'direction')
    Add-Check "recovered/$Direction" ($actual -eq $Direction) "direction=$actual outcome=$(Get-Member2 $document 'outcome') findings=$((Get-Codes $document) -join ',')"
    Add-Check 'verify/ok' ([string] (Get-Member2 (Get-Json $read 'verify') 'status') -eq 'ok') ((Get-Codes (Get-Json $read 'verify')) -join ',')
    $null = Test-Service $read 'after' $server ($automatic + @{ description = "Serves $RecoverWith" })
    $null = Test-Service $read 'after' $worker @{ state = 'Running'; start = 'Auto'; delayed = $true }
    $read
}
$guestProbeRunner = 'C:\Windows\System32\cmd.exe'

if ([string]::IsNullOrWhiteSpace($SessionId)) { $SessionId = 'tigersetup-services-' + [DateTimeOffset]::Now.ToString('yyyyMMdd-HHmmss') }
$null = Enter-TigerSetupLabSession -LabRoot $labRoot -SessionId $SessionId -Description "TigerSetup service rows: $($Rows -join ', ')" `
    -ResultPath (Join-Path $ResultsRoot 'session-open.json')
Write-Host "Lab session $SessionId"
$failed = $false
try {
    foreach ($row in $Rows) {
        Write-Host ''; Write-Host "### $row"
        $script:checks = [System.Collections.Generic.List[object]]::new()
        try {
            switch ($row) {
                'cycle' { Invoke-CycleRow }
                'adopt' { Invoke-AdoptRow }
                'administrator' { Invoke-AdministratorRow }
                'migrate-nsis' {
                    Invoke-MigrateRow -Old 'nsis' -Version '1.3.0' -OldName 'TigerSetupOldServer' -Change 'old-arguments' -Silent @('/S') `
                        -Expected @{ state = 'Running'; start = 'Auto'; environment = 'TIGER=1'; recoveryActions = 3; command = '*TigerSetupTestService\bin\server.exe" --service TigerSetupOldServer*--start-seconds 1' }
                }
                'migrate-inno' {
                    # The worker depends on the server and starts it.
                    Invoke-MigrateRow -Old 'inno' -Version '1.4.0' -OldName $server -Change 'old-start' -Silent @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') `
                        -Expected @{ state = 'Running'; start = 'Manual'; recoveryActions = 1; command = '*TigerSetupTestService\bin\server.exe" --service TigerSetupTestServer*--stop-seconds 1' }
                }
                'poweroff-held' {
                    # Operations 1 and 2 hold the worker and the server.
                    $read = Invoke-PowerOffRow -Row $row -Fault 'after_applied@2:hold:60' -RecoverWith '1.1.0' -Direction 'forward'
                    $null = Test-Service $read 'at-boot' $server @{ state = 'Stopped'; start = 'Manual'; recoveryActions = 0 }
                    $null = Test-Service $read 'at-boot' $worker @{ state = 'Stopped'; start = 'Manual' }
                }
                'poweroff-released' {
                    $read = Invoke-PowerOffRow -Row $row -Fault 'before_commit:hold:60' -RecoverWith '1.0.0' -Direction 'rollback'
                    $null = Test-Service $read 'at-boot' $server @{ start = 'Auto'; description = 'Serves 1.1.0' }
                    Add-Check 'at-boot/Windows started the new version' ((Get-StartCount (Get-ServiceLog $read 'at-boot' 'server')) -eq 3) ((Get-ServiceLog $read 'at-boot' 'server') -join ' | ')
                }
            }
        }
        catch {
            Add-Check "$row/ran" $false "$($_.Exception.Message) at $($_.InvocationInfo.ScriptLineNumber)"
        }
        $result = Write-TigerSetupRowResult -Row $row -Checks $script:checks.ToArray() -OutputPath (Join-Path $ResultsRoot "$row.json") -Environment $script:environment `
            -Evidence @{ installers = $installers }
        if ($result.status -eq 'FAIL') { $failed = $true }
    }
}
finally {
    $null = Exit-TigerSetupLabSession -LabRoot $labRoot -SessionId $SessionId -ResultPath (Join-Path $ResultsRoot 'session-close.json')
}
if ($failed) { exit 1 }
exit 0
