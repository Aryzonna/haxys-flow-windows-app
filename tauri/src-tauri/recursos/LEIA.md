# Isolamento do agente no PC: o que foi medido (23/12/2026, Windows 11 26300, claude 2.1.353)

- O AppContainer comum lê o HKCU inteiro. Com o SID do usuário **deny-only** no token
  (`CreateRestrictedToken`), o HKCU, o DPAPI, o perfil e os processos do usuário ficam negados.
- Assim o PowerShell 5.1 não abre (8007000e). O **PowerShell 7.6.11** abre com `gancho/gancho.dll`
  em `DOTNET_STARTUP_HOOKS`. O 7.7 não serve: ele não abre programa externo nesse token.
- O Claude só usa o nosso `pwsh` se a pasta estiver **fora** de `C:\Users` e de `C:\ProgramData`.
  Uma pasta própria em `C:\` funciona, sem letra de disco e sem administrador.
- As pastas precisam de ACL para o SID do container **e** para o SID da sessão de logon.
- `medidas/isolamento.ps1` é o lançador usado nas medições; não vai para o app.
- Trocar a versão do PowerShell exige repetir a medição: o gancho mexe num campo interno dele.
- `Remove-Item`, `Move-Item` e `Rename-Item` leem os atributos de `C:\`, negados ao container, e falhavam sempre.
  O gancho responde "é uma pasta" só para a raiz do disco; listar `C:\` continua negado.
- O `curl.exe` desistia (35) por não alcançar a consulta de revogação. O gancho grava `.curlrc` com
  `ssl-revoke-best-effort`: vencido ou falso é recusado, mas um certificado **revogado** passa.
- Mexeu no gancho ou no PowerShell: `cargo test --lib -- --ignored powershell_isolado`.
