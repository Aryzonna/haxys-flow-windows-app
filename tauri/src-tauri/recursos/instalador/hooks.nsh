!macro _HAXYS_RESOLVER_POWERSHELL
  StrCpy $1 "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
  ${If} ${FileExists} "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
    StrCpy $1 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
  ${EndIf}
!macroend

!macro _HAXYS_APLICAR_REGRA_SID NOME_REGRA SID
  nsExec::ExecToLog `"$1" -NoProfile -NonInteractive -Command "$$env:PSModulePath = \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\";$$ErrorActionPreference='Stop';Import-Module \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\NetSecurity\NetSecurity.psd1\";$$g='Haxys Flow - agente isolado';$$n='${NOME_REGRA}';$$l=$$n+'-LocalSubnet';$$s='${SID}';$$a='10.0.0.0/8','172.16.0.0/12','192.168.0.0/16','169.254.0.0/16','100.64.0.0/10','224.0.0.0/4','fc00::/7','fe80::/10','ff00::/8';function r($$x,$$y){$$p=@{Direction='Outbound';Action='Block';Profile='Any';Package=$$s;RemoteAddress=$$y};if(Get-NetFirewallRule -Name $$x -EA 0){Set-NetFirewallRule -Name $$x -NewDisplayName $$g -Enabled True @p}else{$$null=New-NetFirewallRule -Name $$x -DisplayName $$g -Group $$g @p}};try{r $$n ($$a+'LocalSubnet');Remove-NetFirewallRule -Name $$l -EA 0}catch{r $$n $$a;r $$l 'LocalSubnet'}"`
  Pop $0
  ${If} $0 != "0"
    DetailPrint "Aviso: configuracao de firewall do agente (${NOME_REGRA}) falhou ($0); seguindo instalacao."
    StrCpy $2 "1"
  ${EndIf}
!macroend

!macro _HAXYS_LIMPAR_REGRAS_ANTIGAS
  nsExec::ExecToLog `"$1" -NoProfile -NonInteractive -Command "$$env:PSModulePath = \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\";$$ErrorActionPreference='Stop';Import-Module \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\NetSecurity\NetSecurity.psd1\";Get-NetFirewallRule -Group 'Haxys Flow - agente isolado' -EA 0|Where-Object{$$_.Name -notmatch '^HaxysFlow-Agente-[1-6](-LocalSubnet)?$$'}|Remove-NetFirewallRule"`
  Pop $0
  ${If} $0 != "0"
    DetailPrint "Aviso: limpeza de regras antigas de firewall do agente falhou ($0); seguindo instalacao."
    StrCpy $2 "1"
  ${EndIf}
!macroend

!macro _HAXYS_INSTALAR_FIREWALL
  Push $0
  Push $1
  Push $2
  !insertmacro _HAXYS_RESOLVER_POWERSHELL
  StrCpy $2 "0"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-1" "S-1-15-2-2161703272-637609587-2657860022-3694716476-2407013373-453672763-1338619998"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-2" "S-1-15-2-1064565724-1440494803-3131686316-3218344868-1725980656-3188042512-2538040608"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-3" "S-1-15-2-1072111598-58408211-1763189605-1844552466-1282441704-4166799375-3173903218"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-4" "S-1-15-2-3387554059-3963959531-69335369-3739126082-1935155490-1510691949-9989088"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-5" "S-1-15-2-2206560660-355324228-455604637-2197380177-358544823-3048129453-76498340"
  !insertmacro _HAXYS_APLICAR_REGRA_SID "HaxysFlow-Agente-6" "S-1-15-2-1769173200-4045454108-380269193-1146106582-2069606126-938530903-446008384"
  ${If} $2 == "0"
    !insertmacro _HAXYS_LIMPAR_REGRAS_ANTIGAS
  ${EndIf}
  SetRegView 64
  ${If} $2 == "0"
    WriteRegDWORD HKLM "Software\Haxys\Flow" "FirewallDoAgente" 0
  ${Else}
    WriteRegDWORD HKLM "Software\Haxys\Flow" "FirewallDoAgente" 1
  ${EndIf}
  SetRegView lastused
  Pop $2
  Pop $1
  Pop $0
!macroend

!macro _HAXYS_REMOVER_FIREWALL
  Push $0
  Push $1
  !insertmacro _HAXYS_RESOLVER_POWERSHELL
  nsExec::ExecToLog `"$1" -NoProfile -NonInteractive -Command "$$env:PSModulePath = \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\";$$ErrorActionPreference='Stop';Import-Module \"$$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\NetSecurity\NetSecurity.psd1\";Get-NetFirewallRule -Group 'Haxys Flow - agente isolado' -EA 0|Remove-NetFirewallRule"`
  Pop $0
  ${If} $0 != "0"
    DetailPrint "Aviso: remocao de firewall do agente falhou ($0); seguindo desinstalacao."
  ${EndIf}
  Pop $1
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
