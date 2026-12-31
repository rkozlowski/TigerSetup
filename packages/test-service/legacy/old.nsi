; The installer the product had before, made with NSIS: a 32-bit program that
; installs a server for 64-bit Windows and registers its service with sc.exe,
; as such installers do. Build-Package.ps1 passes OUTPUT and PROGRAM.
Unicode true
Name "TigerSetup old service"
OutFile "${OUTPUT}"
InstallDir "$PROGRAMFILES64\TigerSetupOldService"
RequestExecutionLevel admin
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\TigerSetupOldService"

Section
  SetOutPath "$INSTDIR"
  File "/oname=server.exe" "${PROGRAM}"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKLM "${KEY}" "DisplayName" "TigerSetup old service"
  WriteRegStr HKLM "${KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  nsExec::Exec 'sc.exe create TigerSetupOldServer start= auto DisplayName= "Old server" binPath= "\"$INSTDIR\server.exe\" --service TigerSetupOldServer --log \"C:\ProgramData\TigerSetupServiceTest\server.log\""'
  nsExec::Exec 'net.exe start TigerSetupOldServer'
SectionEnd

Section "Uninstall"
  nsExec::Exec 'net.exe stop TigerSetupOldServer'
  nsExec::Exec 'sc.exe delete TigerSetupOldServer'
  Delete "$INSTDIR\server.exe"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "${KEY}"
SectionEnd
