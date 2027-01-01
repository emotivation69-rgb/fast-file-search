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

; ---------------------------------------------------------------------------
; An old MSI install of FastFileSearch: Tauri's setup always runs its MSI
; uninstall, which stops with "needs FastFileSearch.msi" when the original
; file was moved or deleted. Before the first page, offer to remove it with
; tools/remove-old-msi.ps1 instead (shows what it removes, backs up the
; registry, keeps settings and indexes).

Var FfsMsiIndex
Var FfsMsiKey
Var FfsMsiFound
Var FfsMsiVersion
Var FfsMsiFlag

Function FfsFindMsiInstall
  StrCpy $FfsMsiFound ""
  StrCpy $FfsMsiVersion ""
  StrCpy $FfsMsiIndex 0
  SetRegView 64
  ffs_loop:
    EnumRegKey $FfsMsiKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall" $FfsMsiIndex
    StrCmp $FfsMsiKey "" ffs_done
    IntOp $FfsMsiIndex $FfsMsiIndex + 1
    ReadRegStr $0 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\$FfsMsiKey" "DisplayName"
    StrCmp $0 "${PRODUCTNAME}" 0 ffs_loop
    ReadRegDWORD $FfsMsiFlag HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\$FfsMsiKey" "WindowsInstaller"
    IntCmp $FfsMsiFlag 1 0 ffs_loop ffs_loop
    StrCpy $FfsMsiFound $FfsMsiKey
    ReadRegStr $FfsMsiVersion HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\$FfsMsiKey" "DisplayVersion"
  ffs_done:
  SetRegView lastused
FunctionEnd

Function FfsGuiInit
  Push $0
  Call FfsFindMsiInstall
  StrCmp $FfsMsiFound "" ffs_end
  MessageBox MB_YESNO|MB_ICONQUESTION "古い MSI 版の FastFileSearch（$FfsMsiVersion）が入っています。$\r$\n$\r$\n元の FastFileSearch.msi がなくても外せる方法で、先に削除しますか？$\r$\n$\r$\nはい: 管理者の確認のあと、消す内容を表示して確認します。設定とインデックスは残り、レジストリは削除前にデスクトップへバックアップします。$\r$\nいいえ: Windows の通常のアンインストールを使います（元の .msi を求められることがあります）。" IDNO ffs_end
  InitPluginsDir
  File "/oname=$PLUGINSDIR\remove-old-msi.ps1" "${TAURIDIR}\..\..\tools\remove-old-msi.ps1"
  ExecShellWait "runas" "powershell.exe" '-NoProfile -ExecutionPolicy Bypass -File "$PLUGINSDIR\remove-old-msi.ps1" -Pause'
  Call FfsFindMsiInstall
  StrCmp $FfsMsiFound "" 0 +2
  MessageBox MB_ICONINFORMATION "古い MSI 版を削除しました。このまま「Next」で新しい版を入れてください。"
  ffs_end:
  Pop $0
FunctionEnd
!define MUI_CUSTOMFUNCTION_GUIINIT FfsGuiInit
