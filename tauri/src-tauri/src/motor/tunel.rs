//! Túnel WebSocket de saída entre o app de Windows e o servidor do Flow.
//!
//! Mantém a conexão persistente quando pareado, encaminha mensagens de processo ao
//! `GerenciadorDeProcessos`, envia `ola`/`batida` periódicos e aplica backoff ou tratamento de
//! recusa (401/403/4000/4003).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::claude;
use super::cofre;
use super::processos::{self, GerenciadorDeProcessos};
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

const CODIGO_WS_SUBSTITUIDO: u16 = 4000;
const CODIGO_WS_DESVINCULADO: u16 = 4001;
const CODIGO_WS_RECUSADO: u16 = 4003;

const MSG_DESVINCULADO: &str = "Este computador foi desvinculado.";
const MSG_RECUSADO: &str = "Desligado pela agência ou ainda não liberado.";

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
pub async fn executar_laco(motor: Motor, mut parar_rx: watch::Receiver<bool>) {
    let mut espera_seg = ESPERA_INICIAL_SEG;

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
            Ok(stream) => stream,
            Err(FalhaDeConexao::Parar) => break,
            Err(FalhaDeConexao::Desvinculado401) => {
                crate::log_warn!("motor/tunel: recusa 401 — computador desvinculado");
                if !*parar_rx.borrow() {
                    motor.desparear_por_recusa_401(MSG_DESVINCULADO).await;
                }
                break;
            }
            Err(FalhaDeConexao::Recusado403) => {
                crate::log_warn!("motor/tunel: recusa 403 — {MSG_RECUSADO}");
                motor.atualizar_conexao(false, Some(Some(MSG_RECUSADO.to_string()))).await;
                espera_seg = ESPERA_INICIAL_SEG;
                if dormir_interruptivel(Duration::from_secs(ESPERA_RECUSA_403_SEG), &mut parar_rx)
                    .await
                {
                    break;
                }
                continue;
            }
            Err(FalhaDeConexao::Transiente(motivo)) => {
                crate::log_warn!(
                    "motor/tunel: falha ao conectar ({motivo}); nova tentativa em {espera_seg} s"
                );
                motor
                    .atualizar_conexao(false, Some(Some(format!("Falha ao conectar: {motivo}"))))
                    .await;
                let dormir = espera_seg;
                espera_seg = (espera_seg * 2).min(ESPERA_MAXIMA_SEG);
                if dormir_interruptivel(Duration::from_secs(dormir), &mut parar_rx).await {
                    break;
                }
                continue;
            }
        };

        espera_seg = ESPERA_INICIAL_SEG;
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
                espera_seg = ESPERA_INICIAL_SEG;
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
                espera_seg = ESPERA_INICIAL_SEG;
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
                    "motor/tunel: conexão encerrada ({detalhe}); reconectando em {espera_seg} s"
                );
                let dormir = espera_seg;
                espera_seg = (espera_seg * 2).min(ESPERA_MAXIMA_SEG);
                if dormir_interruptivel(Duration::from_secs(dormir), &mut parar_rx).await {
                    break;
                }
            }
        }
    }

    motor.definir_conectado(false).await;
    crate::log_info!("motor/tunel: laço encerrado");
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
    motor.atualizar_conexao(true, Some(None)).await;
    crate::log_info!("motor/tunel: conectado a {url_ws}");

    let (ws_tx, mut ws_rx) = ws_stream.split();
    let (saida_tx, mut saida_rx) = mpsc::channel::<MensagemDoComputador>(CAPACIDADE_CANAL_SAIDA);
    let processos = GerenciadorDeProcessos::novo(
        motor.pastas().clone(),
        motor.isolamento(),
        saida_tx.clone(),
        url_ws.to_string(),
    );
    motor.registrar_gerenciador(&processos);
    let _guarda_gerenciador = GuardaGerenciador { motor };
    let mut contagem_rx = processos.observar_contagem();

    let (escritor_caiu_tx, mut escritor_caiu_rx) = oneshot::channel::<String>();
    let mut parar_escritor_rx = parar_rx.clone();
    let escritor = tokio::spawn(async move {
        let mut ws_tx = ws_tx;
        loop {
            let msg = tokio::select! {
                biased;
                _ = esperar_parada(&mut parar_escritor_rx) => break,
                recebida = saida_rx.recv() => match recebida {
                    Some(m) => m,
                    None => break,
                },
            };
            registrar_log_saida(&msg);
            let Some(json) = serializar_mensagem_saida(&msg) else {
                continue;
            };
            let envio = tokio::select! {
                biased;
                _ = esperar_parada(&mut parar_escritor_rx) => break,
                res = tokio::time::timeout(TIMEOUT_ESCRITA_WS, ws_tx.send(Message::text(json))) => res,
            };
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
    saida_tx: &mpsc::Sender<MensagemDoComputador>,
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
            Ok(Err(_)) => ResultadoEnvio::Falha("canal de saída fechado"),
            Err(_) => ResultadoEnvio::Falha("tempo esgotado ao enfileirar envio no túnel"),
        },
    }
}

async fn tratar_mensagem_recebida(
    motor: &Motor,
    processos: &GerenciadorDeProcessos,
    saida_tx: &mpsc::Sender<MensagemDoComputador>,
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
                let ja_anunciado_pronto =
                    estado_anterior.pronto && estado_anterior.versao.as_deref() == Some(versao);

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
                let processos_c = processos.clone();
                let saida_c = saida_tx.clone();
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
                        if motor_c.estado().await.erro.is_none() {
                            motor_c
                                .definir_erro(format!("Falha ao preparar terminal: {motivo}"))
                                .await;
                        }
                    }

                    motor_c.reavaliar_claude_pronto().await;

                    let claude_final = motor_c.estado().await.claude;
                    if !ja_anunciado_pronto
                        && claude_final.pronto
                        && claude_final.versao.as_deref() == Some(versao_c.as_str())
                    {
                        let ola = construir_ola(&motor_c, &processos_c).await;
                        let _ = enviar_ou_parar(&saida_c, ola, &mut parar_c).await;
                    }
                });
            } else if !terminal::pronto(motor.pastas()) {
                let motor_c = motor.clone();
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
        let (tx, _rx) = mpsc::channel(1);
        tx.send(MensagemDoComputador::Batida).await.unwrap();

        let (parar_tx, mut parar_rx) = watch::channel(false);
        let tarefa = tokio::spawn(async move {
            enviar_ou_parar(&tx, MensagemDoComputador::Batida, &mut parar_rx).await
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
}
