; TermPocket: NSIS installer hooks (tauri.conf.json bundle > windows > nsis > installerHooks),
; included near the top of Tauri's installer.nsi template.
;
; Installing over an older version is an update in place. Tauri's installer shows an "Already
; installed" page when it finds TermPocket's Apps entry, with "Uninstall before installing"
; selected for an upgrade: that would run the old uninstaller first. For an upgrade this hook skips
; the page, so the installer copies the new version over the old one (as the in-app updater does
; with /UPDATE): settings, data and terminals are untouched, and the old uninstaller never runs.
; Installing the same version again (repair or uninstall) or an older one keeps the page.
;
; The in-app updater runs this installer quietly (tauri.conf.json installMode "quiet": /S /UPDATE
; /R /ARGS ...): no window, the old version is never uninstalled first, and the template's
; .onInstSuccess starts the new version with the same arguments. The updater quits TermPocket
; before the installer starts, and nothing in the template starts it again when the install fails,
; so .onInstFailed (below) starts the installed version again: a failed update never leaves
; TermPocket not running.
;
; The old PowerShell install of TermPocket (scripts/install.ps1) wrote the same Apps entry
; (HKCU ... \Uninstall\TermPocket) with scripts\uninstall.ps1 as its uninstaller, which ends that
; install's terminals. The page is skipped for it too: the app moves that install in itself
; (migration, apps/desktop/README.md), and its uninstaller is never run from here.
;
; How: the page (PageReinstall in Tauri's pages\reinstall.nsh) leaves itself out when it finds no
; Apps entry under SHCTX. For a skipped page .onGUIInit (MUI's custom GUI init function, which runs
; before the first page) points SHCTX at HKLM, where this per-user install (installMode
; currentUser) has no entry; the first thing the Install section does (NSIS_HOOK_PREINSTALL) is to
; point it back at HKCU, before anything is written. The function is defined in
; NSIS_HOOK_PREFINISHPAGE, which the template inserts at the top level after its own variables
; ($PassiveMode, $UpdateMode, $CmdLineInstallDir) and plugins exist. That hook needs a recent Tauri
; CLI (2.13.1 has it; apps/desktop/package.json asks for ^2.13.1): with an older one makensis stops
; with "function TpGuiInit not found" rather than building an installer without this.
;
; No hook here (or anywhere) ends terminals: the terminal host (termpocket-ptyd) runs from the data
; folder, not from the install folder, and keeps running through installs, updates and uninstalls.

Var TpSkippedReinstall
Var TpUninstaller
Var TpFound
Var TpInstalledVersion
Var TpVersionOrder
Var TpLaunchArgs

!define MUI_CUSTOMFUNCTION_GUIINIT TpGuiInit

!macro NSIS_HOOK_PREFINISHPAGE
  Function TpGuiInit
    StrCpy $TpSkippedReinstall 0
    ; The updater (/UPDATE) and passive installs already go on without the page and without
    ; uninstalling.
    ${If} $PassiveMode = 1
    ${OrIf} $UpdateMode = 1
      Return
    ${EndIf}
    ReadRegStr $TpUninstaller SHCTX "${UNINSTKEY}" "UninstallString"
    ${If} $TpUninstaller == ""
      Return
    ${EndIf}
    ; The old PowerShell install: never run its uninstaller from here. The template took the
    ; previous install folder from that entry's uninstaller command (a powershell.exe command line,
    ; not a folder): install into the app's own default folder instead (unless /D= gave one).
    ${StrCase} $TpUninstaller $TpUninstaller "L"
    ${StrLoc} $TpFound $TpUninstaller "uninstall.ps1" ">"
    ${If} $TpFound != ""
      ${If} $CmdLineInstallDir == ""
        StrCpy $INSTDIR "$LOCALAPPDATA\${PRODUCTNAME}"
      ${EndIf}
      Goto tp_skip_page
    ${EndIf}
    ReadRegStr $TpInstalledVersion SHCTX "${UNINSTKEY}" "DisplayVersion"
    ${If} $TpInstalledVersion == ""
      Return
    ${EndIf}
    nsis_tauri_utils::SemverCompare "${VERSION}" $TpInstalledVersion
    Pop $TpVersionOrder
    ; 1: this installer is newer. 0 (same version) and -1 (older) keep the page.
    ${If} $TpVersionOrder <> 1
      Return
    ${EndIf}
    tp_skip_page:
    StrCpy $TpSkippedReinstall 1
    SetShellVarContext all
  FunctionEnd

  ; A failed update (/UPDATE, quiet or passive) starts the installed version again: the updater
  ; already quit TermPocket, and the template's .onInstSuccess restarts it only on success.
  Function .onInstFailed
    ${If} $UpdateMode = 1
    ${AndIf} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      ClearErrors
      ${GetOptions} $InstallerArgs "/ARGS" $TpLaunchArgs
      ${If} ${Errors}
        StrCpy $TpLaunchArgs ""
      ${EndIf}
      nsis_tauri_utils::RunAsUser "$INSTDIR\${MAINBINARYNAME}.exe" "$TpLaunchArgs"
    ${EndIf}
  FunctionEnd
!macroend

!macro NSIS_HOOK_PREINSTALL
  ; Back to this per-user install's registry and folders before anything is written.
  ${If} $TpSkippedReinstall = 1
    SetShellVarContext current
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; From M7 the app bundles no Node. An update over 0.8 or older copies the new files over the old
  ; ones and runs no old uninstaller (above), so that version's engine folder (node.exe and the
  ; agent) would stay in the install folder for good. Remove it, only when it is ours (it holds
  ; node.exe). Nothing runs from it: the engine ran from a copy in the data folder's runtime\
  ; (engine-<version>), which the app itself removes (frontdoor.rs gc_engine_runtimes).
  ${If} ${FileExists} "$INSTDIR\engine\node.exe"
    RMDir /r "$INSTDIR\engine"
  ${EndIf}
!macroend
