; The installer the product had before, made with Inno Setup: the service has
; the name the new package gives it. Build-Package.ps1 passes Program,
; OutputDir and OutputName.
[Setup]
AppId=TigerSetupOldInnoService
AppName=TigerSetup old service
AppVersion=0.5.0
DefaultDirName={commonpf64}\TigerSetupOldService
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename={#OutputName}
DisableProgramGroupPage=yes

[Files]
Source: "{#Program}"; DestDir: "{app}"; DestName: "server.exe"

[Run]
Filename: "{sys}\sc.exe"; Parameters: "create TigerSetupTestServer start= auto binPath= ""\""{app}\server.exe\"" --service TigerSetupTestServer --log \""C:\ProgramData\TigerSetupServiceTest\server.log\"""""; Flags: runhidden
Filename: "{sys}\net.exe"; Parameters: "start TigerSetupTestServer"; Flags: runhidden

[UninstallRun]
Filename: "{sys}\net.exe"; Parameters: "stop TigerSetupTestServer"; Flags: runhidden; RunOnceId: "stop"
Filename: "{sys}\sc.exe"; Parameters: "delete TigerSetupTestServer"; Flags: runhidden; RunOnceId: "delete"
