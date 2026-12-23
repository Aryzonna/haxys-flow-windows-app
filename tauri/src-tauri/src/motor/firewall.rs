//! Verificação real da proteção de firewall dos AppContainers do agente via COM (`INetFwPolicy2`).
//!
//! Confere que o Firewall do Windows está ativo nos perfis ativos e que cada um dos 6 SIDs de
//! `sids_do_agente::SIDS` possui regra habilitada, de saída, de bloqueio, no grupo
//! `Haxys Flow - agente isolado` com `LocalAppPackageId` igual ao SID (`INetFwRule3`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::sids_do_agente::SIDS;

/// Nome e grupo das regras de firewall criadas pelo instalador para os AppContainers do agente.
pub const GRUPO_FIREWALL_AGENTE: &str = "Haxys Flow - agente isolado";

/// Prazo de cache do resultado da consulta COM ao Firewall do Windows (5 minutos).
pub const TTL_CACHE_FIREWALL: Duration = Duration::from_secs(5 * 60);

/// Motivo legível retornado ao usuário quando a proteção de rede do agente está ausente.
pub const MOTIVO_PROTECAO_REDE_AUSENTE: &str =
    "Proteção de rede do agente ausente; reinstale o Haxys Flow.";

/// Estado consolidado do Firewall do Windows e das regras do agente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstadoDoFirewall {
    /// Verdadeiro quando todos os 6 SIDs possuem regra válida, habilitada, saída e bloqueio no grupo.
    pub regras_ok: bool,
    /// Verdadeiro quando todos os perfis de rede ativos têm o Firewall do Windows habilitado.
    pub firewall_ativo: bool,
}

/// Resumo das categorias das redes atualmente conectadas segundo `INetworkListManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstadoDasRedes {
    pub tem_publica: bool,
    pub todas_privadas: bool,
}

/// Fonte abstrata de estado do firewall e das redes conectadas (permite testes determinísticos).
pub trait FontePoliticaRede: Send + Sync {
    fn estado_firewall(&self) -> Result<EstadoDoFirewall, String>;
    fn estado_redes(&self) -> Result<EstadoDasRedes, String>;
}

/// Cache com TTL para evitar enumerar todas as regras COM do firewall a cada abertura de processo.
pub struct CacheEstadoFirewall {
    ttl: Duration,
    entrada: Mutex<Option<(Instant, EstadoDoFirewall)>>,
}

impl CacheEstadoFirewall {
    /// Cria um cache com a janela `ttl` informada.
    pub fn novo(ttl: Duration) -> Self {
        Self {
            ttl,
            entrada: Mutex::new(None),
        }
    }

    /// Retorna o estado em cache se ainda estiver válido ou executa `consultar` e armazena sucessos.
    pub fn obter_ou_consultar<F>(&self, consultar: F) -> Result<EstadoDoFirewall, String>
    where
        F: FnOnce() -> Result<EstadoDoFirewall, String>,
    {
        if let Ok(guarda) = self.entrada.lock() {
            if let Some((instante, estado)) = *guarda {
                if instante.elapsed() < self.ttl {
                    return Ok(estado);
                }
            }
        }
        let estado = consultar()?;
        if let Ok(mut guarda) = self.entrada.lock() {
            *guarda = Some((Instant::now(), estado));
        }
        Ok(estado)
    }
}

/// Descritor puro de uma regra de firewall para validação determinística das propriedades exigidas.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegraFirewallObservada {
    pub grupo: String,
    pub habilitada: bool,
    pub direcao_saida: bool,
    pub acao_bloqueio: bool,
    pub local_app_package_id: Option<String>,
}

fn marcar_sid_se_corresponder(encontrados: &mut [bool; SIDS.len()], sid: &str) {
    let sid = sid.trim();
    if sid.is_empty() {
        return;
    }
    for (idx, esperado) in SIDS.iter().enumerate() {
        if sid.eq_ignore_ascii_case(esperado) {
            encontrados[idx] = true;
        }
    }
}

/// Avalia se todos os 6 SIDs estão cobertos por regras válidas no grupo do agente.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn avaliar_regras_dos_sids<I>(regras: I) -> bool
where
    I: IntoIterator<Item = RegraFirewallObservada>,
{
    let mut encontrados = [false; SIDS.len()];
    for regra in regras {
        if regra.grupo != GRUPO_FIREWALL_AGENTE
            || !regra.habilitada
            || !regra.direcao_saida
            || !regra.acao_bloqueio
        {
            continue;
        }
        if let Some(ref sid) = regra.local_app_package_id {
            marcar_sid_se_corresponder(&mut encontrados, sid);
            if encontrados.iter().all(|&ok| ok) {
                return true;
            }
        }
    }
    encontrados.iter().all(|&ok| ok)
}

/// Aplica a política de abertura de processo conforme o modo de build (`release` vs `debug`).
pub fn avaliar_politica(eh_debug: bool, fonte: &dyn FontePoliticaRede) -> Result<(), String> {
    if eh_debug {
        let precisa_conferir = match fonte.estado_redes() {
            Ok(redes) => redes.tem_publica,
            Err(e) => {
                crate::log_warn!(
                    "motor/processos: falha ao consultar INetworkListManager ({e}); conferindo proteção de firewall"
                );
                true
            }
        };
        if !precisa_conferir {
            return Ok(());
        }
        return match fonte.estado_firewall() {
            Ok(est) if est.regras_ok && est.firewall_ativo => Ok(()),
            Ok(est) => {
                crate::log_warn!(
                    "motor/processos: proteção de rede ausente em debug na rede pública (regras_ok={}, firewall_ativo={})",
                    est.regras_ok,
                    est.firewall_ativo
                );
                Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string())
            }
            Err(e) => {
                crate::log_warn!("motor/processos: falha ao consultar firewall ({e})");
                Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string())
            }
        };
    }

    let estado = match fonte.estado_firewall() {
        Ok(est) => est,
        Err(e) => {
            crate::log_warn!("motor/processos: falha ao consultar firewall ({e})");
            return Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string());
        }
    };
    if !estado.regras_ok {
        crate::log_warn!(
            "motor/processos: regras do grupo '{GRUPO_FIREWALL_AGENTE}' ausentes, desabilitadas ou com SID divergente"
        );
        return Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string());
    }
    if estado.firewall_ativo {
        return Ok(());
    }

    match fonte.estado_redes() {
        Ok(redes) if redes.todas_privadas => {
            crate::log_warn!(
                "motor/processos: Firewall do Windows desligado em perfil ativo, mas todas as redes conectadas são Privadas; abertura permitida"
            );
            Ok(())
        }
        Ok(_) => {
            crate::log_warn!(
                "motor/processos: Firewall do Windows desligado em perfil ativo e há rede não Privada conectada"
            );
            Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string())
        }
        Err(e) => {
            crate::log_warn!(
                "motor/processos: Firewall do Windows desligado e falha ao consultar redes ({e})"
            );
            Err(MOTIVO_PROTECAO_REDE_AUSENTE.to_string())
        }
    }
}

/// Argumento com que o INSTALADOR (elevado) chama o app para criar as regras. Sem PowerShell de
/// propósito: política de script de empresa não atrapalha, e nada do usuário é carregado elevado.
pub const ARGUMENTO_DO_INSTALADOR: &str = "--firewall-do-agente=aplicar";

/// Redes que o agente não pode alcançar: privadas, link-local, CGNAT, multicast e a sub-rede local.
pub const FAIXAS_BLOQUEADAS: &str = "10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,\
100.64.0.0/10,224.0.0.0/4,fc00::/7,fe80::/10,ff00::/8,LocalSubnet";

/// Nome da regra de cada vaga (1 a 6). O desinstalador remove por este nome (hooks.nsh).
pub fn nome_da_regra(vaga: usize) -> String {
    format!("{GRUPO_FIREWALL_AGENTE} {vaga}")
}

/// Se o processo foi chamado pelo instalador, cria as regras e devolve o código de saída.
pub fn atender_instalador<I: IntoIterator<Item = String>>(args: I) -> Option<i32> {
    if !args.into_iter().any(|a| a == ARGUMENTO_DO_INSTALADOR) {
        return None;
    }
    Some(match aplicar_regras() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("firewall do agente: {e}");
            1
        }
    })
}

/// Recria as 6 regras de bloqueio e confere, lendo de volta, que ficaram valendo.
#[cfg(windows)]
fn aplicar_regras() -> Result<(), String> {
    std::thread::spawn(aplicar_regras_com)
        .join()
        .map_err(|_| "thread de criação das regras falhou".to_string())??;
    if estado()?.regras_ok {
        Ok(())
    } else {
        Err("as regras foram criadas, mas não aparecem válidas na leitura".into())
    }
}

#[cfg(not(windows))]
fn aplicar_regras() -> Result<(), String> {
    Err("só no Windows".into())
}

#[cfg(windows)]
fn aplicar_regras_com() -> Result<(), String> {
    use windows::core::{Interface, BSTR};
    use windows::Win32::Foundation::VARIANT_TRUE;
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, INetFwRule3, NetFwPolicy2, NetFwRule, NET_FW_ACTION_BLOCK,
        NET_FW_PROFILE2_ALL, NET_FW_RULE_DIR_OUT,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

    // Thread própria que termina em seguida: não precisa de CoUninitialize.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("CoInitializeEx falhou: {e}"))?;
    let policy: INetFwPolicy2 = unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL) }
        .map_err(|e| format!("Firewall do Windows indisponível: {e}"))?;
    let regras = unsafe { policy.Rules() }.map_err(|e| format!("falha ao abrir as regras: {e}"))?;

    for (i, sid) in SIDS.iter().enumerate() {
        let nome = BSTR::from(nome_da_regra(i + 1));
        // Remove(nome) tira UMA por vez, e nome que não existe também devolve Ok.
        for _ in 0..4 {
            let _ = unsafe { regras.Remove(&nome) };
        }
        let criar = || -> windows::core::Result<()> {
            unsafe {
                let regra: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_ALL)?;
                regra.SetName(&nome)?;
                regra.SetDescription(&BSTR::from(
                    "Impede que os agentes do Haxys Flow alcancem a rede local deste computador.",
                ))?;
                regra.SetGrouping(&BSTR::from(GRUPO_FIREWALL_AGENTE))?;
                regra.SetDirection(NET_FW_RULE_DIR_OUT)?;
                regra.SetAction(NET_FW_ACTION_BLOCK)?;
                regra.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
                regra.SetRemoteAddresses(&BSTR::from(FAIXAS_BLOQUEADAS))?;
                regra
                    .cast::<INetFwRule3>()?
                    .SetLocalAppPackageId(&BSTR::from(*sid))?;
                regra.SetEnabled(VARIANT_TRUE)?;
                regras.Add(&regra)
            }
        };
        criar().map_err(|e| format!("falha ao criar a regra {}: {e}", i + 1))?;
    }
    Ok(())
}

/// Consulta `INetFwPolicy2` em uma thread dedicada com COM inicializado.
#[cfg(windows)]
pub fn estado() -> Result<EstadoDoFirewall, String> {
    std::thread::spawn(consultar_estado_com)
        .join()
        .map_err(|_| "thread de consulta ao Firewall do Windows falhou".to_string())?
}

#[cfg(not(windows))]
pub fn estado() -> Result<EstadoDoFirewall, String> {
    Ok(EstadoDoFirewall {
        regras_ok: true,
        firewall_ativo: true,
    })
}

#[cfg(windows)]
fn consultar_estado_com() -> Result<EstadoDoFirewall, String> {
    use windows::core::Interface;
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK, VARIANT_FALSE};
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, INetFwRule3, NetFwPolicy2, NET_FW_ACTION_BLOCK,
        NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC,
        NET_FW_RULE_DIR_OUT,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_DISPATCH, VT_UNKNOWN};

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct VariantSliceGuard<'a>(&'a mut [VARIANT]);
    impl Drop for VariantSliceGuard<'_> {
        fn drop(&mut self) {
            for var in self.0.iter_mut() {
                unsafe {
                    let _ = VariantClear(var);
                }
            }
        }
    }

    fn extrair_regra(var: &VARIANT) -> Option<INetFwRule> {
        let vt = unsafe { var.Anonymous.Anonymous.vt };
        if vt == VT_DISPATCH {
            unsafe {
                var.Anonymous
                    .Anonymous
                    .Anonymous
                    .pdispVal
                    .as_ref()
                    .and_then(|d| d.cast::<INetFwRule>().ok())
            }
        } else if vt == VT_UNKNOWN {
            unsafe {
                var.Anonymous
                    .Anonymous
                    .Anonymous
                    .punkVal
                    .as_ref()
                    .and_then(|u| u.cast::<INetFwRule>().ok())
            }
        } else {
            None
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let precisa_uninit = if hr == S_OK || hr == S_FALSE {
        true
    } else if hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(format!("CoInitializeEx falhou: {hr:?}"));
    };
    let _com_guard = ComGuard(precisa_uninit);

    let policy: INetFwPolicy2 = unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL) }
        .map_err(|e| format!("CoCreateInstance(NetFwPolicy2) falhou: {e}"))?;

    let perfis_ativos = unsafe { policy.CurrentProfileTypes() }
        .map_err(|e| format!("INetFwPolicy2::CurrentProfileTypes falhou: {e}"))?;

    let perfis = [
        NET_FW_PROFILE2_DOMAIN,
        NET_FW_PROFILE2_PRIVATE,
        NET_FW_PROFILE2_PUBLIC,
    ];
    let mut algum_perfil_ativo = false;
    let mut firewall_ativo = true;
    for perfil in perfis {
        if (perfis_ativos & perfil.0) != 0 {
            algum_perfil_ativo = true;
            let habilitado = unsafe { policy.get_FirewallEnabled(perfil) }.map_err(|e| {
                format!(
                    "INetFwPolicy2::get_FirewallEnabled({}) falhou: {e}",
                    perfil.0
                )
            })?;
            if habilitado == VARIANT_FALSE {
                firewall_ativo = false;
            }
        }
    }
    if !algum_perfil_ativo {
        firewall_ativo = false;
    }

    let rules = unsafe { policy.Rules() }
        .map_err(|e| format!("INetFwPolicy2::Rules falhou: {e}"))?;
    let enum_unk = unsafe { rules._NewEnum() }
        .map_err(|e| format!("INetFwRules::_NewEnum falhou: {e}"))?;
    let enum_var: IEnumVARIANT = enum_unk
        .cast()
        .map_err(|e| format!("QueryInterface(IEnumVARIANT) falhou: {e}"))?;

    let mut sids_encontrados = [false; SIDS.len()];
    let mut batch: [VARIANT; 16] = std::array::from_fn(|_| VARIANT::default());

    loop {
        let mut fetched = 0u32;
        let hr_next = unsafe { enum_var.Next(&mut batch, &mut fetched) };
        if hr_next.is_err() {
            return Err(format!("IEnumVARIANT::Next falhou: {hr_next:?}"));
        }
        let count = (fetched as usize).min(batch.len());
        if count == 0 {
            break;
        }
        let guarda = VariantSliceGuard(&mut batch[..count]);
        for var in guarda.0.iter() {
            let Some(regra) = extrair_regra(var) else {
                continue;
            };
            let Ok(grupo) = (unsafe { regra.Grouping() }) else {
                continue;
            };
            let Ok(grupo_str) = String::try_from(&grupo) else {
                continue;
            };
            if grupo_str != GRUPO_FIREWALL_AGENTE {
                continue;
            }
            let Ok(habilitada) = (unsafe { regra.Enabled() }) else {
                continue;
            };
            if habilitada == VARIANT_FALSE {
                continue;
            }
            let Ok(direcao) = (unsafe { regra.Direction() }) else {
                continue;
            };
            if direcao != NET_FW_RULE_DIR_OUT {
                continue;
            }
            let Ok(acao) = (unsafe { regra.Action() }) else {
                continue;
            };
            if acao != NET_FW_ACTION_BLOCK {
                continue;
            }
            let Ok(regra3) = regra.cast::<INetFwRule3>() else {
                continue;
            };
            let Ok(pkg_sid) = (unsafe { regra3.LocalAppPackageId() }) else {
                continue;
            };
            let Ok(pkg_sid_str) = String::try_from(&pkg_sid) else {
                continue;
            };
            marcar_sid_se_corresponder(&mut sids_encontrados, &pkg_sid_str);
            if sids_encontrados.iter().all(|&ok| ok) {
                return Ok(EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo,
                });
            }
        }
        if hr_next == S_FALSE {
            break;
        }
    }

    Ok(EstadoDoFirewall {
        regras_ok: sids_encontrados.iter().all(|&ok| ok),
        firewall_ativo,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct FonteFalsa {
        firewall: Result<EstadoDoFirewall, String>,
        redes: Result<EstadoDasRedes, String>,
    }

    impl FontePoliticaRede for FonteFalsa {
        fn estado_firewall(&self) -> Result<EstadoDoFirewall, String> {
            self.firewall.clone()
        }

        fn estado_redes(&self) -> Result<EstadoDasRedes, String> {
            self.redes.clone()
        }
    }

    #[test]
    fn so_o_argumento_exato_do_instalador_aciona_a_criacao() {
        for args in [vec![], vec!["--autostart"], vec!["--firewall-do-agente=outra"], vec!["--firewall-do-agente"]] {
            assert_eq!(atender_instalador(args.into_iter().map(String::from)), None);
        }
        assert_eq!(nome_da_regra(1), "Haxys Flow - agente isolado 1");
    }

    fn seis_regras_validas() -> Vec<RegraFirewallObservada> {
        SIDS.iter()
            .map(|sid| RegraFirewallObservada {
                grupo: GRUPO_FIREWALL_AGENTE.to_string(),
                habilitada: true,
                direcao_saida: true,
                acao_bloqueio: true,
                local_app_package_id: Some((*sid).to_string()),
            })
            .collect()
    }

    #[test]
    fn avalia_regras_dos_seis_sids() {
        assert!(avaliar_regras_dos_sids(seis_regras_validas()));

        // Regra ausente (apenas 5 SIDs)
        let mut faltando = seis_regras_validas();
        faltando.pop();
        assert!(!avaliar_regras_dos_sids(faltando));

        // Regra desabilitada
        let mut desabilitada = seis_regras_validas();
        desabilitada[2].habilitada = false;
        assert!(!avaliar_regras_dos_sids(desabilitada));

        // Regra com SID errado
        let mut sid_errado = seis_regras_validas();
        sid_errado[4].local_app_package_id = Some("S-1-15-2-1-2-3-4-5-6-7".to_string());
        assert!(!avaliar_regras_dos_sids(sid_errado));

        // Regra com grupo errado, entrada ou permissão em vez de bloqueio
        let mut grupo_errado = seis_regras_validas();
        grupo_errado[0].grupo = "Outro grupo".to_string();
        assert!(!avaliar_regras_dos_sids(grupo_errado));

        let mut entrada = seis_regras_validas();
        entrada[1].direcao_saida = false;
        assert!(!avaliar_regras_dos_sids(entrada));

        let mut permitir = seis_regras_validas();
        permitir[3].acao_bloqueio = false;
        assert!(!avaliar_regras_dos_sids(permitir));
    }

    #[test]
    fn cache_estado_firewall_respeita_ttl_e_nao_cacheia_erro() {
        let chamadas = AtomicUsize::new(0);
        let cache = CacheEstadoFirewall::novo(Duration::from_millis(30));

        assert!(cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Err("falha transitoria".into())
            })
            .is_err());
        assert_eq!(chamadas.load(Ordering::SeqCst), 1);

        let est = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(EstadoDoFirewall {
                    regras_ok: false,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(!est.regras_ok);
        assert_eq!(chamadas.load(Ordering::SeqCst), 2);

        let em_cache = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(!em_cache.regras_ok);
        assert_eq!(chamadas.load(Ordering::SeqCst), 2);

        std::thread::sleep(Duration::from_millis(45));
        let atualizado = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(atualizado.regras_ok);
        assert_eq!(chamadas.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn politica_release_e_debug_cobre_regras_e_firewall_desligado() {
        let ok_fw = EstadoDoFirewall {
            regras_ok: true,
            firewall_ativo: true,
        };
        let fw_desligado = EstadoDoFirewall {
            regras_ok: true,
            firewall_ativo: false,
        };
        let sem_regras = EstadoDoFirewall {
            regras_ok: false,
            firewall_ativo: true,
        };
        let rede_privada = EstadoDasRedes {
            tem_publica: false,
            todas_privadas: true,
        };
        let rede_publica = EstadoDasRedes {
            tem_publica: true,
            todas_privadas: false,
        };
        let rede_dominio = EstadoDasRedes {
            tem_publica: false,
            todas_privadas: false,
        };

        // Release: regra ausente/desabilitada/SID errado sempre recusa, mesmo em rede privada
        let err = avaliar_politica(
            false,
            &FonteFalsa {
                firewall: Ok(sem_regras),
                redes: Ok(rede_privada),
            },
        )
        .unwrap_err();
        assert_eq!(err, MOTIVO_PROTECAO_REDE_AUSENTE);

        // Release: firewall ativo + 6 regras sempre abre
        assert!(avaliar_politica(
            false,
            &FonteFalsa {
                firewall: Ok(ok_fw),
                redes: Ok(rede_publica),
            },
        )
        .is_ok());

        // Release: firewall desligado só abre se todas as redes conectadas forem Privadas
        assert!(avaliar_politica(
            false,
            &FonteFalsa {
                firewall: Ok(fw_desligado),
                redes: Ok(rede_privada),
            },
        )
        .is_ok());
        assert_eq!(
            avaliar_politica(
                false,
                &FonteFalsa {
                    firewall: Ok(fw_desligado),
                    redes: Ok(rede_publica),
                },
            )
            .unwrap_err(),
            MOTIVO_PROTECAO_REDE_AUSENTE
        );
        assert_eq!(
            avaliar_politica(
                false,
                &FonteFalsa {
                    firewall: Ok(fw_desligado),
                    redes: Ok(rede_dominio),
                },
            )
            .unwrap_err(),
            MOTIVO_PROTECAO_REDE_AUSENTE
        );

        // Debug: exige só em rede Pública
        assert!(avaliar_politica(
            true,
            &FonteFalsa {
                firewall: Ok(sem_regras),
                redes: Ok(rede_privada),
            },
        )
        .is_ok());
        assert_eq!(
            avaliar_politica(
                true,
                &FonteFalsa {
                    firewall: Ok(sem_regras),
                    redes: Ok(rede_publica),
                },
            )
            .unwrap_err(),
            MOTIVO_PROTECAO_REDE_AUSENTE
        );
        assert_eq!(
            avaliar_politica(
                true,
                &FonteFalsa {
                    firewall: Ok(fw_desligado),
                    redes: Ok(rede_publica),
                },
            )
            .unwrap_err(),
            MOTIVO_PROTECAO_REDE_AUSENTE
        );
        assert!(avaliar_politica(
            true,
            &FonteFalsa {
                firewall: Ok(ok_fw),
                redes: Ok(rede_publica),
            },
        )
        .is_ok());
    }
}
