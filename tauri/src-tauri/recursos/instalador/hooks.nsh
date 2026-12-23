; As regras de firewall do agente são criadas pelo PRÓPRIO app, chamado aqui com privilégio
; (src/motor/firewall.rs). Sem PowerShell: política de script não atrapalha.
!macro _HAXYS_INSTALAR_FIREWALL
  Push $0
  nsExec::ExecToLog '"$INSTDIR\haxys-flow.exe" --firewall-do-agente=aplicar'
  Pop $0
  SetRegView 64
  ${If} $0 == "0"
    WriteRegDWORD HKLM "Software\Haxys\Flow" "FirewallDoAgente" 0
  ${Else}
    DetailPrint "Aviso: protecao de rede do agente falhou ($0); seguindo instalacao."
    WriteRegDWORD HKLM "Software\Haxys\Flow" "FirewallDoAgente" 1
  ${EndIf}
  SetRegView lastused
  Pop $0
!macroend

; Roda depois de o app ter sido apagado, por isso é o netsh, e pelo nome exato de cada regra.
!macro _HAXYS_REMOVER_REGRA VAGA
  nsExec::ExecToLog '"$SYSDIR\netsh.exe" advfirewall firewall delete rule name="Haxys Flow - agente isolado ${VAGA}"'
  Pop $0
!macroend

!macro _HAXYS_REMOVER_FIREWALL
  Push $0
  !insertmacro _HAXYS_REMOVER_REGRA 1
  !insertmacro _HAXYS_REMOVER_REGRA 2
  !insertmacro _HAXYS_REMOVER_REGRA 3
  !insertmacro _HAXYS_REMOVER_REGRA 4
  !insertmacro _HAXYS_REMOVER_REGRA 5
  !insertmacro _HAXYS_REMOVER_REGRA 6
  Pop $0
!macroend

!macro _HAXYS_APAGAR_DADOS_BASE
  Push $0
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  ReadEnvStr $2 "SystemDrive"
  ${If} $2 == ""
    StrCpy $2 "$WINDIR" 2
  ${Else}
    StrCpy $2 $2 2
  ${EndIf}
  ClearErrors
  FindFirst $3 $4 "$2\HaxysFlow-????????"
  ${DoWhile} $4 != ""
    StrLen $5 $4
    ${If} $5 = 18
      StrCpy $6 $4 10
      ${If} $6 == "HaxysFlow-"
        StrCpy $8 1
        ${For} $6 10 17
          StrCpy $7 $4 1 $6
          ${If} $7 S!= "0"
          ${AndIf} $7 S!= "1"
          ${AndIf} $7 S!= "2"
          ${AndIf} $7 S!= "3"
          ${AndIf} $7 S!= "4"
          ${AndIf} $7 S!= "5"
          ${AndIf} $7 S!= "6"
          ${AndIf} $7 S!= "7"
          ${AndIf} $7 S!= "8"
          ${AndIf} $7 S!= "9"
          ${AndIf} $7 S!= "a"
          ${AndIf} $7 S!= "b"
          ${AndIf} $7 S!= "c"
          ${AndIf} $7 S!= "d"
          ${AndIf} $7 S!= "e"
          ${AndIf} $7 S!= "f"
          ${AndIf} $7 S!= "A"
          ${AndIf} $7 S!= "B"
          ${AndIf} $7 S!= "C"
          ${AndIf} $7 S!= "D"
          ${AndIf} $7 S!= "E"
          ${AndIf} $7 S!= "F"
            StrCpy $8 0
            ${Break}
          ${EndIf}
        ${Next}
        ${If} $8 = 1
          nsExec::ExecToLog '"$SYSDIR\cmd.exe" /c rmdir /s /q "$2\$4"'
          Pop $0
          ${If} $0 != "0"
            DetailPrint "Aviso: falha ao remover pasta de dados do agente ($2\$4, codigo $0)."
          ${EndIf}
        ${EndIf}
      ${EndIf}
    ${EndIf}
    ClearErrors
    FindNext $3 $4
  ${Loop}
  ${If} $3 != ""
    FindClose $3
  ${EndIf}
  Pop $8
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro _HAXYS_INSTALAR_FIREWALL
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    !insertmacro _HAXYS_REMOVER_FIREWALL
    SetRegView 64
    DeleteRegValue HKLM "Software\Haxys\Flow" "FirewallDoAgente"
    DeleteRegKey /ifempty HKLM "Software\Haxys\Flow"
    DeleteRegKey /ifempty HKLM "Software\Haxys"
    SetRegView lastused
    ${If} $DeleteAppDataCheckboxState = 1
      !insertmacro _HAXYS_APAGAR_DADOS_BASE
    ${EndIf}
  ${EndIf}
!macroend
