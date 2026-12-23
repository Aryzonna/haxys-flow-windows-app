//! Nomes e SIDs determinísticos dos AppContainers do agente bloqueados no firewall pelo instalador.
//!
//! Os SIDs são derivados por `DeriveAppContainerSidFromAppContainerName` a partir dos nomes
//! `HaxysFlow.Agente.1` .. `HaxysFlow.Agente.6`; as regras de firewall são criadas para eles em `firewall.rs`.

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

    #[test]
    fn derivacao_dos_sids_bate_com_as_constantes() {
        for (nome, sid_esperado) in NOMES.iter().zip(SIDS.iter()) {
            assert_eq!(derivar_sid(nome), *sid_esperado, "SID divergente para {nome}");
        }
    }

    /// O que o instalador chama e apaga tem de ser exatamente o que `firewall.rs` cria.
    #[test]
    fn hooks_nsh_combina_com_o_que_o_app_cria() {
        use super::super::firewall::{nome_da_regra, ARGUMENTO_DO_INSTALADOR};

        let caminho = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("recursos")
            .join("instalador")
            .join("hooks.nsh");
        let nsh = std::fs::read_to_string(&caminho).expect("ler hooks.nsh").replace("\r\n", "\n");

        assert!(nsh.contains(&format!("\"$INSTDIR\\haxys-flow.exe\" {ARGUMENTO_DO_INSTALADOR}")));
        assert!(nsh.contains(&format!(
            "delete rule name=\"{}\"",
            nome_da_regra(7).replace('7', "${VAGA}")
        )));
        for vaga in 1..=SIDS.len() {
            assert!(nsh.contains(&format!("!insertmacro _HAXYS_REMOVER_REGRA {vaga}\n")), "vaga {vaga}");
        }
        assert!(!nsh.to_lowercase().contains("powershell.exe"), "nada de script elevado");
        assert!(!nsh.contains("RMDir"), "RMDir pode seguir junction");
        assert!(nsh.contains("!macro NSIS_HOOK_POSTINSTALL"));
        assert!(nsh.contains("!macro NSIS_HOOK_POSTUNINSTALL"));
        assert!(!nsh.contains("NSIS_HOOK_PREUNINSTALL"), "cancelar deixaria o app sem regra");
        assert!(nsh.contains("$UpdateMode <> 1"));
        assert!(nsh.contains("$DeleteAppDataCheckboxState = 1"));
        assert!(nsh.contains("/c rmdir /s /q"));
    }
}
