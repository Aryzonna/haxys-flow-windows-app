//! Túnel WebSocket de saída entre o app de Windows e o servidor do Flow.
//!
//! Mantém a conexão persistente quando pareado, encaminha mensagens de processo ao
//! `GerenciadorDeProcessos`, envia `ola`/`batida` periódicos e aplica backoff ou tratamento de
//! recusa (401/403/4000/4003).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{oneshot, watch, Notify};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::claude;
use super::cofre;
use super::processos::{self, GerenciadorDeProcessos, MensagemComOrcamento, SaidaComOrcamento};
use super::protocolo::{
    self, EstadoDoClaudeNoOla, MensagemDoComputador, MensagemParaOComputador,
};
use super::terminal;
use super::{EstadoDoClaude, Motor};

const HOST_FLOW_PRODUCAO: &str = "flow2.haxys.com.br";
const MAX_MENSAGEM_BYTES: usize = 16 * 1024 * 1024;
const CAPACIDADE_CANAL_SAIDA: usize = 512;
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_ESCRITA_WS: Duration = Duration::from_secs(10);
const TIMEOUT_ESCRITOR: Duration = Duration::from_secs(2);

const ESPERA_INICIAL_SEG: u64 = 1;
const ESPERA_MAXIMA_SEG: u64 = 60;
const ESPERA_RECUSA_403_SEG: u64 = 10 * 60;
const ESPERA_SUBSTITUIDO_4000_SEG: u64 = 60;
const LIMITE_FALHAS_PROXY: u32 = 5;

const CODIGO_WS_SUBSTITUIDO: u16 = 4000;
const CODIGO_WS_DESVINCULADO: u16 = 4001;
const CODIGO_WS_RECUSADO: u16 = 4003;

const MSG_DESVINCULADO: &str = "Este computador foi desvinculado.";
const MSG_RECUSADO: &str = "Desligado pela agência ou ainda não liberado.";
const MSG_PROXY_SISTEMA: &str = "Sua rede usa proxy; os agentes seguem na nuvem.";

enum FalhaDeConexao {
    Parar,
    Desvinculado401,
    Recusado403,
    Transiente(String),
}

enum MotivoEncerramento {
    Parar,
    Desvinculado,
    Recusado403,
    Substituido4000,
    Queda(String),
}

enum ResultadoEnvio {
    Enviado,
    Parar,
    Falha(&'static str),
}

struct GuardaGerenciador<'a> {
    motor: &'a Motor,
}

impl Drop for GuardaGerenciador<'_> {
    fn drop(&mut self) {
        self.motor.limpar_gerenciador();
    }
}

fn eh_host_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ipv4) = host.parse::<Ipv4Addr>() {
        return ipv4.is_loopback();
    }
    if host.starts_with('[') && host.ends_with(']') {
        if let Ok(ipv6) = host[1..host.len() - 1].parse::<Ipv6Addr>() {
            return ipv6.is_loopback();
        }
    }
    false
}

fn validar_url_tunel(base: &str, permitir_loopback_inseguro: bool) -> Result<String, String> {
    let limpa = base.trim();
    if limpa.is_empty() {
        return Err("URL do servidor vazia.".into());
    }
    let mut url = limpa
        .parse::<tauri::Url>()
        .map_err(|e| format!("URL do servidor inválida: {e}"))?;

    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL do servidor não pode conter credenciais.".into());
    }

    let host = url
        .host_str()
        .ok_or_else(|| "URL do servidor sem host.".to_string())?
        .to_string();

    let esquema_ws = match url.scheme() {
        "https" | "wss" => {
            if !host.eq_ignore_ascii_case(HOST_FLOW_PRODUCAO) {
                return Err(format!(
                    "Host não permitido para o túnel: {host} (esperado {HOST_FLOW_PRODUCAO})."
                ));
            }
            if url.port().is_some() || url.port_or_known_default() != Some(443) {
                return Err("URL de produção deve usar a porta padrão (443).".into());
            }
            "wss"
        }
        "http" | "ws" => {
            if !permitir_loopback_inseguro {
                return Err("Esquema ws/http permitido apenas em modo de depuração.".into());
            }
            if !eh_host_loopback(&host) {
                return Err(format!(
                    "Esquema ws/http permitido apenas para endereço de loopback (recebido {host})."
                ));
            }
            "ws"
        }
        outro => return Err(format!("Esquema de URL não suportado para o túnel: {outro}")),
    };

    url.set_scheme(esquema_ws)
        .map_err(|()| "Falha ao converter esquema da URL para WebSocket.".to_string())?;
    url.set_path(protocolo::CAMINHO_DO_TUNEL);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

/// Valida se a URL pertence ao Flow oficial (`wss`/`https` em `flow2.haxys.com.br` na porta padrão,
/// ou `ws`/`http` em loopback apenas em depuração) e a normaliza para `/motor/tunel`.
pub fn url_do_tunel_permitida(base: &str) -> Result<String, String> {
    validar_url_tunel(base, cfg!(debug_assertions))
}

/// Converte e valida a URL configurada do Flow no endereço WebSocket permitido do túnel (`/motor/tunel`).
pub fn url_do_tunel(base: &str) -> Result<String, String> {
    url_do_tunel_permitida(base)
}

/// Laço principal do túnel: conecta enquanto houver pareamento válido e não houver sinal de parada.
pub async fn executar_laco(motor: Motor, parar_rx: watch::Receiver<bool>) {
    executar_laco_com(
        motor,
        parar_rx,
        Duration::from_secs(ESPERA_INICIAL_SEG),
        Duration::from_secs(ESPERA_MAXIMA_SEG),
        sistema_tem_proxy_configurado,
    )
    .await;
}

async fn executar_laco_com<F>(
    motor: Motor,
    mut parar_rx: watch::Receiver<bool>,
    espera_inicial: Duration,
    espera_maxima: Duration,
    tem_proxy: F,
) where
    F: Fn() -> bool,
{
    let mut espera = espera_inicial;
    let mut falhas_consecutivas: u32 = 0;

    loop {
        if *parar_rx.borrow() {
            break;
        }

        let Some(pareamento) = cofre::ler_pareamento(&motor.pastas().dados) else {
            if motor.ler_token_atual().is_some()
                || cofre::existe_pareamento(&motor.pastas().dados)
            {
                crate::log_warn!(
                    "motor/tunel: pareamento.json ausente ou inválido; apagando token"
                );
                let _ = motor.apagar_token_atual();
            } else {
                crate::log_info!("motor/tunel: pareamento.json ausente; encerrando laço");
            }
            break;
        };
        let Some(token) = motor.ler_token_atual() else {
            crate::log_info!("motor/tunel: token ausente no cofre; encerrando laço");
            break;
        };

        let url_ws = match url_do_tunel_permitida(&pareamento.url) {
            Ok(u) => u,
            Err(e) => {
                crate::log_warn!("motor/tunel: {e}");
                let _ = motor.apagar_token_atual();
                motor.definir_erro(e).await;
                break;
            }
        };

        let versao_app = motor.estado().await.versao_do_app;
        crate::log_info!("motor/tunel: conectando a {url_ws}");

        let ws_stream = match conectar(&url_ws, &token, &versao_app, &mut parar_rx).await {
            Ok(stream) => {
                falhas_consecutivas = 0;
                stream
            }
            Err(FalhaDeConexao::Parar) => break,
            Err(FalhaDeConexao::Desvinculado401) => {
                falhas_consecutivas = 0;
                crate::log_warn!("motor/tunel: recusa 401 — computador desvinculado");
                if !*parar_rx.borrow() {
                    motor.desparear_por_recusa_401(MSG_DESVINCULADO).await;
                }
                break;
            }
            Err(FalhaDeConexao::Recusado403) => {
                falhas_consecutivas = 0;
                crate::log_warn!("motor/tunel: recusa 403 — {MSG_RECUSADO}");
                motor.atualizar_conexao(false, Some(Some(MSG_RECUSADO.to_string()))).await;
                espera = espera_inicial;
                if dormir_interruptivel(Duration::from_secs(ESPERA_RECUSA_403_SEG), &mut parar_rx)
                    .await
                {
                    break;
                }
                continue;
            }
            Err(FalhaDeConexao::Transiente(motivo)) => {
                falhas_consecutivas = falhas_consecutivas.saturating_add(1);
                let msg_erro = mensagem_erro_conexao(falhas_consecutivas, &motivo, &tem_proxy);
                crate::log_warn!(
                    "motor/tunel: falha ao conectar ({motivo}); tentativa {falhas_consecutivas}; nova tentativa em {} s",
                    espera.as_secs()
                );
                motor
                    .atualizar_conexao(false, Some(Some(msg_erro)))
                    .await;
                let dormir = espera;
                espera = (espera * 2).min(espera_maxima);
                if dormir_interruptivel(dormir, &mut parar_rx).await {
                    break;
                }
                continue;
            }
        };

        espera = espera_inicial;
        let motivo = conduzir_conexao(&motor, &url_ws, ws_stream, &mut parar_rx).await;

        match motivo {
            MotivoEncerramento::Parar => break,
            MotivoEncerramento::Desvinculado => {
                crate::log_warn!("motor/tunel: conexão encerrada por desvinculação");
                if !*parar_rx.borrow() {
                    motor.desparear_por_recusa_401(MSG_DESVINCULADO).await;
                }
                break;
            }
            MotivoEncerramento::Recusado403 => {
                crate::log_warn!("motor/tunel: conexão recusada (4003) — {MSG_RECUSADO}");
                motor
                    .atualizar_conexao(false, Some(Some(MSG_RECUSADO.to_string())))
                    .await;
                espera = espera_inicial;
                if dormir_interruptivel(Duration::from_secs(ESPERA_RECUSA_403_SEG), &mut parar_rx)
                    .await
                {
                    break;
                }
            }
            MotivoEncerramento::Substituido4000 => {
                crate::log_warn!(
                    "motor/tunel: outra conexão assumiu este computador (4000); tentando em {} s",
                    ESPERA_SUBSTITUIDO_4000_SEG
                );
                espera = espera_inicial;
                if dormir_interruptivel(
                    Duration::from_secs(ESPERA_SUBSTITUIDO_4000_SEG),
                    &mut parar_rx,
                )
                .await
                {
                    break;
                }
            }
            MotivoEncerramento::Queda(detalhe) => {
                crate::log_warn!(
                    "motor/tunel: conexão encerrada ({detalhe}); reconectando em {} s",
                    espera.as_secs()
                );
                let dormir = espera;
                espera = (espera * 2).min(espera_maxima);
                if dormir_interruptivel(dormir, &mut parar_rx).await {
                    break;
                }
            }
        }
    }

    motor.definir_conectado(false).await;
    crate::log_info!("motor/tunel: laço encerrado");
}

fn mensagem_erro_conexao<F>(falhas_consecutivas: u32, motivo: &str, tem_proxy: F) -> String
where
    F: FnOnce() -> bool,
{
    if falhas_consecutivas >= LIMITE_FALHAS_PROXY && tem_proxy() {
        MSG_PROXY_SISTEMA.to_string()
    } else {
        format!("Falha ao conectar: {motivo}")
    }
}

fn parse_proxy_registry_values(
    proxy_enable: Option<u32>,
    proxy_server: Option<&str>,
    auto_config_url: Option<&str>,
) -> bool {
    let manual = proxy_enable == Some(1)
        && proxy_server.is_some_and(|s| !s.trim().is_empty());
    let pac = auto_config_url.is_some_and(|s| !s.trim().is_empty());
    manual || pac
}

#[cfg(windows)]
fn sistema_tem_proxy_configurado() -> bool {
    use core::ffi::c_void;

    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = (-2147483647i32 as isize) as Hkey;
    const KEY_READ: u32 = 0x0002_0019;
    const ERROR_SUCCESS: i32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            lpsubkey: *const u16,
            uloptions: u32,
            samdesired: u32,
            phkresult: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            lpvaluename: *const u16,
            lpreserved: *const u32,
            lptype: *mut u32,
            lpdata: *mut u8,
            lpcbdata: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    struct GuardaHkey(Hkey);
    impl Drop for GuardaHkey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn utf16_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(core::iter::once(0)).collect()
    }

    fn ler_dword(hkey: Hkey, nome: &str) -> Option<u32> {
        let nome_w = utf16_z(nome);
        let mut tipo: u32 = 0;
        let mut valor: u32 = 0;
        let mut tam: u32 = core::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                nome_w.as_ptr(),
                core::ptr::null(),
                &mut tipo,
                (&mut valor as *mut u32).cast::<u8>(),
                &mut tam,
            )
        };
        if status == ERROR_SUCCESS && tipo == REG_DWORD && tam == 4 {
            Some(valor)
        } else {
            None
        }
    }

    fn ler_string(hkey: Hkey, nome: &str) -> Option<String> {
        let nome_w = utf16_z(nome);
        let mut tipo: u32 = 0;
        let mut tam: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                nome_w.as_ptr(),
                core::ptr::null(),
                &mut tipo,
                core::ptr::null_mut(),
                &mut tam,
            )
        };
        if status != ERROR_SUCCESS || tam == 0 || (tipo != REG_SZ && tipo != REG_EXPAND_SZ) {
            return None;
        }
        let qtd_u16 = (tam as usize + 1) / 2;
        let mut buf = vec![0u16; qtd_u16];
        let mut tam_leitura = (buf.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                nome_w.as_ptr(),
                core::ptr::null(),
                &mut tipo,
                buf.as_mut_ptr().cast::<u8>(),
                &mut tam_leitura,
            )
        };
        if status != ERROR_SUCCESS || (tipo != REG_SZ && tipo != REG_EXPAND_SZ) {
            return None;
        }
        let n_u16 = (tam_leitura as usize / 2).min(buf.len());
        let slice = &buf[..n_u16];
        let sem_nulo = slice.split(|&c| c == 0).next().unwrap_or(slice);
        Some(String::from_utf16_lossy(sem_nulo))
    }

    let subkey = utf16_z(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey: Hkey = core::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS || hkey.is_null() {
        return false;
    }
    let _guarda = GuardaHkey(hkey);

    let proxy_enable = ler_dword(hkey, "ProxyEnable");
    let proxy_server = ler_string(hkey, "ProxyServer");
    let auto_config_url = ler_string(hkey, "AutoConfigURL");

    parse_proxy_registry_values(
        proxy_enable,
        proxy_server.as_deref(),
        auto_config_url.as_deref(),
    )
}

#[cfg(not(windows))]
fn sistema_tem_proxy_configurado() -> bool {
    false
}

async fn conectar(
    url_ws: &str,
    token: &str,
    versao_app: &str,
    parar_rx: &mut watch::Receiver<bool>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    FalhaDeConexao,
> {
    let mut req = url_ws
        .into_client_request()
        .map_err(|e| FalhaDeConexao::Transiente(format!("requisição inválida: {e}")))?;

    let auth = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| FalhaDeConexao::Transiente(format!("cabeçalho Authorization inválido: {e}")))?;
    let versao_hdr = HeaderValue::from_str(versao_app)
        .map_err(|e| FalhaDeConexao::Transiente(format!("cabeçalho de versão inválido: {e}")))?;

    req.headers_mut().insert(AUTHORIZATION, auth);
    req.headers_mut()
        .insert(HeaderName::from_static("x-haxys-app-versao"), versao_hdr);

    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_MENSAGEM_BYTES);
    config.max_frame_size = Some(MAX_MENSAGEM_BYTES);

    let resultado = tokio::select! {
        biased;
        _ = esperar_parada(parar_rx) => return Err(FalhaDeConexao::Parar),
        res = tokio::time::timeout(TIMEOUT_CONEXAO, connect_async_with_config(req, Some(config), false)) => res,
    };

    match resultado {
        Err(_) => Err(FalhaDeConexao::Transiente("tempo esgotado ao conectar".into())),
        Ok(Ok((stream, _resp))) => Ok(stream),
        Ok(Err(WsError::Http(resp))) => match resp.status().as_u16() {
            401 => Err(FalhaDeConexao::Desvinculado401),
            403 => Err(FalhaDeConexao::Recusado403),
            status => Err(FalhaDeConexao::Transiente(format!("HTTP {status}"))),
        },
        Ok(Err(e)) => Err(FalhaDeConexao::Transiente(e.to_string())),
    }
}

async fn conduzir_conexao(
    motor: &Motor,
    url_ws: &str,
    ws_stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    parar_rx: &mut watch::Receiver<bool>,
) -> MotivoEncerramento {
    let claude_pronto_rx = motor.claude_coordenador().ficou_pronto();
    let terminal_pronto_rx = terminal::ficou_pronto();
    let prep_pronta_rx = motor.observar_preparacao_pronta();
    conduzir_conexao_com_observadores(
        motor,
        url_ws,
        ws_stream,
        parar_rx,
        claude_pronto_rx,
        terminal_pronto_rx,
        prep_pronta_rx,
    )
    .await
}

async fn conduzir_conexao_com_observadores<S>(
    motor: &Motor,
    url_ws: &str,
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    parar_rx: &mut watch::Receiver<bool>,
    mut claude_pronto_rx: watch::Receiver<bool>,
    mut terminal_pronto_rx: watch::Receiver<bool>,
    mut prep_pronta_rx: watch::Receiver<bool>,
) -> MotivoEncerramento
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    motor.atualizar_conexao(true, Some(None)).await;
    crate::log_info!("motor/tunel: conectado a {url_ws}");

    let _ = claude_pronto_rx.borrow_and_update();
    let _ = terminal_pronto_rx.borrow_and_update();
    let _ = prep_pronta_rx.borrow_and_update();

    let (ws_tx, mut ws_rx) = ws_stream.split();
    let (saida_tx, mut saida_rx) = SaidaComOrcamento::padrao(CAPACIDADE_CANAL_SAIDA);
    let processos = GerenciadorDeProcessos::novo_com_orcamento(
        motor.pastas().clone(),
        motor.isolamento(),
        saida_tx.clone(),
        url_ws.to_string(),
    );
    motor.registrar_gerenciador(&processos);
    let _guarda_gerenciador = GuardaGerenciador { motor };
    let mut contagem_rx = processos.observar_contagem();
    let reanunciar_notify = Arc::new(Notify::new());

    let (escritor_caiu_tx, mut escritor_caiu_rx) = oneshot::channel::<String>();
    let mut parar_escritor_rx = parar_rx.clone();
    let escritor = tokio::spawn(async move {
        let mut ws_tx = ws_tx;
        loop {
            let item: MensagemComOrcamento = tokio::select! {
                biased;
                _ = esperar_parada(&mut parar_escritor_rx) => break,
                recebida = saida_rx.recv() => match recebida {
                    Some(m) => m,
                    None => break,
                },
            };
            registrar_log_saida(&item.mensagem);
            let Some(json) = serializar_mensagem_saida(&item.mensagem) else {
                continue;
            };
            let envio = tokio::select! {
                biased;
                _ = esperar_parada(&mut parar_escritor_rx) => break,
                res = tokio::time::timeout(TIMEOUT_ESCRITA_WS, ws_tx.send(Message::text(json))) => res,
            };
            drop(item);
            match envio {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = escritor_caiu_tx.send(e.to_string());
                    break;
                }
                Err(_) => {
                    let _ = escritor_caiu_tx.send("tempo esgotado ao escrever no túnel".to_string());
                    break;
                }
            }
        }
        let _ = tokio::time::timeout(TIMEOUT_ESCRITOR, ws_tx.close()).await;
    });

    let ola_inicial = construir_ola(motor, &processos).await;
    let mut ultimo_ola_anunciado = resumo_ola(&ola_inicial);
    match enviar_ou_parar(&saida_tx, ola_inicial, parar_rx).await {
        ResultadoEnvio::Enviado => {}
        ResultadoEnvio::Parar => {
            drop(saida_tx);
            motor.definir_conectado(false).await;
            processos.matar_todos().await;
            motor.definir_processos(0).await;
            encerrar_escritor(escritor).await;
            return MotivoEncerramento::Parar;
        }
        ResultadoEnvio::Falha(_) => {
            drop(saida_tx);
            motor.definir_conectado(false).await;
            processos.matar_todos().await;
            motor.definir_processos(0).await;
            encerrar_escritor(escritor).await;
            return MotivoEncerramento::Queda("falha ao enviar ola inicial".into());
        }
    }

    let periodo_batida = Duration::from_millis(protocolo::BATIDA_DO_TUNEL_MS);
    let mut intervalo_batida =
        tokio::time::interval_at(tokio::time::Instant::now() + periodo_batida, periodo_batida);
    intervalo_batida.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let motivo = loop {
        tokio::select! {
            biased;
            _ = esperar_parada(parar_rx) => {
                break MotivoEncerramento::Parar;
            }
            erro = &mut escritor_caiu_rx => {
                let detalhe = erro.unwrap_or_else(|_| "tarefa escritora encerrada".into());
                break MotivoEncerramento::Queda(detalhe);
            }
            Ok(()) = contagem_rx.changed() => {
                let n = *contagem_rx.borrow_and_update();
                motor.definir_processos(n).await;
            }
            Ok(()) = claude_pronto_rx.changed() => {
                if *claude_pronto_rx.borrow_and_update() {
                    if let Some(motivo) = reavaliar_e_reenviar_ola(
                        motor,
                        &processos,
                        &saida_tx,
                        parar_rx,
                        &mut ultimo_ola_anunciado,
                    )
                    .await
                    {
                        break motivo;
                    }
                }
            }
            Ok(()) = terminal_pronto_rx.changed() => {
                if *terminal_pronto_rx.borrow_and_update() {
                    if let Some(motivo) = reavaliar_e_reenviar_ola(
                        motor,
                        &processos,
                        &saida_tx,
                        parar_rx,
                        &mut ultimo_ola_anunciado,
                    )
                    .await
                    {
                        break motivo;
                    }
                }
            }
            Ok(()) = prep_pronta_rx.changed() => {
                if *prep_pronta_rx.borrow_and_update() {
                    if let Some(motivo) = reavaliar_e_reenviar_ola(
                        motor,
                        &processos,
                        &saida_tx,
                        parar_rx,
                        &mut ultimo_ola_anunciado,
                    )
                    .await
                    {
                        break motivo;
                    }
                }
            }
            _ = reanunciar_notify.notified() => {
                if let Some(motivo) = reavaliar_e_reenviar_ola(
                    motor,
                    &processos,
                    &saida_tx,
                    parar_rx,
                    &mut ultimo_ola_anunciado,
                )
                .await
                {
                    break motivo;
                }
            }
            _ = intervalo_batida.tick() => {
                match enviar_ou_parar(&saida_tx, MensagemDoComputador::Batida, parar_rx).await {
                    ResultadoEnvio::Enviado => {}
                    ResultadoEnvio::Parar => break MotivoEncerramento::Parar,
                    ResultadoEnvio::Falha(motivo) => {
                        break MotivoEncerramento::Queda(motivo.into());
                    }
                }
            }
            quadro = ws_rx.next() => {
                match quadro {
                    None => break MotivoEncerramento::Queda("túnel fechado pelo servidor".into()),
                    Some(Err(e)) => break MotivoEncerramento::Queda(e.to_string()),
                    Some(Ok(Message::Close(frame))) => {
                        let codigo = frame.map(|f| u16::from(f.code));
                        break match codigo {
                            Some(CODIGO_WS_DESVINCULADO) => MotivoEncerramento::Desvinculado,
                            Some(CODIGO_WS_RECUSADO) => MotivoEncerramento::Recusado403,
                            Some(CODIGO_WS_SUBSTITUIDO) => MotivoEncerramento::Substituido4000,
                            Some(c) => MotivoEncerramento::Queda(format!("fechado com código {c}")),
                            None => MotivoEncerramento::Queda("fechado sem código".into()),
                        };
                    }
                    Some(Ok(Message::Text(texto))) => {
                        match serde_json::from_str::<MensagemParaOComputador>(texto.as_str()) {
                            Ok(msg) => {
                                if let Some(motivo) = tratar_mensagem_recebida(
                                    motor,
                                    &processos,
                                    &saida_tx,
                                    &reanunciar_notify,
                                    msg,
                                    parar_rx,
                                )
                                .await
                                {
                                    break motivo;
                                }
                            }
                            Err(e) => {
                                crate::log_warn!("motor/tunel: mensagem JSON ignorada: {e}");
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    };

    drop(saida_tx);
    motor.definir_conectado(false).await;
    processos.matar_todos().await;
    motor.definir_processos(0).await;
    encerrar_escritor(escritor).await;

    motivo
}

async fn encerrar_escritor(mut escritor: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(TIMEOUT_ESCRITOR, &mut escritor)
        .await
        .is_err()
    {
        escritor.abort();
        let _ = escritor.await;
    }
}

fn serializar_mensagem_saida(msg: &MensagemDoComputador) -> Option<String> {
    let json = match serde_json::to_string(msg) {
        Ok(j) => j,
        Err(e) => {
            crate::log_warn!("motor/tunel: falha ao serializar mensagem: {e}");
            return None;
        }
    };
    if json.len() > MAX_MENSAGEM_BYTES {
        crate::log_warn!(
            "motor/tunel: mensagem de saída excede {} bytes ({} bytes); descartada",
            MAX_MENSAGEM_BYTES,
            json.len()
        );
        return None;
    }
    Some(json)
}

async fn enviar_ou_parar(
    saida_tx: &SaidaComOrcamento,
    msg: MensagemDoComputador,
    parar_rx: &mut watch::Receiver<bool>,
) -> ResultadoEnvio {
    if *parar_rx.borrow() {
        return ResultadoEnvio::Parar;
    }
    tokio::select! {
        biased;
        _ = esperar_parada(parar_rx) => ResultadoEnvio::Parar,
        res = tokio::time::timeout(TIMEOUT_ESCRITA_WS, saida_tx.send(msg)) => match res {
            Ok(Ok(())) => ResultadoEnvio::Enviado,
            Ok(Err(())) => ResultadoEnvio::Falha("canal de saída fechado"),
            Err(_) => ResultadoEnvio::Falha("tempo esgotado ao enfileirar envio no túnel"),
        },
    }
}

fn resumo_ola(msg: &MensagemDoComputador) -> (Option<String>, bool) {
    match msg {
        MensagemDoComputador::Ola { claude, .. } => (claude.versao.clone(), claude.pronto),
        _ => (None, false),
    }
}

async fn reavaliar_e_reenviar_ola(
    motor: &Motor,
    processos: &GerenciadorDeProcessos,
    saida_tx: &SaidaComOrcamento,
    parar_rx: &mut watch::Receiver<bool>,
    ultimo_ola_anunciado: &mut (Option<String>, bool),
) -> Option<MotivoEncerramento> {
    motor.reavaliar_claude_pronto().await;
    let ola = construir_ola(motor, processos).await;
    let resumo = resumo_ola(&ola);
    if resumo.1 && resumo != *ultimo_ola_anunciado {
        match enviar_ou_parar(saida_tx, ola, parar_rx).await {
            ResultadoEnvio::Enviado => {
                *ultimo_ola_anunciado = resumo;
                None
            }
            ResultadoEnvio::Parar => Some(MotivoEncerramento::Parar),
            ResultadoEnvio::Falha(motivo) => Some(MotivoEncerramento::Queda(motivo.into())),
        }
    } else {
        None
    }
}

async fn tratar_mensagem_recebida(
    motor: &Motor,
    processos: &GerenciadorDeProcessos,
    saida_tx: &SaidaComOrcamento,
    reanunciar_notify: &Arc<Notify>,
    msg: MensagemParaOComputador,
    parar_rx: &mut watch::Receiver<bool>,
) -> Option<MotivoEncerramento> {
    match msg {
        MensagemParaOComputador::Bemvindo {
            computador_id,
            protocolo,
            versao_do_claude,
        } => {
            crate::log_info!(
                "motor/tunel: bemvindo (computador {computador_id}, protocolo {protocolo}, claude {:?})",
                versao_do_claude
            );
            if protocolo != protocolo::PROTOCOLO_DO_TUNEL {
                crate::log_warn!(
                    "motor/tunel: versão de protocolo inesperada ({protocolo}, esperado {})",
                    protocolo::PROTOCOLO_DO_TUNEL
                );
            }

            claude::definir_versao_anunciada(versao_do_claude.as_deref());

            if let Some(versao) = versao_do_claude
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                let ja_pronto_em_disco =
                    claude::pronto(motor.pastas(), versao) && motor.pronto_geral_ok();
                let estado_anterior = motor.estado().await.claude;

                if estado_anterior.versao.as_deref() != Some(versao)
                    || estado_anterior.pronto != ja_pronto_em_disco
                {
                    motor
                        .definir_claude(EstadoDoClaude {
                            versao: Some(versao.to_string()),
                            pronto: ja_pronto_em_disco,
                            baixando: estado_anterior.baixando,
                            progresso: estado_anterior.progresso,
                        })
                        .await;
                }

                let motor_c = motor.clone();
                let reanunciar_c = Arc::clone(reanunciar_notify);
                let versao_c = versao.to_string();
                let mut parar_c = parar_rx.clone();
                tokio::spawn(async move {
                    if !claude::pronto(motor_c.pastas(), &versao_c) {
                        crate::log_info!(
                            "motor/tunel: baixando/verificando Claude {versao_c} em segundo plano"
                        );
                    }
                    if !terminal::pronto(motor_c.pastas()) {
                        crate::log_info!(
                            "motor/tunel: baixando/verificando PowerShell {} em segundo plano",
                            terminal::VERSAO
                        );
                    }

                    let resultado = tokio::select! {
                        biased;
                        _ = esperar_parada(&mut parar_c) => return,
                        res = async {
                            tokio::join!(
                                claude::garantir_versao(&motor_c, &versao_c),
                                terminal::garantir(motor_c.pastas())
                            )
                        } => res,
                    };

                    if let Err(motivo) = resultado.1 {
                        crate::log_warn!("motor/tunel: falha ao preparar PowerShell: {motivo}");
                    }

                    motor_c.reavaliar_claude_pronto().await;
                    reanunciar_c.notify_one();
                });
            } else if !terminal::pronto(motor.pastas()) {
                let motor_c = motor.clone();
                let reanunciar_c = Arc::clone(reanunciar_notify);
                let mut parar_c = parar_rx.clone();
                tokio::spawn(async move {
                    crate::log_info!(
                        "motor/tunel: baixando/verificando PowerShell {} em segundo plano",
                        terminal::VERSAO
                    );
                    let res = tokio::select! {
                        biased;
                        _ = esperar_parada(&mut parar_c) => return,
                        res = terminal::garantir(motor_c.pastas()) => res,
                    };
                    if let Err(motivo) = res {
                        crate::log_warn!("motor/tunel: falha ao preparar PowerShell: {motivo}");
                    } else {
                        motor_c.reavaliar_claude_pronto().await;
                        reanunciar_c.notify_one();
                    }
                });
            }
            None
        }
        MensagemParaOComputador::PluginPronto { .. } => {
            processos.tratar(msg).await;
            let ola = construir_ola(motor, processos).await;
            match enviar_ou_parar(saida_tx, ola, parar_rx).await {
                ResultadoEnvio::Enviado => None,
                ResultadoEnvio::Parar => Some(MotivoEncerramento::Parar),
                ResultadoEnvio::Falha(motivo) => Some(MotivoEncerramento::Queda(motivo.into())),
            }
        }
        outro => {
            processos.tratar(outro).await;
            None
        }
    }
}

async fn construir_ola(motor: &Motor, processos: &GerenciadorDeProcessos) -> MensagemDoComputador {
    let mut estado = motor.estado().await;
    estado.claude.pronto = estado.claude.pronto && motor.pronto_geral_ok();
    construir_ola_de_estado(&estado, processos)
}

fn construir_ola_de_estado(
    estado: &super::EstadoDoMotorNoApp,
    processos: &GerenciadorDeProcessos,
) -> MensagemDoComputador {
    MensagemDoComputador::Ola {
        versao_do_app: estado.versao_do_app.clone(),
        nome_do_computador: estado.nome_do_computador.clone(),
        claude: EstadoDoClaudeNoOla {
            versao: estado.claude.versao.clone(),
            pronto: estado.claude.pronto,
        },
        max_processos: processos::MAX_PROCESSOS,
        plugins: processos.plugins_prontos(),
        capacidades: vec![protocolo::CAPACIDADE_CWD.to_string()],
    }
}

fn registrar_log_saida(msg: &MensagemDoComputador) {
    match msg {
        MensagemDoComputador::Aberto {
            processo_id, pid, ..
        } => {
            crate::log_info!("motor/processos: aberto '{processo_id}' (pid {pid})");
        }
        MensagemDoComputador::Saiu {
            processo_id,
            codigo,
            sinal,
            motivo,
        } => {
            crate::log_info!(
                "motor/processos: encerrado '{processo_id}' (codigo={codigo:?}, sinal={sinal:?}, motivo={motivo:?})"
            );
        }
        MensagemDoComputador::Falha {
            processo_id,
            motivo,
            detalhe,
        } => {
            crate::log_warn!(
                "motor/processos: falha em '{processo_id}' ({motivo:?}): {}",
                detalhe.as_deref().unwrap_or("")
            );
        }
        _ => {}
    }
}

async fn esperar_parada(parar_rx: &mut watch::Receiver<bool>) {
    while !*parar_rx.borrow() {
        if parar_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn dormir_interruptivel(duracao: Duration, parar_rx: &mut watch::Receiver<bool>) -> bool {
    if *parar_rx.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        _ = esperar_parada(parar_rx) => true,
        _ = tokio::time::sleep(duracao) => *parar_rx.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn url_do_tunel_converte_esquemas_e_ajusta_caminho() {
        assert_eq!(
            url_do_tunel("https://flow2.haxys.com.br").unwrap(),
            "wss://flow2.haxys.com.br/motor/tunel"
        );
        assert_eq!(
            url_do_tunel("https://flow2.haxys.com.br/settings/dispositivo?a=1").unwrap(),
            "wss://flow2.haxys.com.br/motor/tunel"
        );
        assert_eq!(
            url_do_tunel("http://localhost:3000/").unwrap(),
            "ws://localhost:3000/motor/tunel"
        );
        assert_eq!(
            url_do_tunel("wss://flow2.haxys.com.br/motor/tunel").unwrap(),
            "wss://flow2.haxys.com.br/motor/tunel"
        );
    }

    #[test]
    fn url_do_tunel_recusa_entradas_invalidas() {
        assert!(url_do_tunel("").is_err());
        assert!(url_do_tunel("   ").is_err());
        assert!(url_do_tunel("ftp://flow2.haxys.com.br").is_err());
        assert!(url_do_tunel("nao-e-url").is_err());
    }

    #[test]
    fn construir_ola_de_estado_anuncia_cwd_v1() {
        let base = std::env::temp_dir().join(format!("haxys_tunel_ola_{}", std::process::id()));
        let pastas = crate::motor::pastas::Pastas::de_base(base);
        let (tx, _rx) = mpsc::channel(4);
        let ger = GerenciadorDeProcessos::novo(
            pastas,
            std::sync::Arc::new(Err("teste".into())),
            tx,
            "wss://flow2.haxys.com.br/motor/tunel".into(),
        );
        let estado = crate::motor::EstadoDoMotorNoApp {
            pareado: true,
            computador_id: Some("cmp_1".into()),
            conectado: true,
            nome_do_computador: "PC".into(),
            versao_do_app: "0.2.5".into(),
            claude: EstadoDoClaude {
                versao: Some("2.1.332".into()),
                pronto: true,
                baixando: false,
                progresso: None,
            },
            processos: 0,
            erro: None,
        };

        let ola = construir_ola_de_estado(&estado, &ger);
        match ola {
            MensagemDoComputador::Ola { capacidades, .. } => {
                assert_eq!(capacidades, vec![protocolo::CAPACIDADE_CWD.to_string()]);
            }
            outro => panic!("esperava Ola, veio {outro:?}"),
        }
    }

    #[test]
    fn url_do_tunel_permitida_aceita_e_recusa_em_producao_e_depuracao() {
        for valida_prod in [
            "https://flow2.haxys.com.br",
            "wss://flow2.haxys.com.br",
            "https://flow2.haxys.com.br:443/settings?a=1",
            "wss://flow2.haxys.com.br:443/motor/tunel",
            "https://FLOW2.HAXYS.COM.BR",
        ] {
            assert_eq!(
                validar_url_tunel(valida_prod, false).unwrap(),
                "wss://flow2.haxys.com.br/motor/tunel",
                "deveria aceitar {valida_prod} em producao"
            );
            assert_eq!(
                validar_url_tunel(valida_prod, true).unwrap(),
                "wss://flow2.haxys.com.br/motor/tunel",
                "deveria aceitar {valida_prod} em depuracao"
            );
        }

        for sempre_invalida in [
            "",
            "   ",
            "https://evil.example.com",
            "wss://flow2.haxys.com.br.evil.com",
            "https://sub.flow2.haxys.com.br",
            "https://flow2.haxys.com.br:8443",
            "wss://flow2.haxys.com.br:8080",
            "https://user:pass@flow2.haxys.com.br",
            "https://localhost",
            "https://127.0.0.1",
            "wss://localhost:3000",
            "ws://flow2.haxys.com.br",
            "http://flow2.haxys.com.br",
            "http://192.168.1.10:3000",
            "ws://0.0.0.0:3000",
            "http://sub.localhost:3000",
            "ftp://flow2.haxys.com.br",
        ] {
            assert!(
                validar_url_tunel(sempre_invalida, false).is_err(),
                "deveria recusar {sempre_invalida} em producao"
            );
            assert!(
                validar_url_tunel(sempre_invalida, true).is_err(),
                "deveria recusar {sempre_invalida} em depuracao"
            );
        }

        for loopback_debug in [
            ("http://localhost:3000/", "ws://localhost:3000/motor/tunel"),
            ("ws://127.0.0.1:8080", "ws://127.0.0.1:8080/motor/tunel"),
            ("http://[::1]:3000", "ws://[::1]:3000/motor/tunel"),
        ] {
            assert!(
                validar_url_tunel(loopback_debug.0, false).is_err(),
                "loopback inseguro {} deve ser recusado em producao",
                loopback_debug.0
            );
            assert_eq!(
                validar_url_tunel(loopback_debug.0, true).unwrap(),
                loopback_debug.1,
                "loopback inseguro {} deve ser aceito em depuracao",
                loopback_debug.0
            );
        }
    }

    #[test]
    fn serializar_mensagem_saida_respeita_limite_16_mib() {
        assert_eq!(MAX_MENSAGEM_BYTES, 16 * 1024 * 1024);

        let pequena = MensagemDoComputador::Stdout {
            processo_id: "p1".into(),
            linha: "ok".into(),
        };
        assert!(serializar_mensagem_saida(&pequena).is_some());

        let gigante = MensagemDoComputador::Stdout {
            processo_id: "p1".into(),
            linha: "x".repeat(MAX_MENSAGEM_BYTES + 1),
        };
        assert!(serializar_mensagem_saida(&gigante).is_none());
    }

    #[tokio::test]
    async fn enviar_ou_parar_nao_trava_com_canal_cheio() {
        let (saida, _rx) = SaidaComOrcamento::padrao(1);
        saida.send(MensagemDoComputador::Batida).await.unwrap();

        let (parar_tx, mut parar_rx) = watch::channel(false);
        let tarefa = tokio::spawn(async move {
            enviar_ou_parar(&saida, MensagemDoComputador::Batida, &mut parar_rx).await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = parar_tx.send(true);

        let resultado = tokio::time::timeout(Duration::from_secs(1), tarefa)
            .await
            .expect("enviar_ou_parar não pode travar com canal cheio")
            .unwrap();
        assert!(matches!(resultado, ResultadoEnvio::Parar));
    }

    #[tokio::test]
    async fn servidor_que_nao_le_nao_trava_parar_tunel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta = listener.local_addr().unwrap().port();

        let (conectou_tx, conectou_rx) = oneshot::channel::<()>();
        let (soltar_servidor_tx, soltar_servidor_rx) = oneshot::channel::<()>();
        let servidor = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = conectou_tx.send(());
            let _ = soltar_servidor_rx.await;
        });

        let base = std::env::temp_dir().join(format!(
            "haxys_tunel_sem_leitura_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = crate::motor::pastas::Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        motor
            .parear(
                "tok_1".into(),
                "cmp_1".into(),
                format!("http://127.0.0.1:{porta}"),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(3), conectou_rx)
            .await
            .expect("motor deveria conectar no servidor de teste")
            .unwrap();

        let inicio = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(6), motor.desparear())
            .await
            .expect("desparear não pode travar quando servidor não lê")
            .unwrap();
        assert!(inicio.elapsed() < Duration::from_secs(5));

        let _ = soltar_servidor_tx.send(());
        let _ = servidor.await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ola_so_marca_pronto_com_claude_terminal_e_isolamento_ok() {
        let base = std::env::temp_dir().join(format!(
            "haxys_tunel_ola_pronto_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = crate::motor::pastas::Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let iso_ok = crate::motor::isolamento::preparar_com_nomes(
            &["HaxysFlow.Teste.Tunel"],
            &pastas,
        )
        .unwrap();
        let motor = Motor::de_teste(pastas.clone(), Ok(iso_ok));
        crate::motor::tests::preparar_claude_teste(&pastas, "2.1.332");

        let (tx, _rx) = mpsc::channel(4);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            motor.isolamento(),
            tx,
            "wss://flow2.haxys.com.br/motor/tunel".into(),
        );

        motor
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                    baixando: false,
                    progresso: None,
                },
                None,
            )
            .await;

        let ola_sem_terminal = construir_ola(&motor, &ger).await;
        match ola_sem_terminal {
            MensagemDoComputador::Ola { claude, .. } => assert!(!claude.pronto),
            outro => panic!("esperava Ola, veio {outro:?}"),
        }

        crate::motor::tests::preparar_terminal_teste(&pastas);
        motor.reavaliar_claude_pronto().await;
        let ola_pronto = construir_ola(&motor, &ger).await;
        match ola_pronto {
            MensagemDoComputador::Ola { claude, .. } => assert!(claude.pronto),
            outro => panic!("esperava Ola, veio {outro:?}"),
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ola_reenviado_ao_ficar_pronto() {
        // Caso 1: `claude` fica pronto via `CoordenadorDeDownload::ficou_pronto()`.
        let base = std::env::temp_dir().join(format!(
            "haxys_tunel_reenvia_ola_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = crate::motor::pastas::Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let iso_ok = crate::motor::isolamento::preparar_com_nomes(
            &[&format!("HaxysFlow.TunelReenvia.{}", std::process::id())],
            &pastas,
        )
        .unwrap();
        crate::motor::tests::preparar_terminal_teste(&pastas);
        let motor = Motor::de_teste(pastas.clone(), Ok(iso_ok));
        motor
            .definir_claude(EstadoDoClaude {
                versao: Some("2.1.332".into()),
                pronto: false,
                baixando: false,
                progresso: None,
            })
            .await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta = listener.local_addr().unwrap().port();

        let servidor = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let primeiro = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let segundo = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            (primeiro, segundo, ws)
        });

        let (ws_cliente, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{porta}/motor/tunel"))
            .await
            .unwrap();
        let (parar_tx, mut parar_rx) = watch::channel(false);
        let claude_rx = motor.claude_coordenador().ficou_pronto();
        let (_term_tx, term_rx) = watch::channel(false);
        let prep_rx = motor.observar_preparacao_pronta();

        let motor_conn = motor.clone();
        let conn_task = tokio::spawn(async move {
            conduzir_conexao_com_observadores(
                &motor_conn,
                &format!("ws://127.0.0.1:{porta}/motor/tunel"),
                ws_cliente,
                &mut parar_rx,
                claude_rx,
                term_rx,
                prep_rx,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        crate::motor::tests::preparar_claude_teste(&pastas, "2.1.332");
        claude::garantir_versao(&motor, "2.1.332").await;

        let (primeiro, segundo, ws_srv) = servidor.await.unwrap();
        let txt1 = match primeiro {
            Message::Text(t) => t,
            outro => panic!("esperava texto WS no primeiro Ola, veio {outro:?}"),
        };
        let txt2 = match segundo {
            Message::Text(t) => t,
            outro => panic!("esperava texto WS no segundo Ola, veio {outro:?}"),
        };
        let msg1: MensagemDoComputador = serde_json::from_str(txt1.as_str()).unwrap();
        let msg2: MensagemDoComputador = serde_json::from_str(txt2.as_str()).unwrap();

        match msg1 {
            MensagemDoComputador::Ola { claude, .. } => assert!(!claude.pronto),
            outro => panic!("esperava Ola inicial, veio {outro:?}"),
        }
        match msg2 {
            MensagemDoComputador::Ola { claude, .. } => {
                assert!(claude.pronto, "segundo Ola deve anunciar pronto=true");
                assert_eq!(claude.versao.as_deref(), Some("2.1.332"));
            }
            outro => panic!("esperava segundo Ola, veio {outro:?}"),
        }

        let _ = parar_tx.send(true);
        drop(ws_srv);
        let _ = conn_task.await;

        // Caso 2: `terminal` fica pronto via `ficou_pronto()` e reenvia `ola`.
        let base2 = std::env::temp_dir().join(format!(
            "haxys_tunel_reenvia_term_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base2);
        let pastas2 = crate::motor::pastas::Pastas::de_base(base2.clone());
        pastas2.criar_todas().unwrap();
        let iso_ok2 = crate::motor::isolamento::preparar_com_nomes(
            &[&format!("HaxysFlow.TunelTerm.{}", std::process::id())],
            &pastas2,
        )
        .unwrap();
        crate::motor::tests::preparar_claude_teste(&pastas2, "2.1.332");
        let motor2 = Motor::de_teste(pastas2.clone(), Ok(iso_ok2));
        motor2
            .definir_claude(EstadoDoClaude {
                versao: Some("2.1.332".into()),
                pronto: false,
                baixando: false,
                progresso: None,
            })
            .await;

        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta2 = listener2.local_addr().unwrap().port();
        let servidor2 = tokio::spawn(async move {
            let (tcp, _) = listener2.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let primeiro = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let segundo = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            (primeiro, segundo, ws)
        });

        let (ws_cliente2, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{porta2}/motor/tunel"))
            .await
            .unwrap();
        let (parar_tx2, mut parar_rx2) = watch::channel(false);
        let claude_rx2 = motor2.claude_coordenador().ficou_pronto();
        let (term_tx2, term_rx2) = watch::channel(false);
        let prep_rx2 = motor2.observar_preparacao_pronta();

        let motor_conn2 = motor2.clone();
        let conn_task2 = tokio::spawn(async move {
            conduzir_conexao_com_observadores(
                &motor_conn2,
                &format!("ws://127.0.0.1:{porta2}/motor/tunel"),
                ws_cliente2,
                &mut parar_rx2,
                claude_rx2,
                term_rx2,
                prep_rx2,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        crate::motor::tests::preparar_terminal_teste(&pastas2);
        let _ = term_tx2.send(true);

        let (p1, p2, ws_srv2) = servidor2.await.unwrap();
        let t1 = match p1 {
            Message::Text(t) => t,
            outro => panic!("esperava texto WS no primeiro Ola, veio {outro:?}"),
        };
        let t2 = match p2 {
            Message::Text(t) => t,
            outro => panic!("esperava texto WS no segundo Ola, veio {outro:?}"),
        };
        let m1: MensagemDoComputador = serde_json::from_str(t1.as_str()).unwrap();
        let m2: MensagemDoComputador = serde_json::from_str(t2.as_str()).unwrap();
        match m1 {
            MensagemDoComputador::Ola { claude, .. } => assert!(!claude.pronto),
            outro => panic!("esperava Ola inicial, veio {outro:?}"),
        }
        match m2 {
            MensagemDoComputador::Ola { claude, .. } => assert!(claude.pronto),
            outro => panic!("esperava Ola após terminal ficar pronto, veio {outro:?}"),
        }

        let _ = parar_tx2.send(true);
        drop(ws_srv2);
        let _ = conn_task2.await;

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[tokio::test]
    async fn erro_de_proxy_apos_cinco_falhas_consecutivas() {
        assert!(!parse_proxy_registry_values(Some(0), Some("127.0.0.1:8080"), None));
        assert!(parse_proxy_registry_values(Some(1), Some("127.0.0.1:8080"), None));
        assert!(!parse_proxy_registry_values(Some(1), Some("   "), None));
        assert!(parse_proxy_registry_values(
            Some(0),
            None,
            Some("http://proxy.local/wpad.dat")
        ));
        let _ = sistema_tem_proxy_configurado();

        assert_ne!(
            mensagem_erro_conexao(4, "recusado", || true),
            MSG_PROXY_SISTEMA
        );
        assert_ne!(
            mensagem_erro_conexao(5, "recusado", || false),
            MSG_PROXY_SISTEMA
        );
        assert_eq!(
            mensagem_erro_conexao(5, "recusado", || true),
            MSG_PROXY_SISTEMA
        );

        // Testa 5 falhas consecutivas reais no laço com proxy configurado.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta = listener.local_addr().unwrap().port();
        drop(listener);

        let base = std::env::temp_dir().join(format!(
            "haxys_tunel_proxy_5_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = crate::motor::pastas::Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        motor.guardar_token_atual("tok_1").unwrap();
        crate::motor::cofre::gravar_pareamento(
            &pastas.dados,
            &crate::motor::cofre::Pareamento {
                computador_id: "cmp_1".into(),
                url: format!("http://127.0.0.1:{porta}"),
            },
        )
        .unwrap();

        let (parar_tx, parar_rx) = watch::channel(false);
        let motor_laco = motor.clone();
        let laco = tokio::spawn(async move {
            executar_laco_com(
                motor_laco,
                parar_rx,
                Duration::from_millis(10),
                Duration::from_millis(10),
                || true,
            )
            .await;
        });

        let inicio = std::time::Instant::now();
        loop {
            if motor.estado().await.erro.as_deref() == Some(MSG_PROXY_SISTEMA) {
                break;
            }
            if inicio.elapsed() > Duration::from_secs(20) {
                panic!(
                    "esperava mensagem de proxy após 5 falhas consecutivas, veio: {:?}",
                    motor.estado().await.erro
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = parar_tx.send(true);
        let _ = laco.await;
        let _ = std::fs::remove_dir_all(&base);
    }
}
