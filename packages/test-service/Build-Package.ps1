<#
    .SYNOPSIS
    Builds the TigerSetupTestService installers the Windows-service lab rows
    install.

    .DESCRIPTION
    0.9.0  the product before it declared its services, which a script then
           registers;
    1.0.0  the two services, the server taking 8 seconds to stop;
    1.1.0  another server program that also takes 8 seconds to start;
    1.2.0  a server that crashes as it starts;
    1.3.0  the two services, replacing the installation NSIS made
           (legacy\old.nsi), whose service has another name;
    1.4.0  the same for the one Inno Setup made (legacy\old.iss).

    The two old installers are built with the installed compilers, so what is
    migrated is what those tools really leave on a machine.

    The programs are the release build's TigerSetupTestAction.exe, with the
    version appended so that every version replaces the files. A lab row
    measures the engine embedded in the installer, so the release binaries
    must be built first.

    .EXAMPLE
    pwsh -File packages\test-service\Build-Package.ps1
#>
#Requires -Version 7.0
[CmdletBinding()]
param(
    # The release directory holding the built binaries; defaults to this
    # workspace's release target.
    [string] $ReleaseDirectory,
    # Where the installers go; defaults to artifacts\test-service.
    [string] $OutputDirectory,
    # Iteration-loop build: skip the compression search. Not for acceptance.
    [switch] $Fast,
    [string] $MakeNsis = (Join-Path ${env:ProgramFiles(x86)} 'NSIS\makensis.exe'),
    [string] $InnoCompiler = (Join-Path $env:ProgramFiles 'Inno Setup 7\ISCC.exe')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$packageRoot = $PSScriptRoot
$repoRoot = Split-Path -Parent (Split-Path -Parent $packageRoot)
if ([string]::IsNullOrWhiteSpace($ReleaseDirectory)) { $ReleaseDirectory = Join-Path $repoRoot 'target\x86_64-pc-windows-msvc\release' }
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) { $OutputDirectory = Join-Path $repoRoot 'artifacts\test-service' }
$builder = Join-Path $ReleaseDirectory 'tiger-setup.exe'
$program = Join-Path $ReleaseDirectory 'TigerSetupTestAction.exe'
foreach ($binary in @($builder, $program)) {
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) { throw "The release binary $binary is missing; run cargo build --release." }
}
foreach ($compiler in @($MakeNsis, $InnoCompiler)) {
    if (-not (Test-Path -LiteralPath $compiler -PathType Leaf)) { throw "The compiler $compiler of an old installer is missing." }
}

$template = [System.IO.File]::ReadAllText((Join-Path $packageRoot 'TigerSetup.toml'))
$bytes = [System.IO.File]::ReadAllBytes($program)
$null = New-Item -ItemType Directory -Path $OutputDirectory -Force
$versions = [ordered]@{
    '0.9.0' = $null
    '1.0.0' = '"--stop-seconds", "8"'
    '1.1.0' = '"--stop-seconds", "8", "--start-seconds", "8"'
    '1.2.0' = '"--crash-after", "0"'
    '1.3.0' = '"--stop-seconds", "1"'
    '1.4.0' = '"--stop-seconds", "1"'
}
# What each old installer registered: only what differs from it is somebody's
# choice.
$log = 'C:\\ProgramData\\TigerSetupServiceTest\\server.log'
$migrations = @{
    '1.3.0' = @{ type = 'nsis'; key = 'TigerSetupOldService'; service = 'TigerSetupOldServer' }
    '1.4.0' = @{ type = 'inno'; key = 'TigerSetupOldInnoService_is1'; service = 'TigerSetupTestServer' }
}
foreach ($version in $versions.Keys) {
    $work = Join-Path $packageRoot 'stage'
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    $bin = Join-Path $work 'stage\bin'
    $null = New-Item -ItemType Directory -Path $bin -Force
    foreach ($name in @('server.exe', 'worker.exe')) {
        [System.IO.File]::WriteAllBytes((Join-Path $bin $name), $bytes + [System.Text.Encoding]::ASCII.GetBytes("$name $version"))
    }
    $text = $(if ($null -eq $versions[$version]) { $template.Substring(0, $template.IndexOf('#services')) } else { $template.Replace('@SERVER@', $versions[$version]) })
    if ($migrations.ContainsKey($version)) {
        $old = $migrations[$version]
        $text = $text.Replace('#replaces', "replaces = { name = `"$($old.service)`", account = `"local-system`", start = `"automatic`", arguments = [`"--service`", `"$($old.service)`", `"--log`", `"$log`"] }").
            Replace('#legacy', "[legacy]`ninstaller_type = `"$($old.type)`"`nregistration_key = `"$($old.key)`"")
    }
    $manifest = Join-Path $work 'TigerSetup.toml'
    [System.IO.File]::WriteAllText($manifest, $text.Replace('@VERSION@', $version))
    $arguments = @('build', $manifest, '--output', $OutputDirectory)
    if ($Fast) { $arguments += '--fast' }
    Write-Host "Building TigerSetupTestService $version..."
    & $builder @arguments
    if ($LASTEXITCODE -ne 0) { throw "tiger-setup build failed ($LASTEXITCODE)." }
}

Write-Host 'Building the installers they replace...'
$oldServer = Join-Path $packageRoot 'stage\old-server.exe'
[System.IO.File]::WriteAllBytes($oldServer, $bytes + [System.Text.Encoding]::ASCII.GetBytes('old'))
& $MakeNsis /V2 "/DOUTPUT=$(Join-Path $OutputDirectory 'TigerSetupOldService-nsis.exe')" "/DPROGRAM=$oldServer" (Join-Path $packageRoot 'legacy\old.nsi')
if ($LASTEXITCODE -ne 0) { throw "makensis failed ($LASTEXITCODE)." }
& $InnoCompiler /Qp "/DOutputDir=$OutputDirectory" '/DOutputName=TigerSetupOldService-inno' "/DProgram=$oldServer" (Join-Path $packageRoot 'legacy\old.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC failed ($LASTEXITCODE)." }
