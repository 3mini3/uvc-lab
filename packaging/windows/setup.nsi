Unicode true
RequestExecutionLevel user
!include "x64.nsh"
Name "UVC Lab"
Icon "..\..\assets\uvc-lab.ico"
UninstallIcon "..\..\assets\uvc-lab.ico"
OutFile "..\..\target\UVC-Lab-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\UVC Lab"
SetCompressor /SOLID lzma
!define UNKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\UVCLab"
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles
Function .onInit
  StrCpy $INSTDIR "$LOCALAPPDATA\Programs\UVC Lab"
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "UVC Lab requires x64 Windows."
    Abort
  ${EndIf}
  IfFileExists "$INSTDIR\uvc-lab.exe" 0 ready
  IfFileExists "$INSTDIR\uvclab-uninstall.exe" ready
  MessageBox MB_ICONSTOP "Another app is installed in this folder. Setup will not overwrite it."
  Abort
  ready:
  MessageBox MB_OKCANCEL "Install UVC Lab for this user in $INSTDIR? Close UVC Lab first. No drivers or AI models will be installed." IDOK +2
  Abort
FunctionEnd
Section
  SetShellVarContext current
  CreateDirectory "$PROFILE\UVC Lab"
  SetOutPath "$INSTDIR"
  File /oname=uvc-lab.exe "${CORE_EXE}"
  File /oname=LICENSE.txt "..\..\LICENSE"
  File "..\..\THIRD_PARTY_NOTICES.txt"
  File "UVC-Lab-Guide.txt"
  File "Check-AI.ps1"
  WriteUninstaller "$INSTDIR\uvclab-uninstall.exe"
  CreateDirectory "$SMPROGRAMS\UVC Lab"
  CreateShortcut "$SMPROGRAMS\UVC Lab\UVC Lab.lnk" "$INSTDIR\uvc-lab.exe"
  CreateShortcut "$SMPROGRAMS\UVC Lab\Setup guide.lnk" "$INSTDIR\UVC-Lab-Guide.txt"
  WriteRegStr HKCU "${UNKEY}" "DisplayName" "UVC Lab"
  WriteRegStr HKCU "${UNKEY}" "DisplayVersion" "1.0.0"
  WriteRegStr HKCU "${UNKEY}" "UninstallString" '"$INSTDIR\uvclab-uninstall.exe"'
  WriteRegStr HKCU "${UNKEY}" "DisplayIcon" "$INSTDIR\uvc-lab.exe"
SectionEnd
Section "Uninstall"
  SetShellVarContext current
  StrCpy $INSTDIR "$LOCALAPPDATA\Programs\UVC Lab"
  ClearErrors
  Delete "$INSTDIR\uvc-lab.exe"
  IfErrors 0 +3
  MessageBox MB_ICONSTOP "Close UVC Lab and retry."
  Abort
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.txt"
  Delete "$INSTDIR\Check-AI.ps1"
  Delete "$INSTDIR\UVC-Lab-Guide.txt"
  Delete "$INSTDIR\uvclab-uninstall.exe"
  Delete "$SMPROGRAMS\UVC Lab\UVC Lab.lnk"
  Delete "$SMPROGRAMS\UVC Lab\Setup guide.lnk"
  RMDir "$SMPROGRAMS\UVC Lab"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNKEY}"
SectionEnd
