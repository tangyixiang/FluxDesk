; FluxDesk Windows NSIS Installer (System-wide with unattended FluxDeskService)
!include "MUI2.nsh"

!define APP_NAME "FluxDesk"
!define APP_EXE "fluxdesk-gpui.exe"
!define APP_CLI "fluxdesk-cli.exe"
!ifndef APP_VERSION
  !define APP_VERSION "0.4.1"
!endif
!ifndef DIST_DIR
  !define DIST_DIR "..\..\dist\windows\FluxDesk"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\..\dist\windows\FluxDesk-Setup-x64.exe"
!endif

Name "${APP_NAME} ${APP_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$PROGRAMFILES64\${APP_NAME}"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!define MUI_ABORTWARNING
!define MUI_ICON "..\..\assets\icons\fluxdesk.ico"
!define MUI_UNICON "..\..\assets\icons\fluxdesk.ico"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "FluxDesk Core" SecCore
  ; Stop any running background FluxDeskService and wait for worker/EasyTier file locks to release.
  nsExec::ExecToLog 'sc stop FluxDeskService'
  Sleep 1500

  SetOutPath "$INSTDIR"
  File "${DIST_DIR}\${APP_EXE}"
  File "${DIST_DIR}\${APP_CLI}"
  File /nonfatal "${DIST_DIR}\*.dll"

  SetOutPath "$INSTDIR\runtime\easytier"
  File /r "${DIST_DIR}\runtime\easytier\*.*"

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoRepair" 1

  ; Windows Firewall allow rules for FluxDesk media/control and EasyTier
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="FluxDesk"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="FluxDesk" dir=in action=allow program="$INSTDIR\${APP_EXE}" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="FluxDesk EasyTier" dir=in action=allow program="$INSTDIR\runtime\easytier\easytier-core.exe" enable=yes profile=any'

  ; Register and start unattended LocalSystem FluxDeskService (boot autostart, lock screen, UAC)
  nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --service-install'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --service-uninstall'
  Sleep 1000

  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${APP_CLI}"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\runtime"
  RMDir "$INSTDIR"

  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
SectionEnd
