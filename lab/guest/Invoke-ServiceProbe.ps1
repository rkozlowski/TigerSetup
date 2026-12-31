<#
    .SYNOPSIS
    Reads the test services of a machine as the Service Control Manager holds
    them, and the logs they wrote, as one JSON document — after doing what
    -Do names, if anything.

    .DESCRIPTION
    Runs in a TigerWinLab guest beside the installers
    (lab\Invoke-ServiceRows.ps1). -Do script-install registers the server the
    way an installer's own script would; -Do operator makes the choices an
    administrator might; -Do hold-open keeps a handle to the server open, as the
    Services console does, until ten seconds after the setup log -Until names
    says that a service is being waited for, or was started; -Do account
    makes a local account with a random password, which stays in the guest in
    password.txt beside this script, next to a wrong one in wrong.txt; -Do
    harden changes what administrators change in a server's service; -Do
    old-arguments and -Do old-start change the service of the installation to
    migrate; -Do
    reboot-recovery makes the server's failure restart the computer; -Do wait lets time pass in which a
    recovery action would act.
#>
[CmdletBinding()]
param(
    [ValidateSet('', 'script-install', 'operator', 'reboot-recovery', 'hold-open', 'wait', 'account', 'harden', 'old-arguments', 'old-start')] [string] $Do = '',
    [string] $Until = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$logs = Join-Path $env:ProgramData 'TigerSetupServiceTest'

switch ($Do) {
    'script-install' {
        $program = Join-Path $env:ProgramFiles 'TigerSetupTestService\bin\server.exe'
        $null = New-Service -Name TigerSetupTestServer -DisplayName 'Registered by a script' -StartupType Automatic `
            -BinaryPathName "`"$program`" --service TigerSetupTestServer --log `"$logs\adopted.log`""
        Start-Service TigerSetupTestServer
    }
    'operator' {
        & sc.exe config TigerSetupTestWorker start= demand | Out-Null
        & sc.exe failure TigerSetupTestWorker reset= 60 actions= restart/5000 | Out-Null
        Stop-Service TigerSetupTestWorker
    }
    'hold-open' {
        $hold = @'
$null = New-Item -ItemType Directory -Path (Split-Path -Parent '@HOLDING@') -Force
try {
    $api = Add-Type -Name Services -Namespace Hold -PassThru -MemberDefinition @"
[DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr OpenSCManagerW(string machine, string database, uint access);
[DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr OpenServiceW(IntPtr manager, string name, uint access);
"@
    # SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS: enough to keep a service listed.
    $service = $api::OpenServiceW($api::OpenSCManagerW([NullString]::Value, [NullString]::Value, 1), 'TigerSetupTestServer', 4)
    if ($service -eq [IntPtr]::Zero) { throw "OpenService: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
    Set-Content -LiteralPath '@HOLDING@' -Value "held by $PID"
}
catch { Set-Content -LiteralPath '@HOLDING@' -Value "failed: $_"; exit 1 }
$end = (Get-Date).AddMinutes(5)
while ((Get-Date) -lt $end) {
    if ((Test-Path -LiteralPath '@UNTIL@') -and (Select-String -Quiet -SimpleMatch -LiteralPath '@UNTIL@' -Pattern 'service_waited_for', 'service_started')) { break }
    Start-Sleep -Milliseconds 500
}
Start-Sleep 10
'@.Replace('@HOLDING@', "$logs\holding.txt").Replace('@UNTIL@', $Until)
        Start-Process powershell.exe -WindowStyle Hidden -ArgumentList '-NoProfile', '-EncodedCommand', ([Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($hold)))
        while (-not (Test-Path -LiteralPath "$logs\holding.txt")) { Start-Sleep -Milliseconds 200 }
        Start-Sleep -Milliseconds 200
        $held = Get-Content -LiteralPath "$logs\holding.txt" -Raw
        if ($held -notlike 'held by*') { throw "The server's handle: $held" }
    }
    # A recovery only a caller with the shutdown privilege in effect can write.
    'reboot-recovery' { & sc.exe failure TigerSetupTestServer reset= 60 reboot= 'server down' actions= reboot/600000 | Out-Null }
    'wait' { Start-Sleep 6 }
    'account' {
        $password = 'Ts1!' + [guid]::NewGuid().ToString('N')
        $null = New-LocalUser -Name TigerSetupSvc -Password (ConvertTo-SecureString $password -AsPlainText -Force) -PasswordNeverExpires
        [IO.File]::WriteAllText("$PSScriptRoot\password.txt", "$password`r`n")
        [IO.File]::WriteAllText("$PSScriptRoot\wrong.txt", 'not-the-password')
    }
    'harden' {
        & sc.exe config TigerSetupTestServer depend= Winmgmt | Out-Null
        & sc.exe failure TigerSetupTestServer reset= 60 actions= restart/300000/restart/300000 | Out-Null
        & sc.exe failureflag TigerSetupTestServer 1 | Out-Null
        & sc.exe description TigerSetupTestServer 'Ask the server team first' | Out-Null
        $access = (& sc.exe sdshow TigerSetupTestServer | Where-Object { $_ }) -join ''
        & sc.exe sdset TigerSetupTestServer $access.Replace('D:', 'D:(A;;LCRPWP;;;S-1-5-32-547)') | Out-Null
    }
    'old-arguments' {
        $path = (Get-CimInstance Win32_Service -Filter "Name='TigerSetupOldServer'").PathName
        $null = Set-ItemProperty -LiteralPath HKLM:\SYSTEM\CurrentControlSet\Services\TigerSetupOldServer -Name ImagePath -Value "$path --start-seconds 1"
        $null = New-ItemProperty -LiteralPath HKLM:\SYSTEM\CurrentControlSet\Services\TigerSetupOldServer -Name Environment -PropertyType MultiString -Value 'TIGER=1'
        Restart-Service TigerSetupOldServer
    }
    'old-start' {
        & sc.exe config TigerSetupTestServer start= demand | Out-Null
        & sc.exe failure TigerSetupTestServer reset= 60 actions= restart/300000 | Out-Null
        Stop-Service TigerSetupTestServer
    }
}

$rights = Join-Path $env:TEMP "rights-$PID.inf"
& secedit.exe /export /areas USER_RIGHTS /cfg $rights | Out-Null
$logon = @(Get-Content -LiteralPath $rights | Where-Object { $_ -like 'SeServiceLogonRight*' }) -join ''
Remove-Item -LiteralPath $rights -Force
$user = Get-LocalUser -Name TigerSetupSvc -ErrorAction SilentlyContinue

$services = [ordered]@{}
foreach ($name in @('TigerSetupTestServer', 'TigerSetupTestWorker', 'TigerSetupOldServer')) {
    $service = Get-CimInstance Win32_Service -Filter "Name='$name'"
    if ($null -eq $service) { continue }
    $key = Get-ItemProperty -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
    $failure = $(if ($null -ne $key.PSObject.Properties['FailureActions']) { ($key.FailureActions | ForEach-Object { $_.ToString('x2') }) -join '' } else { '' })
    $services[$name] = [ordered]@{
        state = [string] $service.State; processId = [int] $service.ProcessId; start = [string] $service.StartMode
        delayed = [bool] $service.DelayedAutoStart; account = [string] $service.StartName; command = [string] $service.PathName
        displayName = [string] $service.DisplayName; description = [string] $service.Description
        dependsOn = $(if ($null -ne $key.PSObject.Properties['DependOnService']) { @($key.DependOnService) -join ',' } else { '' })
        onErrorExit = $(if ($null -ne $key.PSObject.Properties['FailureActionsOnNonCrashFailures']) { [int] $key.FailureActionsOnNonCrashFailures } else { 0 })
        environment = $(if ($null -ne $key.PSObject.Properties['Environment']) { @($key.Environment) -join ',' } else { '' })
        access = [string] ((& sc.exe sdshow $name | Where-Object { $_ }) -join '')
        # The number of actions is the fourth DWORD of the structure.
        recoveryActions = $(if ($failure.Length -ge 32) { [Convert]::ToInt32($failure.Substring(24, 2), 16) } else { 0 })
    }
}
$written = [ordered]@{}
foreach ($file in @(Get-ChildItem -LiteralPath $logs -Filter *.log -ErrorAction SilentlyContinue)) {
    $written[$file.BaseName] = @(Get-Content -LiteralPath $file.FullName | ForEach-Object { [string] $_ })
}
[ordered]@{
    bootUtc = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('o')
    services = $services
    oldInstallation = [bool] (Test-Path -LiteralPath (Join-Path $env:ProgramFiles 'TigerSetupOldService'))
    logonRight = [bool] ($null -ne $user -and ($logon -like "*$($user.SID.Value)*" -or $logon -match '\bTigerSetupSvc\b'))
    logs = $written
} | ConvertTo-Json -Depth 5
