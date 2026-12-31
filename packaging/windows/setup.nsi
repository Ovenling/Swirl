Unicode true
RequestExecutionLevel user
ManifestDPIAware true
SetCompressor /SOLID lzma
; Cover the shared code and assets in both GUI programs.
SetCompressorDictSize 64
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\ing.ovenl.swirl"
!define INSTALL_DIR "$LOCALAPPDATA\Programs\Swirl"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define BACKGROUND_COMMAND '"$INSTDIR\swirld.exe"'
!define RUN_NAME "Ovenling.Swirl"
!define SETTINGS_LINK "$SMPROGRAMS\Swirl Settings.lnk"
!define MENU "$SMPROGRAMS\Swirl"

Name "Swirl"
OutFile "${OUTPUT}"
InstallDir "${INSTALL_DIR}"
BrandingText "Ovenling"
!define MUI_ICON "swirl.ico"
!define MUI_UNICON "swirl.ico"
!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "$(DesktopLabel)"
!define MUI_FINISHPAGE_RUN_FUNCTION AddDesktopShortcut
!insertmacro MUI_PAGE_FINISH
!define MUI_UNCONFIRMPAGE
UninstPage custom un.ConfirmRemoval un.ReadRemoval
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Russian"
LangString DesktopLabel ${LANG_ENGLISH} "Add a shortcut to the desktop"
LangString DesktopLabel ${LANG_RUSSIAN} "Добавить ярлык на рабочий стол"

LangString DeleteDataWarning ${LANG_ENGLISH} "This deletes all menus, themes, shortcuts and settings in Swirl’s app folders. Files saved elsewhere are kept."
LangString DeleteDataWarning ${LANG_RUSSIAN} "Будут удалены все меню, темы, сочетания клавиш и настройки из папок Swirl. Файлы в других папках сохранятся."
!macro AppDataFolders
  !insertmacro DeleteAppFolder "$APPDATA" "ing.ovenl.swirl"
  !insertmacro DeleteAppFolder "$LOCALAPPDATA" "ing.ovenl.swirl"
!macroend
!include "uninstall-data.nsh"

VIProductVersion "${VERSION}.0"
VIFileVersion "${VERSION}.0"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "Swirl"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "Ovenling"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "Swirl Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Copyright (c) 2026 Yan Li"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${VERSION}"

; A running instance must finish saving before its files can be replaced.
!macro CheckFile FILE
  ${If} ${FileExists} "$INSTDIR\${FILE}"
    ${Do}
      ClearErrors
      FileOpen $0 "$INSTDIR\${FILE}" a
      ${IfNot} ${Errors}
        FileClose $0
        ${ExitDo}
      ${EndIf}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Close Swirl Settings and stop the running menu with swirl.exe quit before continuing." /SD IDCANCEL IDRETRY +3
      SetErrorLevel 2
      Abort
    ${Loop}
  ${EndIf}
!macroend

!macro CheckPayload
  !insertmacro CheckFile "swirl.exe"
  !insertmacro CheckFile "swirl-launcher.exe"
  !insertmacro CheckFile "swirld.exe"
  !insertmacro CheckFile "swirl-editor.exe"
  !insertmacro CheckFile "swirl_gui.dll"
!macroend

; Preserve pre-existing shortcuts and ones the user replaces after setup.
!macro Shortcut KEY PATH TARGET ARGS
  ${IfNot} ${FileExists} "${PATH}"
    ClearErrors
    CreateShortcut "${PATH}" "$INSTDIR\${TARGET}" "${ARGS}"
    ${IfNot} ${Errors}
      GetFileTime "${PATH}" $0 $1
      WriteRegStr HKCU "${UNINSTALL_KEY}" "${KEY}" "$0.$1"
    ${EndIf}
  ${EndIf}
!macroend

!macro RemoveShortcut KEY PATH
  ${If} ${FileExists} "${PATH}"
    ReadRegStr $2 HKCU "${UNINSTALL_KEY}" "${KEY}"
    GetFileTime "${PATH}" $0 $1
    ${If} $2 == "$0.$1"
      Delete "${PATH}"
    ${EndIf}
  ${EndIf}
!macroend

Section "Swirl" Application
  !insertmacro CheckPayload
  SetOutPath "$INSTDIR"
  File "${BIN}/swirl.exe"
  File "${BIN}/swirl-launcher.exe"
  File "${BIN}/swirld.exe"
  File "${BIN}/swirl-editor.exe"
  File "${BIN}/swirl_gui.dll"
  File "../../LICENSE"
  File "${NOTICES}"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Swirl"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "Ovenling"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\swirl-launcher.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ; Retire only links whose ownership timestamps still match.
  !insertmacro RemoveShortcut "DesktopShortcut" "$DESKTOP\Swirl.lnk"
  !insertmacro RemoveShortcut "StartShortcut" "${MENU}\Swirl.lnk"
  !insertmacro RemoveShortcut "EditorShortcut" "${MENU}\Swirl Editor.lnk"
  !insertmacro RemoveShortcut "StopShortcut" "${MENU}\Stop Swirl.lnk"
  RMDir "${MENU}"
  !insertmacro Shortcut "SettingsLink" "${SETTINGS_LINK}" "swirl-editor.exe" ""
  ClearErrors
  WriteRegStr HKCU "${RUN_KEY}" "${RUN_NAME}" '${BACKGROUND_COMMAND}'
  ${If} ${Errors}
    MessageBox MB_ICONEXCLAMATION "Could not enable automatic startup." /SD IDOK
    SetErrorLevel 3
  ${EndIf}
  ${If} ${Silent}
    Call AddDesktopShortcut
  ${Else}
    ; Run registration only applies at the next sign-in.
    ClearErrors
    Exec '${BACKGROUND_COMMAND}'
    ${If} ${Errors}
      MessageBox MB_ICONEXCLAMATION "Could not start Swirl in the background. Sign out and back in to retry."
      SetErrorLevel 3
    ${EndIf}
  ${EndIf}
SectionEnd

Function AddDesktopShortcut
  !insertmacro Shortcut "DesktopShortcut" "$DESKTOP\Swirl.lnk" "swirl-editor.exe" ""
FunctionEnd

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Swirl requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  SetShellVarContext current
  SetRegView 64
  StrCpy $INSTDIR "${INSTALL_DIR}"
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $0 == "$INSTDIR"
    Return
  ${EndIf}
  ${If} $0 != ""
  ${OrIf} ${FileExists} "$INSTDIR\*.*"
    MessageBox MB_ICONSTOP "A different installation or folder already exists. Move it before installing Swirl." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetShellVarContext current
  SetRegView 64
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $0 != "$INSTDIR"
  ${OrIf} $0 != "${INSTALL_DIR}"
    MessageBox MB_ICONSTOP "This installation does not belong to the current user." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
  !insertmacro CheckPayload
  Call un.RemoveAppData
  !insertmacro RemoveShortcut "DesktopShortcut" "$DESKTOP\Swirl.lnk"
  !insertmacro RemoveShortcut "SettingsLink" "${SETTINGS_LINK}"
  ReadRegStr $1 HKCU "${RUN_KEY}" "${RUN_NAME}"
  ${If} $1 == '${BACKGROUND_COMMAND}'
    DeleteRegValue HKCU "${RUN_KEY}" "${RUN_NAME}"
  ${EndIf}
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\swirl.exe"
  Delete "$INSTDIR\swirl-launcher.exe"
  Delete "$INSTDIR\swirld.exe"
  Delete "$INSTDIR\swirl-editor.exe"
  Delete "$INSTDIR\swirl_gui.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
