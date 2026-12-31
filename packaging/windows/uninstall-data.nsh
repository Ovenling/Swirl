; Single confirmation page. Only a checked box on this page authorizes deletion.
!include "nsDialogs.nsh"
Var RemoveDataCheck
Var RemoveData

LangString InstallFolder ${LANG_ENGLISH} "Installation folder"
LangString InstallFolder ${LANG_RUSSIAN} "Папка установки"
LangString DeleteDataLabel ${LANG_ENGLISH} "Also permanently delete all $(^Name) app data"
LangString DeleteDataLabel ${LANG_RUSSIAN} "Также безвозвратно удалить все данные $(^Name)"
LangString DeleteDataFailed ${LANG_ENGLISH} "Could not delete all $(^Name) data. Some files may already have been deleted. Close the app and try again."
LangString DeleteDataFailed ${LANG_RUSSIAN} "Не удалось удалить все данные $(^Name). Часть файлов уже могла быть удалена. Закройте приложение и повторите попытку."

Function un.ConfirmRemoval
  !insertmacro MUI_HEADER_TEXT "$(MUI_UNTEXT_CONFIRM_TITLE)" "$(MUI_UNTEXT_CONFIRM_SUBTITLE)"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    SetErrorLevel 5
    Quit
  ${EndIf}
  ${NSD_CreateLabel} 0 2u 100% 10u "$(InstallFolder)"
  Pop $0
  ${NSD_CreateText} 0 15u 100% 14u "$INSTDIR"
  Pop $0
  SendMessage $0 ${EM_SETREADONLY} 1 0
  ${NSD_CreateCheckBox} 0 45u 100% 22u "$(DeleteDataLabel)"
  Pop $RemoveDataCheck
  ${NSD_Uncheck} $RemoveDataCheck
  ${NSD_CreateLabel} 12u 67u 94% 62u "$(DeleteDataWarning)"
  Pop $0
  nsDialogs::Show
FunctionEnd

Function un.ReadRemoval
  ${NSD_GetState} $RemoveDataCheck $RemoveData
FunctionEnd

; Hold each directory without sharing delete access while walking its children.
; OPEN_REPARSE_POINT keeps junctions and symlinks separate from their targets.
Function un.DeleteEntry
  ; DELETE, share read/write, OPEN_EXISTING, BACKUP_SEMANTICS | OPEN_REPARSE_POINT.
  System::Call 'kernel32::CreateFileW(w r0, i 0x10000, i 3, p 0, i 3, i 0x02200000, p 0) p.r6 ?e'
  Pop $2
  ${If} $6 P= -1
    ${If} $2 != 2 ; file not found
    ${AndIf} $2 != 3 ; path not found
      SetErrors
    ${EndIf}
    Return
  ${EndIf}

  System::Call 'kernel32::GetFileAttributesW(w r0) i.r1'
  ${If} $1 == -1
    Goto failed
  ${ElseIf} $1 & 0x10 ; FILE_ATTRIBUTE_DIRECTORY
    ${IfNot} $1 & 0x400 ; FILE_ATTRIBUTE_REPARSE_POINT
      FindFirst $1 $2 "$0\*"
      ${DoWhile} $2 != ""
        ${If} $2 != "."
        ${AndIf} $2 != ".."
          ; Leave room for the separator, wildcard and terminator.
          StrLen $3 $0
          StrLen $4 $2
          IntOp $3 $3 + $4
          IntOp $3 $3 + 4
          IntCmp $3 ${NSIS_MAX_STRLEN} childFailed 0 childFailed
          Push $0
          Push $1
          Push $6
          StrCpy $0 "$0\$2"
          Call un.DeleteEntry
          Pop $6
          Pop $1
          Pop $0
          IfErrors childFailed
        ${EndIf}
        FindNext $1 $2
      ${Loop}
      FindClose $1
      ClearErrors ; end of enumeration, deletion also checks emptiness
    ${EndIf}
  ${ElseIf} $0 == $5
    ; A file with the same name as the app folder is not app data.
    Goto done
  ${EndIf}

  ; FileDispositionInfoEx deletes this link without changing read-only
  ; attributes on other hard links to the file.
  System::Call 'kernel32::SetFileInformationByHandle(p r6, i 21, *i 0x11, i 4) i.r1'
  StrCmp $1 0 failed done
  childFailed:
    FindClose $1
  failed:
    SetErrors
  done:
    System::Call 'kernel32::CloseHandle(p r6)'
FunctionEnd

; The caller supplies only fixed subfolders of Windows known folders.
!macro DeleteAppFolder ROOT NAME
  StrCpy $0 "${ROOT}"
  StrCmp $0 "" failed
  StrCpy $1 $0 2
  ${If} $1 == "\\"
    StrCpy $0 $0 "" 2
    StrCpy $0 "\\?\UNC\$0\${NAME}"
  ${Else}
    StrCpy $0 "\\?\$0\${NAME}"
  ${EndIf}
  StrCpy $5 $0
  ClearErrors
  Call un.DeleteEntry
  IfErrors failed
!macroend

Function un.RemoveAppData
  ${If} ${Silent}
  ${OrIf} $RemoveData != ${BST_CHECKED}
    Return
  ${EndIf}
  SetShellVarContext current
  retry:
    !insertmacro AppDataFolders
    Return
  failed:
    MessageBox MB_ICONEXCLAMATION|MB_RETRYCANCEL "$(DeleteDataFailed)" IDRETRY retry
    SetErrorLevel 5
    Abort
FunctionEnd
