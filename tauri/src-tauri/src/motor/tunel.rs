//! Túnel WebSocket de saída entre o app de Windows e o servidor do Flow.
//!
//! Mantém a conexão persistente quando pareado, encaminha mensagens de processo ao
//! `GerenciadorDeProcessos`, envia `ola`/`batida` periódicos e aplica backoff ou tratamento de
//! recusa (401/403/4000/4003).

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
use super::{EstadoDoClaude, Motor};

const MAX_MENSAGEM_BYTES: usize = 64 * 1024 * 1024;
const CAPACIDADE_CANAL_SAIDA: usize = 512;
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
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

/// Converte a URL configurada do Flow no endereço WebSocket do túnel (`/motor/tunel`).
pub fn url_do_tunel(base: &str) -> Result<String, String> {
    let limpa = base.trim();
    if limpa.is_empty() {
        return Err("URL do servidor vazia.".into());
    }
    let mut url = limpa
        .parse::<tauri::Url>()
        .map_err(|e| format!("URL do servidor inválida: {e}"))?;

    let esquema_ws = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        outro => return Err(format!("Esquema de URL não suportado para o túnel: {outro}")),
    };
    url.set_scheme(esquema_ws)
        .map_err(|()| "Falha ao converter esquema da URL para WebSocket.".to_string())?;
    if url.host_str().is_none() {
        return Err("URL do servidor sem host.".into());
    }
    url.set_path(protocolo::CAMINHO_DO_TUNEL);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

/// Laço principal do túnel: conecta enquanto houver pareamento e não houver sinal de parada.
pub async fn executar_laco(motor: Motor, mut parar_rx: watch::Receiver<bool>) {
    let mut espera_seg = ESPERA_INICIAL_SEG;

    loop {
        if *parar_rx.borrow() {
            break;
        }

        let Some(pareamento) = cofre::ler_pareamento(&motor.pastas().base) else {
            crate::log_info!("motor/tunel: pareamento.json ausente; encerrando laço");
            break;
        };
        let Some(token) = cofre::ler_token() else {
            crate::log_info!("motor/tunel: token ausente no cofre; encerrando laço");
            break;
        };

        let url_ws = match url_do_tunel(&pareamento.url) {
            Ok(u) => u,
            Err(e) => {
                crate::log_warn!("motor/tunel: {e}");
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
        std::sync::Arc::clone(motor.isolamento()),
        saida_tx.clone(),
        url_ws.to_string(),
    );
    let mut contagem_rx = processos.observar_contagem();

    let (escritor_caiu_tx, mut escritor_caiu_rx) = oneshot::channel::<String>();
    let escritor = tokio::spawn(async move {
        let mut ws_tx = ws_tx;
        while let Some(msg) = saida_rx.recv().await {
            registrar_log_saida(&msg);
            let json = match serde_json::to_string(&msg) {
                Ok(j) => j,
                Err(e) => {
                    crate::log_warn!("motor/tunel: falha ao serializar mensagem: {e}");
                    continue;
                }
            };
            if let Err(e) = ws_tx.send(Message::text(json)).await {
                let _ = escritor_caiu_tx.send(e.to_string());
                break;
            }
        }
        let _ = ws_tx.close().await;
    });

    let estado_inicial = motor.estado().await;
    let ola_inicial = construir_ola_de_estado(&estado_inicial, &processos);
    if saida_tx.send(ola_inicial).await.is_err() {
        motor.definir_conectado(false).await;
        processos.matar_todos().await;
        motor.definir_processos(0).await;
        let _ = tokio::time::timeout(TIMEOUT_ESCRITOR, escritor).await;
        return MotivoEncerramento::Queda("falha ao enviar ola inicial".into());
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
                if saida_tx.send(MensagemDoComputador::Batida).await.is_err() {
                    break MotivoEncerramento::Queda("canal de saída fechado".into());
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
                                tratar_mensagem_recebida(motor, &processos, &saida_tx, msg).await;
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
    let _ = tokio::time::timeout(TIMEOUT_ESCRITOR, escritor).await;

    motivo
}

async fn tratar_mensagem_recebida(
    motor: &Motor,
    processos: &GerenciadorDeProcessos,
    saida_tx: &mpsc::Sender<MensagemDoComputador>,
    msg: MensagemParaOComputador,
) {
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

            if let Some(versao) = versao_do_claude
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                let ja_pronto_em_disco = claude::pronto(motor.pastas(), versao);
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
                tokio::spawn(async move {
                    if !claude::pronto(motor_c.pastas(), &versao_c) {
                        crate::log_info!(
                            "motor/tunel: baixando/verificando Claude {versao_c} em segundo plano"
                        );
                    }
                    claude::garantir_versao(&motor_c, &versao_c).await;
                    let claude_final = motor_c.estado().await.claude;
                    if !ja_anunciado_pronto
                        && claude_final.pronto
                        && claude_final.versao.as_deref() == Some(versao_c.as_str())
                    {
                        let ola = construir_ola(&motor_c, &processos_c).await;
                        let _ = saida_c.send(ola).await;
                    }
                });
            }
        }
        MensagemParaOComputador::PluginPronto { .. } => {
            processos.tratar(msg).await;
            let ola = construir_ola(motor, processos).await;
            let _ = saida_tx.send(ola).await;
        }
        outro => {
            processos.tratar(outro).await;
        }
    }
}

async fn construir_ola(motor: &Motor, processos: &GerenciadorDeProcessos) -> MensagemDoComputador {
    let estado = motor.estado().await;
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
}
