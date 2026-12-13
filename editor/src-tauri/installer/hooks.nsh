; Steps of the setup that Tauri's own installer script runs at set points (bundle.windows.nsis.installerHooks in tauri.installer.conf.json).

; Before the files are written. An update lays the new files over the old ones and removes none, so an earlier version's Python would stay
; mixed in with the new one: another version's library and standard library, its packages, and wrappers that name the Python of the computer
; that built it. The two Pythons that travel with the program are replaced whole instead. Nothing of the author's is kept in them (their
; compiled files go to the program's data folder, and the narration voice is installed there too).
!macro NSIS_HOOK_PREINSTALL
  RMDir /r "$INSTDIR\python"
  RMDir /r "$INSTDIR\python-narration"
!macroend

; Shortcuts on an update. A hub, an app's own update, or anything that runs this installer with /UPDATE installs over a
; program it finds already there, and Tauri's installer then keeps the shortcuts that exist but makes none. A program whose
; folder was there without any shortcut would stay without a Start menu entry or a desktop icon (Prism Codebook 0.1.1 did,
; 2026-12-12). So when neither shortcut exists after an update, both are made, as a first installation makes them. A
; shortcut the person removed while the other remains is not put back, and /NS still means no shortcuts. The same block is
; in each of the suite's Tauri installers.
!macro SUITE_SHORTCUTS_AFTER_UPDATE
  ${If} $UpdateMode = 1
  ${AndIf} $NoShortcutMode <> 1
  ${AndIfNot} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
  ${AndIfNot} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}.lnk"
  ${AndIfNot} ${FileExists} "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk"
    ; Tauri's own functions make the shortcuts, so they are the same as a first installation's. They make nothing in
    ; update mode, so it is set aside while they run.
    StrCpy $UpdateMode 0
    Call CreateOrUpdateStartMenuShortcut
    Call CreateOrUpdateDesktopShortcut
    StrCpy $UpdateMode 1
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro SUITE_SHORTCUTS_AFTER_UPDATE
!macroend
