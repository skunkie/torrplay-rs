; SPDX-FileCopyrightText: 2026 TorrPlay
;
; SPDX-License-Identifier: MIT

; The application's NSIS installer hooks, which desktop/tauri.bundle.conf.json
; names. One computer runs one edition, as ADR 13 decides, so the installer
; refuses while the service edition's MSI is installed for the computer.
;
; Windows Installer registers a product installed for the computer under its
; upgrade code, packed: each of the code's first three groups reversed, then
; the two characters of each byte after them swapped. This is the packed form
; of the upgradeCode in desktop/tauri.client.conf.json, which
; scripts/test-application-nsis.ps1 checks.
!define TORRPLAY_SERVICE_UPGRADE_KEY "SOFTWARE\Classes\Installer\UpgradeCodes\429B3AFCDCF29C7448334311C00CF8B9"

!include nsDialogs.nsh
!include "Win\Propkey.nsh"
!define TORRPLAY_SETTINGS_TIMEOUT 15000
!define TORRPLAY_HELP_SHORTCUT_EN "TorrPlay Help"
!define TORRPLAY_HELP_SHORTCUT_RU "Справка TorrPlay"
!define TORRPLAY_HELP_ARGUMENT "--offline-help"
!define TORRPLAY_HELP_APP_ID "${BUNDLEID}.help"
!define TORRPLAY_HELP_SHORTCUT_KEY "Software\${BUNDLEID}\OfflineHelp"
!define TORRPLAY_HELP_UNREADABLE "unreadable"

!if "$%TAURI_TORRPLAY_WITH_PLAYER%" == "1"
  !define TORRPLAY_WITH_PLAYER
  Var TorrPlayPlayerChoice
  Var TorrPlayPlayerCheckbox
!endif

Var TorrPlayDownloadDirectory
Var TorrPlayAllowedHosts
Var TorrPlayDownloadEdit
Var TorrPlayHostsEdit
Var TorrPlaySettingsAction
Var TorrPlaySettingsCreated
Var TorrPlayExistingInstall
Var TorrPlayEnglishHelpShortcutId
Var TorrPlayRussianHelpShortcutId
Var TorrPlayEnglishHelpShortcutTarget
Var TorrPlayRussianHelpShortcutTarget
Var TorrPlayEnglishHelpShortcutState
Var TorrPlayRussianHelpShortcutState
Var TorrPlayHelpGate

Var TorrPlayTraceHandle

; The smoke test supplies only a numeric identifier. Choose a filename in
; NSIS's own temporary directory and create it exclusively. Keep the same
; handle for all phases until the process exits.
!macro TorrPlayTrace mode phase
  Push $0
  Push $1
  Push $2
  StrCpy $2 0
  ${If} ${Errors}
    StrCpy $2 1
  ${EndIf}
  ${If} $TorrPlayTraceHandle == ""
    StrCpy $TorrPlayTraceHandle -1
    ReadEnvStr $0 "TORRPLAY_NSIS_${mode}_TRACE_ID"
    IntOp $1 $0 + 0
    ${If} $1 > 0
    ${AndIf} $0 S== $1
      ; GENERIC_WRITE, FILE_SHARE_READ, CREATE_NEW, FILE_ATTRIBUTE_NORMAL.
      System::Call 'kernel32::CreateFileW(w "$TEMP\torrplay-${mode}-trace-$1.log", i 0x40000000, i 1, p 0, i 1, i 0x80, p 0) p .r0'
      StrCpy $TorrPlayTraceHandle $0
    ${EndIf}
  ${EndIf}
  ${If} $TorrPlayTraceHandle P<> -1
    System::Call 'kernel32::GetCurrentProcessId() i .r0'
    FileWrite $TorrPlayTraceHandle "pid=$0 ${phase}$\r$\n"
  ${EndIf}
  ; The trace must preserve the error flag of the setup operation.
  ClearErrors
  ${If} $2 == 1
    SetErrors
  ${EndIf}
  Pop $2
  Pop $1
  Pop $0
!macroend

; Keep the delete-on-close update marker open in the installer process. Viewers
; watch it while holding a shared lock on their executable.
!macro TorrPlayReleaseHelpGate
  ${If} $TorrPlayHelpGate != ""
    System::Call 'kernel32::CloseHandle(p $TorrPlayHelpGate)'
    StrCpy $TorrPlayHelpGate ""
  ${EndIf}
!macroend

!macro TorrPlayCheckMsiHelpGate
  ${If} ${FileExists} "$INSTDIR\torrplay-help.msi-update"
    ClearErrors
    FileOpen $1 "$INSTDIR\torrplay-help.msi-update" r
    ${If} ${Errors}
      StrCpy $3 1
    ${Else}
      FileRead $1 $2
      FileClose $1
      StrCpy $0 ""
      ${WordFind} "$2" "|" "+2" $0
      ${If} $0 != ""
        ; A marker is active only while its setup host owns the matching event.
        System::Call 'kernel32::OpenEventW(i 0x00100000, i 0, w "Global\TorrPlay.Help.Msi.$0") p .r1 ?e'
        Pop $2
        ${If} $1 P<> 0
          System::Call 'kernel32::CloseHandle(p r1)'
          StrCpy $3 1
        ${ElseIf} $2 <> 2 ; ERROR_FILE_NOT_FOUND
          StrCpy $3 1
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro TorrPlayBlockHelp mode
  Push $0
  Push $1
  Push $2
  Push $3
  StrCpy $3 0
  ; CREATE_NEW, FILE_FLAG_DELETE_ON_CLOSE | FILE_ATTRIBUTE_TEMPORARY.
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\torrplay-help.nsis-update", i 0x40010000, i 7, p 0, i 1, i 0x04000100, p 0) p .r0'
  ${If} $0 P= -1
    StrCpy $3 1
  ${Else}
    StrCpy $TorrPlayHelpGate $0
    !insertmacro TorrPlayCheckMsiHelpGate
    ${If} $3 = 0
    ${AndIf} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ${AndIfNot} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe\*.*"
      System::Call 'kernel32::CreateFileW(w "$INSTDIR\${MAINBINARYNAME}.exe", i 0x80000000, i 7, p 0, i 3, i 0x80, p 0) p .r1'
      ${If} $1 P= -1
        StrCpy $3 1
      ${Else}
        System::Call '*(p 0, p 0, i 0, i 0, p 0) p .r2'
        StrCpy $3 1
        StrCpy $0 0
        ${Do}
          ; LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, full file range.
          System::Call 'kernel32::LockFileEx(p r1, i 3, i 0, i 0xFFFFFFFF, i 0xFFFFFFFF, p r2) i .r3'
          ${If} $3 != 0
            StrCpy $3 0
            ${ExitDo}
          ${EndIf}
          IntOp $0 $0 + 1
          ${If} $0 >= 50
            StrCpy $3 1
            ${ExitDo}
          ${EndIf}
          Sleep 200
        ${Loop}
        System::Free $2
        ; Closing the executable handle releases the probe lock. The marker still
        ; blocks every new viewer until setup completes.
        System::Call 'kernel32::CloseHandle(p r1)'
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $3 != 0
    !insertmacro TorrPlayReleaseHelpGate
    StrCpy $2 "Could not close TorrPlay Help for $INSTDIR. Close it in the session where it is open and retry."
    DetailPrint $2
    System::Call 'kernel32::GetCurrentProcessId() i .r0'
    ClearErrors
    FileOpen $1 "$TEMP\TorrPlay-help-setup-$0.log" a
    ${IfNot} ${Errors}
      FileWriteUTF16LE /BOM $1 "$2$\r$\n"
      FileClose $1
    ${EndIf}
    MessageBox MB_ICONSTOP|MB_OK "Close TorrPlay Help in the session where it is open and retry setup." /SD IDOK
    SetErrorLevel 1
    !insertmacro TorrPlayTrace ${mode} "help gate refused cleanup"
    Abort "Could not close TorrPlay Help."
  ${EndIf}
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro TorrPlayProbePlayerFile name
  ${If} $1 == 0
  ${AndIf} ${FileExists} "$INSTDIR\TorrPlayer\${name}"
    ; Request write and delete access before setup changes any installed files.
    System::Call 'kernel32::CreateFileW(w "$INSTDIR\TorrPlayer\${name}", i 0x40010000, i 0, p 0, i 3, i 0x80, p 0) p .r2'
    ${If} $2 P= -1
      StrCpy $1 1
    ${Else}
      System::Call 'kernel32::CloseHandle(p r2)'
    ${EndIf}
  ${EndIf}
!macroend

!macro TorrPlayWaitForPlayer mode
  Push $0
  Push $1
  Push $2
  StrCpy $0 0
  ${Do}
    StrCpy $1 0
    !insertmacro TorrPlayProbePlayerFile "torrplayer.exe"
    !insertmacro TorrPlayProbePlayerFile "torrplay-mpv-surface.exe"
    !insertmacro TorrPlayProbePlayerFile "libmpv-2.dll"
    !insertmacro TorrPlayProbePlayerFile "LICENSE.LGPL"
    !insertmacro TorrPlayProbePlayerFile "NATIVE-NOTICES.txt"
    ${If} $1 == 0
      ${ExitDo}
    ${EndIf}
    ${If} $0 >= 25
      !insertmacro TorrPlayReleaseHelpGate
      DetailPrint "TorrPlayer files are in use."
      ${If} $LANGUAGE == 1049
        MessageBox MB_ICONSTOP|MB_OK "Закройте TorrPlayer и попробуйте ещё раз." /SD IDOK
      ${Else}
        MessageBox MB_ICONSTOP|MB_OK "Close TorrPlayer and try again." /SD IDOK
      ${EndIf}
      SetErrorLevel 1
      !insertmacro TorrPlayTrace ${mode} "TorrPlayer files refused cleanup"
      Abort "TorrPlayer files are in use."
    ${EndIf}
    IntOp $0 $0 + 1
    Sleep 200
  ${Loop}
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro TorrPlayRunSettingsCheck arguments
  Delete "$PLUGINSDIR\torrplay-error.txt"
  ; Read errors separately so nsExec only has to pass ASCII status text.
  nsExec::ExecToStack /TIMEOUT=${TORRPLAY_SETTINGS_TIMEOUT} '"$PLUGINSDIR\torrplay-settings-check.exe" validate-installer-settings --nsis "$PLUGINSDIR\torrplay-error.txt" ${arguments}'
  Pop $0
  Pop $1
  ${If} $0 == "2"
    Push $2
    StrCpy $1 "The settings helper could not report the error."
    ClearErrors
    FileOpen $2 "$PLUGINSDIR\torrplay-error.txt" r
    ${IfNot} ${Errors}
      FileReadUTF16LE $2 $1
      FileClose $2
    ${EndIf}
    Pop $2
  ${EndIf}
!macroend

!define MUI_CUSTOMFUNCTION_GUIINIT TorrPlayDetectPreviousInstall

; Tauri's hook is included before its page list. Extend the Modern UI
; directory page declaration to insert the settings page immediately after it.
!macroundef MUI_PAGE_DIRECTORY
!macro MUI_PAGE_DIRECTORY
  !insertmacro MUI_PAGE_INIT
  !insertmacro MUI_PAGEDECLARATION_DIRECTORY
  !define TORRPLAY_DESKTOP_SETTINGS "$APPDATA\${BUNDLEID}\torrplay.env"
  !insertmacro TorrPlaySettingsFunctions
  Page custom TorrPlaySettingsPage TorrPlaySettingsLeave
  !ifdef TORRPLAY_WITH_PLAYER
    Page custom TorrPlayPlayerPage TorrPlayPlayerLeave
  !endif
!macroend

!macro TorrPlaySettingsFunctions
Function TorrPlayDetectPreviousInstall
  ; The reinstall page can run the old uninstaller before we get here.
  ReadRegStr $TorrPlayExistingInstall SHCTX "${UNINSTKEY}" "UninstallString"
  !ifdef TORRPLAY_WITH_PLAYER
    Call TorrPlayInitPlayerChoice
  !endif
FunctionEnd

!ifdef TORRPLAY_WITH_PLAYER
Function TorrPlayInitPlayerChoice
  ${If} $TorrPlayPlayerChoice == ""
    StrCpy $TorrPlayPlayerChoice ${BST_UNCHECKED}
    ${If} ${FileExists} "$INSTDIR\TorrPlayer\torrplayer.exe"
      StrCpy $TorrPlayPlayerChoice ${BST_CHECKED}
    ${EndIf}
  ${EndIf}
FunctionEnd

Function TorrPlayPlayerPage
  ${If} $PassiveMode = 1
  ${OrIf} $UpdateMode = 1
    Abort
  ${EndIf}
  Call TorrPlayInitPlayerChoice
  ${If} $LANGUAGE == 1049
    !insertmacro MUI_HEADER_TEXT "TorrPlayer" "Дополнительный плеер"
  ${Else}
    !insertmacro MUI_HEADER_TEXT "TorrPlayer" "Optional player"
  ${EndIf}
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  ${NSD_CreateCheckbox} 0 12u 100% 12u "TorrPlayer"
  Pop $TorrPlayPlayerCheckbox
  ${NSD_SetState} $TorrPlayPlayerCheckbox $TorrPlayPlayerChoice
  nsDialogs::Show
FunctionEnd

Function TorrPlayPlayerLeave
  ${NSD_GetState} $TorrPlayPlayerCheckbox $TorrPlayPlayerChoice
FunctionEnd
!endif

Function .onGUIEnd
  ${If} $TorrPlaySettingsCreated == "saved"
    !insertmacro TorrPlayRunSettingsCheck '--rollback "$PLUGINSDIR\torrplay.env" "${TORRPLAY_DESKTOP_SETTINGS}"'
    ${If} $0 != 0
      ${If} $0 == "timeout"
        StrCpy $1 "The cleanup timed out."
      ${EndIf}
      MessageBox MB_OK|MB_ICONEXCLAMATION "Could not remove the incomplete TorrPlay settings.$\r$\n$1"
    ${EndIf}
  ${EndIf}
FunctionEnd

Function TorrPlaySettingsPage
  ${If} $PassiveMode = 1
  ${OrIf} $UpdateMode = 1
  ${OrIf} $TorrPlayExistingInstall != ""
    Abort
  ${EndIf}
  IfFileExists "${TORRPLAY_DESKTOP_SETTINGS}" 0 +2
    Abort

  !insertmacro MUI_HEADER_TEXT "TorrPlay settings" "Both fields are optional."
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}

  ${NSD_CreateLabel} 0 0 100% 12u "Download directory"
  Pop $0
  ${NSD_CreateText} 0 14u 76% 12u "$TorrPlayDownloadDirectory"
  Pop $TorrPlayDownloadEdit
  SendMessage $TorrPlayDownloadEdit ${EM_LIMITTEXT} 1023 0
  ${NSD_CreateButton} 78% 13u 22% 14u "Browse..."
  Pop $0
  ${NSD_OnClick} $0 TorrPlayBrowseDownloads
  ${NSD_CreateLabel} 0 30u 100% 23u "Use a separate folder with no existing TorrPlay data. The default is downloads in the TorrPlay data directory."
  Pop $0

  ${NSD_CreateLabel} 0 56u 100% 12u "Allowed hostnames"
  Pop $0
  ${NSD_CreateText} 0 70u 100% 12u "$TorrPlayAllowedHosts"
  Pop $TorrPlayHostsEdit
  SendMessage $TorrPlayHostsEdit ${EM_LIMITTEXT} 1023 0
  ${NSD_CreateLabel} 0 87u 100% 28u "Enter the hostnames you use to open TorrPlay. Separate names with commas. Use *.home.arpa to allow names like nas.home.arpa."
  Pop $0
  nsDialogs::Show
FunctionEnd

Function TorrPlayBrowseDownloads
  Pop $0
  ${NSD_GetText} $TorrPlayDownloadEdit $0
  nsDialogs::SelectFolderDialog "Choose the TorrPlay download directory" "$0"
  Pop $0
  ${If} $0 != error
    ${NSD_SetText} $TorrPlayDownloadEdit "$0"
  ${EndIf}
FunctionEnd

Function TorrPlaySettingsLeave
  StrCpy $TorrPlaySettingsAction ""
  ${NSD_GetText} $TorrPlayDownloadEdit $TorrPlayDownloadDirectory
  ${NSD_GetText} $TorrPlayHostsEdit $TorrPlayAllowedHosts
  InitPluginsDir
  ClearErrors
  FileOpen $0 "$PLUGINSDIR\torrplay.env" w
  ${If} ${Errors}
    MessageBox MB_OK|MB_ICONEXCLAMATION "Could not prepare the TorrPlay settings."
    Abort
  ${EndIf}
  ; Distinguish these bytes from settings written by another setup attempt.
  System::Call 'kernel32::GetCurrentProcessId() i .r1'
  FileWriteUTF16LE /BOM $0 "# TorrPlay desktop startup settings from setup process $1.$\r$\n"
  ${If} $TorrPlayDownloadDirectory != ""
    FileWriteUTF16LE $0 "TORRPLAY_DOWNLOAD_DIR="
    FileWriteUTF16LE $0 "$TorrPlayDownloadDirectory"
    FileWriteUTF16LE $0 "$\r$\n"
  ${EndIf}
  ${If} $TorrPlayAllowedHosts != ""
    FileWriteUTF16LE $0 "TORRPLAY_ALLOWED_HOSTS="
    FileWriteUTF16LE $0 "$TorrPlayAllowedHosts"
    FileWriteUTF16LE $0 "$\r$\n"
  ${EndIf}
  FileClose $0
  ${If} ${Errors}
    MessageBox MB_OK|MB_ICONEXCLAMATION "Could not write the TorrPlay settings."
    Abort
  ${EndIf}
  File "/oname=$PLUGINSDIR\torrplay-settings-check.exe" "$%TAURI_TORRPLAY_SETTINGS_CHECK_EXE%"
  !insertmacro TorrPlayRunSettingsCheck '--desktop "$PLUGINSDIR\torrplay.env"'
  ${If} $0 != 0
    ${If} $0 == "timeout"
      StrCpy $1 "The download directory check timed out. Check that the folder is reachable and try again."
    ${EndIf}
    MessageBox MB_OK|MB_ICONEXCLAMATION "Check the TorrPlay settings.$\r$\n$1"
    Abort
  ${EndIf}
  ${If} $TorrPlayDownloadDirectory == ""
  ${AndIf} $TorrPlayAllowedHosts == ""
    StrCpy $TorrPlaySettingsAction "check"
  ${Else}
    StrCpy $TorrPlaySettingsAction "save"
  ${EndIf}
FunctionEnd
!macroend

; Runs before copying the application files or registering the installation.
; Tauri has already set the 64-bit registry view, which the MSI writes to.
!macro NSIS_HOOK_PREINSTALL
  !insertmacro TorrPlayTrace INSTALL "entered pre-install"
  Push $0
  Push $1
  EnumRegValue $0 HKLM "${TORRPLAY_SERVICE_UPGRADE_KEY}" 0
  ${If} $0 != ""
    MessageBox MB_ICONSTOP|MB_OK "TorrPlay Service is installed on this computer. To install the desktop application, an administrator must first uninstall TorrPlay Service in Settings, Apps." /SD IDOK
    Abort "TorrPlay Service is installed on this computer."
  ${EndIf}
  !insertmacro TorrPlayBlockHelp INSTALL
  !insertmacro TorrPlayTrace INSTALL "passed help gate"
  !ifdef TORRPLAY_WITH_PLAYER
    !insertmacro TorrPlayWaitForPlayer INSTALL
    Call TorrPlayInitPlayerChoice
  !endif

  ; Keep a failed write retryable as a fresh install. The helper leaves an
  ; existing settings file alone, including one created by another setup.
  ${If} $TorrPlaySettingsAction != ""
    ${If} $TorrPlaySettingsAction == "save"
      ; A timed-out helper may have saved before reporting its result.
      StrCpy $TorrPlaySettingsCreated "saved"
      !insertmacro TorrPlayRunSettingsCheck '"$PLUGINSDIR\torrplay.env" "${TORRPLAY_DESKTOP_SETTINGS}"'
    ${Else}
      !insertmacro TorrPlayRunSettingsCheck '--desktop "$PLUGINSDIR\torrplay.env"'
    ${EndIf}
    ${If} $0 != 0
      ${If} $0 == "timeout"
        StrCpy $1 "Checking or saving the settings timed out. Check that the download folder and your profile are reachable."
      ${Else}
        StrCpy $TorrPlaySettingsCreated ""
      ${EndIf}
      ${If} $TorrPlaySettingsAction == "save"
        MessageBox MB_OK|MB_ICONEXCLAMATION "Could not save the TorrPlay settings.$\r$\n$1"
        Abort "Could not save the TorrPlay settings."
      ${EndIf}
      MessageBox MB_OK|MB_ICONEXCLAMATION "Check the TorrPlay settings.$\r$\n$1"
      Abort "Could not check the TorrPlay settings."
    ${EndIf}
    StrCpy $TorrPlaySettingsCreated $1
  ${EndIf}
  Pop $1
  Pop $0
  !insertmacro TorrPlayTrace INSTALL "leaving pre-install for Tauri file copy and registration"
!macroend

; Read the file identity without following or modifying the shortcut target.
; Keep the volume serial number and the full FILE_ID_128 together.
!macro TorrPlayReadHelpShortcutId path output
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  StrCpy ${output} "${TORRPLAY_HELP_UNREADABLE}"
  ; FILE_READ_ATTRIBUTES, share read/write/delete, OPEN_EXISTING,
  ; FILE_FLAG_OPEN_REPARSE_POINT. Identify the link entry itself.
  System::Call 'kernel32::CreateFileW(w "${path}", i 0x80, i 7, p 0, i 3, i 0x00200000, p 0) p .r0 ?e'
  Pop $1
  ${If} $0 P<> -1
    System::Alloc 52
    Pop $1
    ${If} $1 P<> 0
      ; BY_HANDLE_FILE_INFORMATION has nNumberOfLinks at byte offset 40.
      System::Call 'kernel32::GetFileInformationByHandle(p r0, p r1) i .r2'
      ${If} $2 <> 0
        System::Call '*$1(i,i,i,i,i,i,i,i,i,i,i .r2)'
        ${If} $2 = 1
          ; FileIdInfo = 18. FILE_ID_INFO is three 64-bit fields.
          System::Call 'kernel32::GetFileInformationByHandleEx(p r0, i 18, p r1, i 24) i .r2'
          ${If} $2 <> 0
            System::Call '*$1(l .r2, l .r3, l .r4)'
            StrCpy ${output} "$2:$3:$4"
          ${EndIf}
        ${Else}
          StrCpy ${output} ""
        ${EndIf}
      ${EndIf}
      System::Free $1
    ${EndIf}
    System::Call 'kernel32::CloseHandle(p r0)'
  ${ElseIf} $1 = 2
  ${OrIf} $1 = 3
    ; ERROR_FILE_NOT_FOUND or ERROR_PATH_NOT_FOUND.
    StrCpy ${output} ""
  ${EndIf}
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

; Match the window's AppUserModelID so Start menu pins and the running Help
; window group together on the taskbar. Return the HRESULT in $3.
!macro TorrPlaySetHelpShortcutAppId link
  Push $2
  Push $4
  Push $5
  Push $6
  ${IUnknown::QueryInterface} ${link} '("${IID_IPropertyStore}", .r2).r3'
  ${If} $3 = 0
    System::Call 'oleaut32::SysAllocString(w "${TORRPLAY_HELP_APP_ID}") p .r5'
    ${If} $5 P<> 0
      System::Call '*${SYSSTRUCT_PROPERTYKEY}(${PKEY_AppUserModel_ID}) p .r4'
      ; PROPVARIANT has four WORDs followed by a two-pointer union.
      ; Store the BSTR using the native pointer width.
      System::Call '*(&i2 ${VT_BSTR}, &i2, &i2, &i2, p r5, p) p .r6'
      ${IPropertyStore::SetValue} $2 '($4, $6).r3'
      System::Free $6
      System::Free $4
      System::Call 'oleaut32::SysFreeString(p r5)'
      ${If} $3 = 0
        ${IPropertyStore::Commit} $2 '().r3'
      ${EndIf}
    ${Else}
      StrCpy $3 -2147024882 ; E_OUTOFMEMORY
    ${EndIf}
    ${IUnknown::Release} $2 ""
  ${EndIf}
  Pop $6
  Pop $5
  Pop $4
  Pop $2
!macroend

!macro TorrPlayMatchHelpShortcutTarget path target output
  !insertmacro TorrPlayInspectHelpShortcut "${path}" "${target}" "" ${output}
!macroend

; Inspect the loaded link without resolving or changing its target. Uses $2
; and $3 as scratch registers.
!macro TorrPlayMatchLoadedHelpShortcutTarget link target output
  StrCpy ${output} "${TORRPLAY_HELP_UNREADABLE}"
  ${IShellLink::GetPath} ${link} '(.r2, ${NSIS_MAX_STRLEN}, 0, ${SLGP_RAWPATH}).r3'
  ${If} $3 >= 0
    StrCpy ${output} 0
    ${If} $3 = 0
    ${AndIf} $2 == "${target}"
      ; The regular TorrPlay shortcut points to the same executable.
      ${IShellLink::GetArguments} ${link} '(.r2, ${NSIS_MAX_STRLEN}).r3'
      ${If} $3 < 0
        StrCpy ${output} "${TORRPLAY_HELP_UNREADABLE}"
      ${ElseIf} $3 = 0
      ${AndIf} $2 S== "${TORRPLAY_HELP_ARGUMENT}"
        StrCpy ${output} 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro TorrPlayInspectHelpShortcut path target icon output
  Push $0
  Push $1
  Push $2
  Push $3
  StrCpy ${output} "${TORRPLAY_HELP_UNREADABLE}"
  !insertmacro ComHlpr_CreateInProcInstance ${CLSID_ShellLink} ${IID_IShellLink} r0 ""
  ${If} $0 P<> 0
    ${IUnknown::QueryInterface} $0 '("${IID_IPersistFile}", .r1)'
    ${If} $1 P<> 0
      ; STGM_READ is zero. Allow other processes to keep the shortcut open.
      ${IPersistFile::Load} $1 '("${path}", ${STGM_SHARE_DENY_NONE}).r3'
      ${If} $3 = 0
        !insertmacro TorrPlayMatchLoadedHelpShortcutTarget $0 "${target}" ${output}
        !if "${icon}" != ""
          ${If} ${output} = 1
            ; Reload for the write only after verifying ownership read-only.
            ${IPersistFile::Load} $1 '("${path}", ${STGM_READWRITE}).r3'
            ${If} $3 = 0
              ; Recheck in case the shortcut changed between the loads.
              !insertmacro TorrPlayMatchLoadedHelpShortcutTarget $0 "${target}" ${output}
              ${If} ${output} = 1
                ${IShellLink::SetIconLocation} $0 '("${icon}", 0).r3'
                ${If} $3 = 0
                  !insertmacro TorrPlaySetHelpShortcutAppId $0
                ${EndIf}
                ${If} $3 = 0
                  ${IPersistFile::Save} $1 '("${path}", 1).r3'
                ${EndIf}
              ${EndIf}
            ${EndIf}
            ; A write failure does not change whether the shortcut matched.
            ${If} $3 != 0
              DetailPrint "Could not update the Help shortcut icon and AppUserModelID at ${path} (HRESULT $3)."
            ${EndIf}
          ${EndIf}
        !endif
      ${EndIf}
      ${IUnknown::Release} $1 ""
    ${EndIf}
    ${IUnknown::Release} $0 ""
  ${EndIf}
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro TorrPlayDeleteHelpShortcut name id target retire
  Push $R0
  Push $R1
  ${If} ${id} != ""
  ${AndIf} ${target} != ""
    StrCpy $R0 "$SMPROGRAMS\${name}.lnk"
    !insertmacro TorrPlayReadHelpShortcutId "$R0" $R1
    ${If} $R1 == ${id}
      !insertmacro TorrPlayMatchHelpShortcutTarget "$R0" "${target}" $R1
      ${If} $R1 == "1"
        ClearErrors
        Delete "$R0"
        ${If} ${Errors}
          StrCpy $R1 "${TORRPLAY_HELP_UNREADABLE}"
        ${EndIf}
      ${EndIf}
    ${EndIf}
    ${If} $R1 != "${TORRPLAY_HELP_UNREADABLE}"
      DeleteRegValue SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}" "${name}"
    ${ElseIf} ${retire} = 1
      WriteRegStr SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}" "${name}" "${id}|${target}|retired"
    ${EndIf}
  ${EndIf}
  Pop $R1
  Pop $R0
!macroend

!macro TorrPlayReadHelpShortcut name id target state
  Push $0
  StrCpy ${id} ""
  StrCpy ${target} ""
  StrCpy ${state} ""
  ReadRegStr $0 SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}" "${name}"
  ${If} $0 != ""
    ${WordFind} "$0" "|" "+1" ${id}
    ${WordFind} "$0" "|" "+2" ${target}
    ${WordFind} "$0" "|" "+3" ${state}
  ${EndIf}
  Pop $0
!macroend

!macro TorrPlayReadHelpShortcuts
  !insertmacro TorrPlayReadHelpShortcut "${TORRPLAY_HELP_SHORTCUT_EN}" $TorrPlayEnglishHelpShortcutId $TorrPlayEnglishHelpShortcutTarget $TorrPlayEnglishHelpShortcutState
  !insertmacro TorrPlayReadHelpShortcut "${TORRPLAY_HELP_SHORTCUT_RU}" $TorrPlayRussianHelpShortcutId $TorrPlayRussianHelpShortcutTarget $TorrPlayRussianHelpShortcutState
!macroend

!macro TorrPlayCreateHelpShortcut name id target output
  Push $R0
  Push $R1
  Push $R3
  StrCpy ${output} 0
  StrCpy $R3 0
  StrCpy $R0 "$SMPROGRAMS\${name}.lnk"
  ${If} ${FileExists} "$R0"
    !insertmacro TorrPlayReadHelpShortcutId "$R0" $R1
    ${If} $R1 != ""
    ${AndIf} $R1 == ${id}
    ${AndIf} ${target} != ""
      ${If} ${target} == "$INSTDIR\${MAINBINARYNAME}.exe"
        !insertmacro TorrPlayInspectHelpShortcut "$R0" "${target}" "$INSTDIR\help\help.ico" $R1
        ${If} $R1 == "1"
          StrCpy ${output} 1
          ; Saving with IPersistFile can replace the shortcut's file identity.
          !insertmacro TorrPlayReadHelpShortcutId "$R0" $R1
          ${If} $R1 != ""
          ${AndIf} $R1 != "${TORRPLAY_HELP_UNREADABLE}"
            WriteRegStr SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}" "${name}" "$R1|${target}|installed"
          ${EndIf}
        ${EndIf}
      ${Else}
        !insertmacro TorrPlayMatchHelpShortcutTarget "$R0" "${target}" $R1
        ${If} $R1 == "1"
          StrCpy $R3 1
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${Else}
    StrCpy $R3 1
  ${EndIf}
  ${If} $R3 = 1
    ClearErrors
    CreateShortCut "$R0" "$INSTDIR\${MAINBINARYNAME}.exe" "${TORRPLAY_HELP_ARGUMENT}" "$INSTDIR\help\help.ico"
    ${IfNot} ${Errors}
      !insertmacro TorrPlayInspectHelpShortcut "$R0" "$INSTDIR\${MAINBINARYNAME}.exe" "$INSTDIR\help\help.ico" $R1
      !insertmacro TorrPlayReadHelpShortcutId "$R0" $R1
      ${If} $R1 != ""
      ${AndIf} $R1 != "${TORRPLAY_HELP_UNREADABLE}"
        ClearErrors
        ; A pipe cannot occur in either the identity or a Windows file path.
        WriteRegStr SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}" "${name}" "$R1|$INSTDIR\${MAINBINARYNAME}.exe|installed"
        ${If} ${Errors}
          Delete "$R0"
        ${Else}
          StrCpy ${output} 1
        ${EndIf}
      ${Else}
        Delete "$R0"
      ${EndIf}
    ${EndIf}
  ${EndIf}
  Pop $R3
  Pop $R1
  Pop $R0
!macroend

!macro TorrPlayRemovePlayer
  Delete "$INSTDIR\TorrPlayer\torrplayer.exe"
  Delete "$INSTDIR\TorrPlayer\torrplay-mpv-surface.exe"
  Delete "$INSTDIR\TorrPlayer\libmpv-2.dll"
  Delete "$INSTDIR\TorrPlayer\LICENSE.LGPL"
  Delete "$INSTDIR\TorrPlayer\NATIVE-NOTICES.txt"
  RMDir "$INSTDIR\TorrPlayer"
  ${If} ${FileExists} "$INSTDIR\TorrPlayer\torrplayer.exe"
  ${OrIf} ${FileExists} "$INSTDIR\TorrPlayer\torrplay-mpv-surface.exe"
  ${OrIf} ${FileExists} "$INSTDIR\TorrPlayer\libmpv-2.dll"
  ${OrIf} ${FileExists} "$INSTDIR\TorrPlayer\LICENSE.LGPL"
  ${OrIf} ${FileExists} "$INSTDIR\TorrPlayer\NATIVE-NOTICES.txt"
    DetailPrint "Could not remove the TorrPlayer component."
    SetErrorLevel 1
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro TorrPlayTrace INSTALL "entered post-install"
  !ifdef TORRPLAY_WITH_PLAYER
    ${If} $TorrPlayPlayerChoice == ${BST_CHECKED}
      SetOutPath "$INSTDIR\TorrPlayer"
      File "$%TAURI_TORRPLAY_PLAYER_FILE_PREFIX%torrplayer.exe"
      File "$%TAURI_TORRPLAY_PLAYER_FILE_PREFIX%torrplay-mpv-surface.exe"
      File "$%TAURI_TORRPLAY_PLAYER_FILE_PREFIX%libmpv-2.dll"
      File "$%TAURI_TORRPLAY_PLAYER_FILE_PREFIX%LICENSE.LGPL"
      File "$%TAURI_TORRPLAY_PLAYER_FILE_PREFIX%NATIVE-NOTICES.txt"
      SetOutPath "$INSTDIR"
    ${Else}
      !insertmacro TorrPlayRemovePlayer
    ${EndIf}
  !endif

  !insertmacro TorrPlayTrace INSTALL "finished player setup, updating Help shortcuts"
  ; Files and registration are in place, so retain the settings when setup closes.
  StrCpy $TorrPlaySettingsCreated ""

  ${If} $NoShortcutMode <> 1
    Push $0
    Push $R2
    !insertmacro TorrPlayReadHelpShortcuts
    ; Use the current user's display language independently of the wizard.
    System::Call 'kernel32::GetUserDefaultUILanguage() i .r0'
    IntOp $0 $0 & 0x03ff
    ; Primary language ID for Russian.
    ${If} $0 = 0x19
      !insertmacro TorrPlayCreateHelpShortcut "${TORRPLAY_HELP_SHORTCUT_RU}" $TorrPlayRussianHelpShortcutId $TorrPlayRussianHelpShortcutTarget $R2
      ${If} $R2 = 1
        !insertmacro TorrPlayDeleteHelpShortcut "${TORRPLAY_HELP_SHORTCUT_EN}" $TorrPlayEnglishHelpShortcutId $TorrPlayEnglishHelpShortcutTarget 0
      ${Else}
        !insertmacro TorrPlayCreateHelpShortcut "${TORRPLAY_HELP_SHORTCUT_EN}" $TorrPlayEnglishHelpShortcutId $TorrPlayEnglishHelpShortcutTarget $R2
      ${EndIf}
    ${Else}
      !insertmacro TorrPlayCreateHelpShortcut "${TORRPLAY_HELP_SHORTCUT_EN}" $TorrPlayEnglishHelpShortcutId $TorrPlayEnglishHelpShortcutTarget $R2
      ${If} $R2 = 1
        !insertmacro TorrPlayDeleteHelpShortcut "${TORRPLAY_HELP_SHORTCUT_RU}" $TorrPlayRussianHelpShortcutId $TorrPlayRussianHelpShortcutTarget 0
      ${Else}
        !insertmacro TorrPlayCreateHelpShortcut "${TORRPLAY_HELP_SHORTCUT_RU}" $TorrPlayRussianHelpShortcutId $TorrPlayRussianHelpShortcutTarget $R2
      ${EndIf}
    ${EndIf}
    Pop $R2
    Pop $0
  ${EndIf}
  !insertmacro TorrPlayReleaseHelpGate
  !insertmacro TorrPlayTrace INSTALL "leaving post-install"
!macroend

!macro TorrPlayUninstallHelpShortcut name id target state
  ${If} ${target} == "$INSTDIR\${MAINBINARYNAME}.exe"
    !insertmacro TorrPlayDeleteHelpShortcut "${name}" ${id} ${target} 1
  ${ElseIf} ${state} == "retired"
  ${AndIfNot} ${FileExists} "${target}"
    ; A previous uninstall could not remove this link. A reinstall at its
    ; recorded target makes the link live again.
    !insertmacro TorrPlayDeleteHelpShortcut "${name}" ${id} ${target} 1
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro TorrPlayTrace UNINSTALL "entered pre-uninstall"
  ${If} ${FileExists} "$INSTDIR\*.*"
    !insertmacro TorrPlayBlockHelp UNINSTALL
    !insertmacro TorrPlayTrace UNINSTALL "passed help gate"
    ${If} $UpdateMode <> 1
      !insertmacro TorrPlayWaitForPlayer UNINSTALL
    ${EndIf}
  ${EndIf}
  !insertmacro TorrPlayTrace UNINSTALL "leaving pre-uninstall for Tauri cleanup"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  !insertmacro TorrPlayTrace UNINSTALL "entered post-uninstall"
  ${If} $UpdateMode <> 1
    !insertmacro TorrPlayRemovePlayer
  ${EndIf}
  ; Tauri's uninstall registration is shared by installs in different
  ; directories. Match the saved target to this uninstaller's directory.
  !insertmacro TorrPlayReadHelpShortcuts
  !insertmacro TorrPlayUninstallHelpShortcut "${TORRPLAY_HELP_SHORTCUT_EN}" $TorrPlayEnglishHelpShortcutId $TorrPlayEnglishHelpShortcutTarget $TorrPlayEnglishHelpShortcutState
  !insertmacro TorrPlayUninstallHelpShortcut "${TORRPLAY_HELP_SHORTCUT_RU}" $TorrPlayRussianHelpShortcutId $TorrPlayRussianHelpShortcutTarget $TorrPlayRussianHelpShortcutState
  DeleteRegKey /ifempty SHCTX "${TORRPLAY_HELP_SHORTCUT_KEY}"
  DeleteRegKey /ifempty SHCTX "Software\${BUNDLEID}"

  ; Tauri attempts the executable deletion once. A scanner can still have the
  ; newly installed file open after the application itself has stopped.
  Push $R0
  StrCpy $R0 0
  ${While} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ${If} $R0 >= 20
      ${ExitWhile}
    ${EndIf}
    Sleep 500
    Delete "$INSTDIR\${MAINBINARYNAME}.exe"
    IntOp $R0 $R0 + 1
  ${EndWhile}
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    DetailPrint "Could not remove $INSTDIR\${MAINBINARYNAME}.exe"
    SetErrorLevel 1
  ${ElseIf} $R0 > 0
    RMDir "$INSTDIR"
  ${EndIf}
  Pop $R0
  !insertmacro TorrPlayReleaseHelpGate
  RMDir "$INSTDIR"
  !insertmacro TorrPlayTrace UNINSTALL "leaving post-uninstall"
!macroend

Function un.onUninstFailed
  !insertmacro TorrPlayTrace UNINSTALL "NSIS reported uninstall failure"
FunctionEnd
