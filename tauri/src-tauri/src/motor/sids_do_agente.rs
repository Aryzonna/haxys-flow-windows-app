//! Nomes e SIDs determinísticos dos AppContainers do agente bloqueados no firewall pelo instalador.
//!
//! Os SIDs são derivados por `DeriveAppContainerSidFromAppContainerName` a partir dos nomes
//! `HaxysFlow.Agente.1` .. `HaxysFlow.Agente.6` e replicados em `recursos/instalador/firewall.ps1`.

/// Nomes fixos dos perfis AppContainer usados pelo pool do agente.
#[allow(dead_code)]
pub const NOMES: [&str; 6] = [
    "HaxysFlow.Agente.1",
    "HaxysFlow.Agente.2",
    "HaxysFlow.Agente.3",
    "HaxysFlow.Agente.4",
    "HaxysFlow.Agente.5",
    "HaxysFlow.Agente.6",
];

/// SIDs determinísticos correspondentes a [`NOMES`].
#[allow(dead_code)]
pub const SIDS: [&str; 6] = [
    "S-1-15-2-2161703272-637609587-2657860022-3694716476-2407013373-453672763-1338619998",
    "S-1-15-2-1064565724-1440494803-3131686316-3218344868-1725980656-3188042512-2538040608",
    "S-1-15-2-1072111598-58408211-1763189605-1844552466-1282441704-4166799375-3173903218",
    "S-1-15-2-3387554059-3963959531-69335369-3739126082-1935155490-1510691949-9989088",
    "S-1-15-2-2206560660-355324228-455604637-2197380177-358544823-3048129453-76498340",
    "S-1-15-2-1769173200-4045454108-380269193-1146106582-2069606126-938530903-446008384",
];

#[cfg(all(test, windows))]
mod windows_tests {
    use std::path::Path;

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
    use windows::Win32::Security::{FreeSid, PSID};

    use super::{NOMES, SIDS};

    struct SidGuard(PSID);

    impl Drop for SidGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = FreeSid(self.0);
                }
                self.0 = PSID::default();
            }
        }
    }

    struct LocalMemGuard(HLOCAL);

    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = LocalFree(Some(self.0));
                }
                self.0 = HLOCAL::default();
            }
        }
    }

    fn derivar_sid(nome: &str) -> String {
        let mut nome_w: Vec<u16> = nome.encode_utf16().collect();
        nome_w.push(0);

        let sid = unsafe { DeriveAppContainerSidFromAppContainerName(PCWSTR(nome_w.as_ptr())) }
            .expect("DeriveAppContainerSidFromAppContainerName deve ter sucesso");
        let _sid_guard = SidGuard(sid);

        let mut pwstr = PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut pwstr) }
            .expect("ConvertSidToStringSidW deve ter sucesso");
        let _mem_guard = LocalMemGuard(HLOCAL(pwstr.0.cast()));

        unsafe { pwstr.to_string() }.expect("SID UTF-16 deve ser valido")
    }

    const FAIXAS_LOCAIS: [&str; 10] = [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "169.254.0.0/16",
        "100.64.0.0/10",
        "224.0.0.0/4",
        "fc00::/7",
        "fe80::/10",
        "ff00::/8",
        "LocalSubnet",
    ];

    const PRIMEIRA_INSTRUCAO: &str =
        r#"$env:PSModulePath = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules""#;
    const IMPORT_NETSECURITY: &str =
        r#"Import-Module "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules\NetSecurity\NetSecurity.psd1""#;

    fn extrair_sids(texto: &str) -> Vec<String> {
        texto
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .filter(|tok| tok.starts_with("S-1-15-2-"))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn derivacao_dos_sids_bate_com_constantes_e_firewall_ps1() {
        for (nome, sid_esperado) in NOMES.iter().zip(SIDS.iter()) {
            let derivado = derivar_sid(nome);
            assert_eq!(
                derivado, *sid_esperado,
                "SID derivado divergente para {nome}"
            );
        }

        let caminho_ps1 = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("recursos")
            .join("instalador")
            .join("firewall.ps1");
        let conteudo_ps1 = std::fs::read_to_string(&caminho_ps1)
            .expect("deve ler recursos/instalador/firewall.ps1");

        for sid in SIDS {
            assert!(
                conteudo_ps1.contains(sid),
                "firewall.ps1 nao contem o SID {sid}"
            );
        }

        let sids_no_ps1 = extrair_sids(&conteudo_ps1);
        assert_eq!(
            sids_no_ps1.as_slice(),
            &SIDS,
            "lista de SIDs em firewall.ps1 deve coincidir exatamente com SIDS"
        );

        for faixa in FAIXAS_LOCAIS {
            assert!(
                conteudo_ps1.contains(faixa),
                "firewall.ps1 nao contem a faixa {faixa}"
            );
        }

        let corpo_apos_param = conteudo_ps1
            .split_once(')')
            .expect("firewall.ps1 deve ter bloco param(...)")
            .1
            .trim_start();
        assert!(
            corpo_apos_param.starts_with(PRIMEIRA_INSTRUCAO),
            "primeira instrucao executavel de firewall.ps1 deve fixar PSModulePath"
        );
        assert!(
            conteudo_ps1.contains(IMPORT_NETSECURITY),
            "firewall.ps1 deve importar NetSecurity pelo caminho completo"
        );
    }

    #[test]
    fn hooks_nsh_embute_comandos_seguros_sem_ps1_e_com_desinstalacao_limpa() {
        let caminho_nsh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("recursos")
            .join("instalador")
            .join("hooks.nsh");
        let conteudo_nsh = std::fs::read_to_string(&caminho_nsh)
            .expect("deve ler recursos/instalador/hooks.nsh");

        for linha in conteudo_nsh.lines() {
            let aparada = linha.trim_start();
            assert!(
                !(aparada.starts_with("File") && aparada.contains(".ps1")),
                "hooks.nsh nao pode gravar arquivo .ps1: {linha}"
            );
        }
        assert!(
            !conteudo_nsh.contains("firewall.ps1"),
            "hooks.nsh nao pode referenciar firewall.ps1"
        );
        assert!(
            !conteudo_nsh.contains("RMDir"),
            "hooks.nsh nao pode usar RMDir"
        );

        assert!(
            conteudo_nsh.contains("!macro NSIS_HOOK_POSTINSTALL"),
            "hooks.nsh deve definir NSIS_HOOK_POSTINSTALL"
        );
        assert!(
            conteudo_nsh.contains("!macro NSIS_HOOK_POSTUNINSTALL"),
            "hooks.nsh deve definir NSIS_HOOK_POSTUNINSTALL"
        );
        assert!(
            !conteudo_nsh.contains("NSIS_HOOK_PREUNINSTALL"),
            "hooks.nsh nao deve mais usar NSIS_HOOK_PREUNINSTALL"
        );
        assert!(
            conteudo_nsh.contains("$WINDIR\\Sysnative\\WindowsPowerShell\\v1.0\\powershell.exe"),
            "hooks.nsh deve preferir PowerShell 64 bits em Sysnative"
        );
        assert!(
            conteudo_nsh.contains("-NoProfile -NonInteractive -Command"),
            "hooks.nsh deve executar PowerShell inline com -NoProfile -NonInteractive -Command"
        );
        assert!(
            conteudo_nsh.contains("$UpdateMode <> 1"),
            "hooks.nsh deve pular limpeza em UpdateMode"
        );
        assert!(
            conteudo_nsh.contains("$DeleteAppDataCheckboxState = 1"),
            "hooks.nsh deve respeitar DeleteAppDataCheckboxState"
        );
        assert!(
            conteudo_nsh.contains("/c rmdir /s /q"),
            "hooks.nsh deve remover HaxysFlow-* com cmd /c rmdir /s /q"
        );
        assert!(
            conteudo_nsh.contains("DetailPrint"),
            "hooks.nsh deve registrar aviso via DetailPrint quando falhar"
        );
        assert!(
            conteudo_nsh.contains(r#"WriteRegDWORD HKLM "Software\Haxys\Flow" "FirewallDoAgente""#),
            "hooks.nsh deve gravar HKLM\\Software\\Haxys\\Flow FirewallDoAgente"
        );

        let sids_no_nsh = extrair_sids(&conteudo_nsh);
        assert_eq!(
            sids_no_nsh.as_slice(),
            &SIDS,
            "lista de SIDs em hooks.nsh deve coincidir exatamente com SIDS"
        );

        for faixa in FAIXAS_LOCAIS {
            assert!(
                conteudo_nsh.contains(faixa),
                "hooks.nsh nao contem a faixa {faixa}"
            );
        }

        let mut comandos_ps = 0usize;
        for parte in conteudo_nsh.split("-Command \"").skip(1) {
            comandos_ps += 1;
            let desescapado = parte.replace("$$", "$").replace("\\\"", "\"");
            assert!(
                desescapado.starts_with(PRIMEIRA_INSTRUCAO),
                "todo -Command em hooks.nsh deve comecar fixando PSModulePath: {desescapado}"
            );
            assert!(
                desescapado.contains(IMPORT_NETSECURITY),
                "todo -Command em hooks.nsh deve importar NetSecurity pelo caminho completo"
            );
        }
        assert!(
            comandos_ps >= 3,
            "esperava comandos PowerShell inline para aplicar, limpar e remover regras"
        );

        let maior_sid = SIDS.iter().map(|s| s.len()).max().unwrap();
        let exemplo_sid = "S-1-15-2-".to_string() + &"0".repeat(maior_sid - "S-1-15-2-".len());
        for linha in conteudo_nsh.lines() {
            let aparada = linha.trim();
            if aparada.starts_with("nsExec::ExecToLog ") {
                let cmd_expandido = aparada
                    .trim_start_matches("nsExec::ExecToLog ")
                    .trim_matches('`')
                    .trim_matches('\'')
                    .replace("${NOME_REGRA}", "HaxysFlow-Agente-1")
                    .replace("${SID}", &exemplo_sid)
                    .replace("$$", "$")
                    .replace(
                        "$1",
                        r"C:\Windows\Sysnative\WindowsPowerShell\v1.0\powershell.exe",
                    );
                assert!(
                    cmd_expandido.len() < 1024,
                    "comando nsExec excede NSIS_MAX_STRLEN=1024 ({} chars): {cmd_expandido}",
                    cmd_expandido.len()
                );
            }
        }
    }
}
