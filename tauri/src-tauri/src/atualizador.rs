//! ATUALIZAÇÃO AUTOMÁTICA — porte de `desktop-app/src/main/updater.js`.
//!
//! O comportamento visível é o mesmo: baixa sozinho em segundo plano e instala quando mandarem.
//! O que a tela precisa é VOZ — sem ver a versão instalada, saber se já existe uma esperando e
//! poder forçar a checagem, "atualiza sozinho" é indistinguível de "parou de atualizar".
//!
//! ── A DIFERENÇA REAL PARA O ELECTRON-UPDATER ──
//! O electron-updater aceita a release do GitHub como está: lê o `latest.yml` que o
//! electron-builder gerou e confia no HTTPS. O Tauri **exige assinatura criptográfica**: cada
//! pacote é assinado com uma chave privada nossa, e o app só instala o que a chave pública
//! embutida no binário validar. É mais seguro — um GitHub comprometido não consegue empurrar
//! um instalador — mas cria uma responsabilidade que não existia: se a chave privada se
//! perder, NENHUM app instalado volta a atualizar, e a única saída é reinstalar todos à mão.
//!
//! ── CADA EDIÇÃO TEM O SEU CANAL ──
//! Mesma razão do lado Electron: as duas edições saem na MESMA release, cada uma com o seu
//! arquivo. Se a interna lesse o canal da pública, o atualizador instalaria a pública por cima
//! na primeira madrugada e as abas do Hub e do Core desapareceriam sozinhas — parecendo bug,
//! não configuração.

use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Wry};
use tauri_plugin_updater::UpdaterExt;

use crate::edicao::eh_interna;
use crate::{log_info, log_warn};

/// O pacote já baixado, esperando alguém mandar instalar.
static BAIXADA: Mutex<Option<(String, Vec<u8>)>> = Mutex::new(None);

/// Só para o log — o endereço de verdade está no config (ver o comentário no `lib.rs`), e
/// registrar qual dos dois canais este binário está lendo é a primeira pergunta de qualquer
/// suporte sobre "parou de atualizar".
pub fn canal() -> &'static str {
    if eh_interna() { "interna-tauri.json" } else { "latest-tauri.json" }
}

#[derive(Serialize)]
#[serde(tag = "estado", rename_all = "camelCase")]
pub enum EstadoDaAtualizacao {
    Atual { versao: Option<String> },
    Baixando { versao: Option<String> },
    Pronta { versao: Option<String> },
    Erro { mensagem: String },
}

/// Checa no arranque e a cada 4 horas, como o `checkForUpdatesAndNotify` do lado Electron.
pub fn iniciar(app: &AppHandle<Wry>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            baixar_se_houver(&app).await;
            tokio::time::sleep(std::time::Duration::from_secs(4 * 60 * 60)).await;
        }
    });
}

async fn baixar_se_houver(app: &AppHandle<Wry>) {
    if BAIXADA.lock().map(|g| g.is_some()).unwrap_or(false) {
        return;
    }

    let atualizacao = match app.updater() {
        Ok(u) => match u.check().await {
            Ok(a) => a,
            Err(e) => {
                log_warn!("erro do atualizador: {e}");
                return;
            }
        },
        Err(e) => {
            log_warn!("atualizador indisponível: {e}");
            return;
        }
    };

    let Some(atualizacao) = atualizacao else { return };
    let versao = atualizacao.version.clone();
    log_info!("atualização disponível: {versao}");

    match atualizacao.download(|_, _| {}, || {}).await {
        Ok(bytes) => {
            log_info!("atualização baixada: {versao}");
            if let Ok(mut g) = BAIXADA.lock() {
                *g = Some((versao, bytes));
            }
            avisar_a_barra(app);
        }
        Err(e) => log_warn!("falhou ao baixar a atualização: {e}"),
    }
}

/// Acende o botão "Atualizar o App" na barra de título.
fn avisar_a_barra(app: &AppHandle<Wry>) {
    use tauri::Manager;
    if let Some(chrome) = app
        .webviews()
        .into_iter()
        .find(|(rotulo, _)| rotulo == crate::abas::ROTULO_DO_CHROME)
        .map(|(_, v)| v)
    {
        let _ = chrome.eval("window.__haxysAtualizacaoPronta && window.__haxysAtualizacaoPronta()");
    }
}

/// Procura agora e responde em UM objeto, porque quem pergunta é uma tela que precisa escrever
/// uma frase. Os quatro estados são o que a pessoa consegue distinguir na prática.
pub async fn procurar(app: &AppHandle<Wry>) -> EstadoDaAtualizacao {
    if let Some((versao, _)) = BAIXADA.lock().ok().and_then(|g| g.clone()) {
        return EstadoDaAtualizacao::Pronta { versao: Some(versao) };
    }

    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => return EstadoDaAtualizacao::Erro { mensagem: e.to_string() },
    };

    match updater.check().await {
        Ok(Some(a)) => {
            let versao = a.version.clone();
            // Baixa em segundo plano e responde já — a tela não pode ficar presa esperando um
            // download de dezenas de megabytes para dizer "encontrei".
            let app = app.clone();
            tauri::async_runtime::spawn(async move { baixar_se_houver(&app).await });
            EstadoDaAtualizacao::Baixando { versao: Some(versao) }
        }
        Ok(None) => EstadoDaAtualizacao::Atual { versao: None },
        Err(e) => EstadoDaAtualizacao::Erro { mensagem: e.to_string() },
    }
}

pub async fn instalar(app: &AppHandle<Wry>) -> Result<(), String> {
    let baixada = BAIXADA.lock().ok().and_then(|g| g.clone());

    let updater = app.updater().map_err(|e| e.to_string())?;
    let atualizacao = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Não há atualização para instalar.".to_string())?;

    // Se já estava baixada, instala os bytes que temos — refazer o download aqui faria o
    // botão "Instalar e reiniciar" parecer travado pelo tempo de uma segunda baixa inteira.
    let bytes = match baixada {
        Some((_, bytes)) => bytes,
        None => atualizacao.download(|_, _| {}, || {}).await.map_err(|e| e.to_string())?,
    };

    atualizacao.install(bytes).map_err(|e| e.to_string())?;
    log_info!("atualização instalada — reiniciando");
    app.restart();
}
