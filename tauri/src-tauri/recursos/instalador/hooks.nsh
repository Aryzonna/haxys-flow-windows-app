!define HAXYS_INSTALADOR_DIR "${__FILEDIR__}"

!macro _HAXYS_EXECUTAR_FIREWALL ARGS
  InitPluginsDir
  Push $OUTDIR
  SetOutPath "$PLUGINSDIR"
  File "${HAXYS_INSTALADOR_DIR}\firewall.ps1"
  nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\firewall.ps1" ${ARGS}'
  Pop $0
  ${If} $0 != "0"
    DetailPrint "Aviso: configuracao de firewall do agente falhou ($0); seguindo instalacao."
  ${EndIf}
  Pop $0
  SetOutPath $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro _HAXYS_EXECUTAR_FIREWALL ""
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    !insertmacro _HAXYS_EXECUTAR_FIREWALL "-Remover"
  ${EndIf}
!macroend
