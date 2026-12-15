; NSIS installer for maxly-gpui (per-user install, no administrator rights needed).
; Built by .github/workflows/release.yml:
;   makensis /DAPP_VERSION=0.5.0 /DAPP_VERSION_4=0.5.0.0 /DAPP_SIZE_KB=... packaging\windows\maxly-gpui.nsi
; Expects maxly-gpui.exe, ffmpeg.exe, the notice files and README.md in dist\.

Unicode true

!ifndef APP_VERSION
  !define APP_VERSION "0.5.0"
!endif
!ifndef APP_VERSION_4
  !define APP_VERSION_4 "0.5.0.0"
!endif
!ifndef APP_SIZE_KB
  !define APP_SIZE_KB "0"
!endif

!define APP_NAME "maxly-gpui"
!define APP_PUBLISHER "maxly-gpui"
!define APP_URL "https://github.com/fighxy/maxly-gpui"
!define APP_EXE "maxly-gpui.exe"
; makensis compiles with the script's directory as the working directory.
!define DIST_DIR "..\..\dist"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"

Name "${APP_NAME} ${APP_VERSION}"
Caption "${APP_NAME} ${APP_VERSION}"
BrandingText "${APP_NAME} ${APP_VERSION}"
OutFile "..\..\${APP_NAME}-${APP_VERSION}-x86_64-pc-windows-msvc-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "Software\${APP_NAME}" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

VIProductVersion "${APP_VERSION_4}"
VIAddVersionKey /LANG=1033 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} installer"
VIAddVersionKey /LANG=1033 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "${APP_URL}"

!include "MUI2.nsh"

!define MUI_ICON "maxly-gpui.ico"
!define MUI_UNICON "maxly-gpui.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Запустить ${APP_NAME}"
!define MUI_FINISHPAGE_LINK "Страница проекта на GitHub"
!define MUI_FINISHPAGE_LINK_LOCATION "${APP_URL}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Russian"

Section "${APP_NAME}" SEC_APP
  SectionIn RO
  SetOutPath "$INSTDIR"
  SetOverwrite on
  File "${DIST_DIR}\${APP_EXE}"
  File "${DIST_DIR}\ffmpeg.exe"
  File "${DIST_DIR}\FFMPEG-NOTICE.md"
  File "${DIST_DIR}\COPYING.LGPLv3.txt"
  File "${DIST_DIR}\COPYING.GPLv3.txt"
  File "${DIST_DIR}\OFL-GolosText.txt"
  File "${DIST_DIR}\OFL-PTSans.txt"
  File "${DIST_DIR}\OFL-PTSerif.txt"
  File "${DIST_DIR}\README.md"
  File "maxly-gpui.ico"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\maxly-gpui.ico" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\Удалить ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\maxly-gpui.ico" 0
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\maxly-gpui.ico" 0

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\maxly-gpui.ico"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" ${APP_SIZE_KB}
  WriteRegStr HKCU "Software\${APP_NAME}" "InstallDir" "$INSTDIR"
SectionEnd

Section "Uninstall"
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Удалить ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\ffmpeg.exe"
  Delete "$INSTDIR\FFMPEG-NOTICE.md"
  Delete "$INSTDIR\COPYING.LGPLv3.txt"
  Delete "$INSTDIR\COPYING.GPLv3.txt"
  Delete "$INSTDIR\OFL-GolosText.txt"
  Delete "$INSTDIR\OFL-PTSans.txt"
  Delete "$INSTDIR\OFL-PTSerif.txt"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\maxly-gpui.ico"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "Software\${APP_NAME}"
SectionEnd
