; Hooks for the NSIS installer (bundle.windows.nsis.installerHooks).

!macro NSIS_HOOK_PREINSTALL
  ; Close every running copy (an older install, or the tray app started at
  ; sign-in from another folder). Otherwise starting the new version only
  ; brings up the old window, because the app allows a single instance.
  nsExec::Exec 'taskkill /F /IM ${MAINBINARYNAME}.exe'
  Pop $0
  Sleep 800
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; If sign-in start is on, point it at this install (it may name an older copy).
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "FastFileSearch"
  ${If} $0 != ""
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "FastFileSearch" '"$INSTDIR\${MAINBINARYNAME}.exe" --tray'
  ${EndIf}
!macroend
