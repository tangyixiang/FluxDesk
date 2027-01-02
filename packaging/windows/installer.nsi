; FluxDesk Windows NSIS Installer (System-wide with unattended FluxDeskService)
Unicode True
!include "MUI2.nsh"

!define APP_NAME "FluxDesk"
!define APP_PUBLISHER "FluxDesk"
!define APP_URL "https://fluxdesk.io"
!define APP_EXE "fluxdesk-gpui.exe"
!define APP_CLI "fluxdesk-cli.exe"
!ifndef APP_VERSION
  !define APP_VERSION "1.0.0"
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
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString MSG_UNINSTALL_OLD ${LANG_SIMPCHINESE} "检测到已安装 ${APP_NAME}，是否先卸载旧版本再继续安装？"
LangString MSG_UNINSTALL_OLD ${LANG_ENGLISH} "${APP_NAME} is already installed. Uninstall the previous version before continuing?"
LangString MSG_UNINSTALL_OLD_VER ${LANG_SIMPCHINESE} "检测到已安装 ${APP_NAME} $R1，是否先卸载旧版本再继续安装？"
LangString MSG_UNINSTALL_OLD_VER ${LANG_ENGLISH} "${APP_NAME} $R1 is already installed. Uninstall the previous version before continuing?"

Function .onInit
  SetRegView 64
  ReadRegStr $R0 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString"
  ReadRegStr $R1 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion"
  ReadRegStr $R2 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation"
  StrCmp $R0 "" 0 found_existing

  ; Fallback check for legacy 32-bit registry view written by older installers.
  SetRegView 32
  ReadRegStr $R0 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString"
  ReadRegStr $R1 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion"
  ReadRegStr $R2 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation"
  SetRegView 64
  StrCmp $R0 "" done

  found_existing:
  StrCmp $R1 "" 0 has_ver
    MessageBox MB_ICONQUESTION|MB_YESNO|MB_DEFBUTTON1 "$(MSG_UNINSTALL_OLD)" IDYES do_uninstall
    Abort
  has_ver:
    MessageBox MB_ICONQUESTION|MB_YESNO|MB_DEFBUTTON1 "$(MSG_UNINSTALL_OLD_VER)" IDYES do_uninstall
    Abort

  do_uninstall:
    nsExec::ExecToLog 'sc stop FluxDeskService'
    nsExec::ExecToLog 'taskkill /F /T /IM ${APP_EXE}'
    nsExec::ExecToLog 'taskkill /F /IM ${APP_CLI}'
    nsExec::ExecToLog 'taskkill /F /IM easytier-core.exe'
    StrCmp $R2 "" uninstall_no_dir
      ExecWait '$R0 /S _?=$R2'
      Delete "$R2\Uninstall.exe"
      RMDir /r "$R2\logs"
      RMDir "$R2"
      Goto done
    uninstall_no_dir:
      ExecWait '$R0 /S'
  done:
FunctionEnd

Section "FluxDesk Core" SecCore
  SetRegView 64
  SetShellVarContext all

  ; Stop any running GUI instance, sidecars, and background FluxDeskService to release file locks.
  nsExec::ExecToLog 'sc stop FluxDeskService'
  nsExec::ExecToLog 'taskkill /F /T /IM ${APP_EXE}'
  nsExec::ExecToLog 'taskkill /F /IM ${APP_CLI}'
  nsExec::ExecToLog 'taskkill /F /IM easytier-core.exe'
  Sleep 1500

  ; Prepare shared ProgramData directories with least-privilege ACLs:
  ; - data (logs, transfers, clipboard, codec cache): Users modify access.
  ; - config & data\runtime: SYSTEM/Administrators full control, standard Users read-only
  ;   (blocks low-privilege tampering with config.toml, secrets.json, or EasyTier sidecar).
  ; Note: Never combine /inheritance:r + (OI)(CI) with /T on files, as Windows icacls fails
  ; to apply (OI)(CI) directly to files after stripping inheritance. Always set directory DACL
  ; without /T, then reset children to inherit cleanly (with takeown to heal prior bad ACLs).
  CreateDirectory "$APPDATA\${APP_NAME}"
  CreateDirectory "$APPDATA\${APP_NAME}\config"
  CreateDirectory "$APPDATA\${APP_NAME}\data"
  CreateDirectory "$APPDATA\${APP_NAME}\data\logs"
  CreateDirectory "$APPDATA\${APP_NAME}\data\runtime"
  CreateDirectory "$APPDATA\${APP_NAME}\data\transfers"
  CreateDirectory "$APPDATA\${APP_NAME}\data\transfers\clipboard"
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\data" /grant *S-1-5-32-545:(OI)(CI)M /C'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\data\logs" /grant *S-1-5-32-545:(OI)(CI)M /C'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\data\transfers" /grant *S-1-5-32-545:(OI)(CI)M /C'
  nsExec::ExecToLog 'takeown /F "$APPDATA\${APP_NAME}\config" /A /R /D Y'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\config" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F /grant:r *S-1-5-32-544:(OI)(CI)F /grant:r *S-1-5-32-545:(OI)(CI)RX /C'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\config\*" /reset /T /C'
  nsExec::ExecToLog 'takeown /F "$APPDATA\${APP_NAME}\data\runtime" /A /R /D Y'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\data\runtime" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F /grant:r *S-1-5-32-544:(OI)(CI)F /grant:r *S-1-5-32-545:(OI)(CI)RX /C'
  nsExec::ExecToLog 'icacls "$APPDATA\${APP_NAME}\data\runtime\*" /reset /T /C'

  SetOutPath "$INSTDIR"
  File "${DIST_DIR}\${APP_EXE}"
  File "${DIST_DIR}\${APP_CLI}"
  File "${DIST_DIR}\LICENSE"
  File "${DIST_DIR}\THIRD_PARTY_LICENSES.txt"
  File /nonfatal "${DIST_DIR}\*.dll"

  SetOutPath "$INSTDIR\runtime\easytier"
  File /r "${DIST_DIR}\runtime\easytier\*.*"

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Remove legacy 32-bit uninstall entry if present, then write 64-bit uninstall entry.
  SetRegView 32
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
  SetRegView 64
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoRepair" 1

  ; Windows Firewall allow rules for FluxDesk media/control and EasyTier
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="FluxDesk"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="FluxDesk EasyTier"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="FluxDesk" dir=in action=allow program="$INSTDIR\${APP_EXE}" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="FluxDesk EasyTier" dir=in action=allow program="$INSTDIR\runtime\easytier\easytier-core.exe" enable=yes profile=any'

  ; Register and start unattended LocalSystem FluxDeskService (boot autostart, lock screen, UAC)
  nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --service-install'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --service-uninstall'
  nsExec::ExecToLog 'sc stop FluxDeskService'
  nsExec::ExecToLog 'sc delete FluxDeskService'
  nsExec::ExecToLog 'taskkill /F /T /IM ${APP_EXE}'
  nsExec::ExecToLog 'taskkill /F /IM ${APP_CLI}'
  nsExec::ExecToLog 'taskkill /F /IM easytier-core.exe'
  Sleep 1500

  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="FluxDesk"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="FluxDesk EasyTier"'

  ; Clean both all-users and legacy per-user shortcuts.
  SetShellVarContext all
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  SetShellVarContext current
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${APP_CLI}"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD_PARTY_LICENSES.txt"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\runtime"
  RMDir /r "$INSTDIR\logs"
  RMDir "$INSTDIR"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${APP_NAME}"
  SetRegView 32
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
  SetRegView 64
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
SectionEnd
