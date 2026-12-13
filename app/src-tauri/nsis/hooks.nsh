; Silent WinFsp runtime install / uninstall hooks for DLSS Compositor.
; WinFsp 2.1 (v2.1.25156) ProductCode: {C79D9B29-3AF0-45B3-9DB9-226F3C2D2204}
; Only uninstalls WinFsp if this installer installed it (tracked in HKLM).

!macro NSIS_HOOK_POSTINSTALL
  ${IfNot} ${FileExists} "$PROGRAMFILES32\WinFsp\bin\winfsp-x64.dll"
    ${If} ${FileExists} "$INSTDIR\backend\redist\winfsp.msi"
      DetailPrint "正在安装 WinFsp 内存缓存驱动..."
      nsExec::ExecToLog '"$SYSDIR\msiexec.exe" /i "$INSTDIR\backend\redist\winfsp.msi" /qn /norestart'
      Pop $0
      ${If} $0 == 0
      ${OrIf} $0 == 3010
        WriteRegDWORD HKLM "Software\DLSS Compositor" "InstalledWinFsp" 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ReadRegDWORD $0 HKLM "Software\DLSS Compositor" "InstalledWinFsp"
    ${If} $0 == 1
      DetailPrint "正在卸载 WinFsp 内存缓存驱动..."
      nsExec::ExecToLog '"$SYSDIR\msiexec.exe" /x {C79D9B29-3AF0-45B3-9DB9-226F3C2D2204} /qn /norestart'
      Pop $1
      DeleteRegKey HKLM "Software\DLSS Compositor"
    ${EndIf}
  ${EndIf}
!macroend
