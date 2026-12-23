//! OS COMANDOS QUE A TELA DO FLOW CHAMA — o outro lado de `ponte.js`.
//!
//! Cada função aqui responde a um método de `ApiDoApp` (`src/lib/desktop/bridge.ts`). Os nomes
//! e os formatos de retorno são contrato: a tela é servida da web e pode ser mais nova que o
//! app instalado, então o que ela recebe precisa ser exatamente o que ela já sabia ler.
//!
//! ── QUEM PODE CHAMAR ──
//! No Electron cada handler chama `ehPedidoDoFlow(event)` antes de qualquer efeito, porque o
//! mesmo preload roda no gemini.google.com e no labs.google. Aqui essa checagem não é escrita:
//! a capability `flow-ponte` declara `remote.urls`, e o Tauri recusa o `invoke` de outra origem
//! antes de chegar nestas funções. A cerca continua existindo — mudou de lugar, de cada
//! handler para um arquivo declarativo que não dá para esquecer de aplicar num comando novo.

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager, Wry};

use crate::abas::{self, Abas};
use crate::motor::{EstadoDoMotorNoApp, Motor};
use crate::settings::{self, Ajustes};
use crate::{atalhos, atualizador, edicao, log, store, widget};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersaoDoApp {
    versao: String,
    edicao: String,
    /// "Tauri" — a tela usa isto para não anunciar "Electron" no app errado. O campo é novo;
    /// telas antigas simplesmente não o leem, que é como toda mudança de contrato entra aqui.
    runtime: String,
    runtime_versao: String,
    chrome: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AbaDoApp {
    nome: String,
    titulo: String,
    fixa: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RespostaDeGravacao {
    ajustes: Ajustes,
    aviso: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ok0 {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mensagem: Option<String>,
}

impl Ok0 {
    fn sim() -> Self {
        Self { ok: true, mensagem: None }
    }
    fn nao(m: impl Into<String>) -> Self {
        Self { ok: false, mensagem: Some(m.into()) }
    }
}

// ── Janela e abas ────────────────────────────────────────────────────

#[tauri::command]
pub async fn janela_minimizar(app: AppHandle<Wry>) {
    if let Some(j) = app.get_window("main") {
        let _ = j.minimize();
    }
}

/// Fecha PELA REGRA do ajuste, não à força: o X da barra é o mesmo caminho do X do sistema.
#[tauri::command]
pub async fn janela_fechar(app: AppHandle<Wry>) {
    crate::fechar_janela_principal(&app);
}

#[tauri::command]
pub async fn janela_alternar_maximizada(app: AppHandle<Wry>) {
    if let Some(j) = app.get_window("main") {
        let _ = j
            .is_maximized()
            .map(|m| if m { j.unmaximize() } else { j.maximize() });
    }
}

#[tauri::command]
pub async fn aba_trocar(app: AppHandle<Wry>, nome: String) {
    abas::trocar(&app, &nome);
}

/// O × de uma aba do Flow, na barra. A última aba do Flow não fecha (`pode_fechar`).
#[tauri::command]
pub async fn aba_fechar(app: AppHandle<Wry>, id: String) {
    abas::fechar_aba_do_flow(&app, &id);
}

/// Ctrl+T, Ctrl+W, Ctrl+Tab, Ctrl+Shift+Tab — e o "+" da barra.
///
/// Aberto para as abas de terceiro também (capabilities/abas-teclado.json): age só na aba
/// ATIVA e não recebe endereço. O pior que um script hostil consegue é abrir a raiz do Flow
/// numa aba nova ou trocar de aba — o mesmo que a pessoa faz com o teclado.
#[tauri::command]
pub async fn aba_tecla(app: AppHandle<Wry>, acao: String) {
    match acao.as_str() {
        "nova" => {
            abas::abrir_aba_do_flow(&app, None, None, true);
        }
        "fechar" => {
            let ativa = app.state::<Abas>().ativa();
            abas::fechar_aba_do_flow(&app, &ativa);
        }
        "proxima" => abas::ir_para_vizinha(&app, 1),
        "anterior" => abas::ir_para_vizinha(&app, -1),
        _ => {}
    }
}

/// Link do Flow aberto ATRÁS (rodinha, Ctrl+clique) ou na frente (Shift+clique). A ponte pega
/// esses cliques antes do motor porque o WebView2 não conta qual foi o clique. Só a origem do
/// Flow chama, e o endereço precisa ser do Flow (conferido em `abrir_aba_do_flow`).
#[tauri::command]
pub async fn aba_abrir(webview: tauri::Webview<Wry>, app: AppHandle<Wry>, url: String, na_frente: bool) {
    let Ok(url) = url.parse::<tauri::Url>() else { return };
    let depois_de = Some(webview.label().to_string()).filter(|l| crate::abas_do_flow::eh_aba_do_flow(l));
    abas::abrir_aba_do_flow(&app, Some(url), depois_de, na_frente);
}

/// F12 / Ctrl+Shift+I.
#[tauri::command]
pub async fn aba_devtools(app: AppHandle<Wry>) {
    abas::devtools_da_ativa(&app.state::<Abas>());
}

#[tauri::command]
pub fn aba_ativa(app: AppHandle<Wry>) -> String {
    app.state::<Abas>().ativa()
}

/// Ctrl+= / Ctrl+− / Ctrl+0. `passo` 0 volta ao normal.
///
/// Chamado pelo script injetado em cada aba, não por um menu: o Tauri não instala barra de
/// menu no Windows, e o zoom nativo do WebView2 está desligado de propósito
/// (`zoom_hotkeys_enabled(false)`) — ele mudaria a página por fora do nosso ajuste, e o valor
/// voltaria sozinho na próxima carga, parecendo que não salvou.
#[tauri::command]
pub async fn zoom_ajustar(app: AppHandle<Wry>, passo: f64) {
    abas::ajustar_zoom_da_ativa(&app.state::<Abas>(), passo);
}

/// Ctrl+R / F5 (e, com `semCache`, Ctrl+Shift+R / Shift+F5). Recarrega a ABA, nunca a janela:
/// a barra de título é uma webview irmã, e recarregar a janela a apagaria.
#[tauri::command]
pub async fn aba_recarregar(app: AppHandle<Wry>, sem_cache: Option<bool>) {
    abas::recarregar_ativa(&app.state::<Abas>(), sem_cache.unwrap_or(false));
}

#[tauri::command]
pub async fn abrir_externo(app: AppHandle<Wry>, url: String) {
    crate::abrir_no_sistema(&app, &url);
}

// ── A API de ajustes (só a origem do Flow alcança) ───────────────────

#[tauri::command]
pub fn app_versao(app: AppHandle<Wry>) -> VersaoDoApp {
    VersaoDoApp {
        versao: app.package_info().version.to_string(),
        edicao: edicao::edicao().to_string(),
        runtime: "Tauri".to_string(),
        runtime_versao: tauri::VERSION.to_string(),
        chrome: crate::navegacao::versao_do_chromium(),
    }
}

#[tauri::command]
pub fn app_abas() -> Vec<AbaDoApp> {
    settings::abas()
        .into_iter()
        .map(|a| AbaDoApp {
            nome: a.nome.to_string(),
            titulo: a.titulo.to_string(),
            fixa: a.fixa,
        })
        .collect()
}

#[tauri::command]
pub fn app_ajustes_ler() -> Ajustes {
    settings::ler_ajustes()
}

#[tauri::command]
pub async fn app_ajustes_gravar(
    app: AppHandle<Wry>,
    chave: String,
    valor: Value,
) -> Result<RespostaDeGravacao, String> {
    let ajustes = settings::gravar_ajuste(&chave, valor)?;
    let aviso = aplicar_ajustes(&app, &chave, &ajustes);
    crate::bandeja::atualizar_menu(&app);
    Ok(RespostaDeGravacao { ajustes, aviso })
}

/// Aplica no app o que acabou de ser gravado. Fica separado da gravação porque o mesmo efeito
/// precisa valer para quem mexe pela BANDEJA — o menu chama estas funções também.
pub fn aplicar_ajustes(app: &AppHandle<Wry>, chave: &str, ajustes: &Ajustes) -> Option<String> {
    match chave {
        "startWithWindows" => {
            crate::sincronizar_inicio_com_windows(app, ajustes.start_with_windows);
            None
        }
        "visibleTabs" => {
            if let Some(janela) = app.get_window("main") {
                abas::aplicar_abas_visiveis(&janela, &app.state::<Abas>(), &ajustes.visible_tabs);
            }
            abas::redesenhar_barra(app);
            None
        }
        "zoom" => {
            abas::aplicar_zoom_em_todas(&app.state::<Abas>());
            None
        }
        "widgetShortcut" => {
            if atalhos::reregistrar(app) {
                None
            } else if ajustes.widget_shortcut.is_empty() {
                None
            } else {
                Some(format!(
                    "Não consegui registrar {} — outro programa já usa essa combinação.",
                    ajustes.widget_shortcut
                ))
            }
        }
        "hardwareAcceleration" => Some("Só vale depois de reiniciar o aplicativo.".to_string()),
        _ => None,
    }
}

#[tauri::command]
pub async fn app_atualizacao_procurar(app: AppHandle<Wry>) -> atualizador::EstadoDaAtualizacao {
    atualizador::procurar(&app).await
}

#[tauri::command]
pub async fn app_atualizacao_instalar(app: AppHandle<Wry>) -> Ok0 {
    if let Some(motor) = app.try_state::<Motor>() {
        motor.encerrar().await;
    }
    match atualizador::instalar(&app).await {
        Ok(()) => Ok0::sim(),
        Err(e) => Ok0::nao(e),
    }
}

// ── Manutenção ───────────────────────────────────────────────────────

/// Só o cache — a pessoa continua logada (é o `clearCache` do Electron). Uma webview basta: o
/// perfil do WebView2 é compartilhado pelas abas.
#[tauri::command]
pub async fn app_manutencao_limpar_cache(app: AppHandle<Wry>) -> Ok0 {
    let Some(v) = abas::qualquer_view(&app.state::<Abas>()) else {
        return Ok0::nao("Nenhuma aba aberta.");
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::webview2::limpar_cache(&v, move |r| {
        let _ = tx.send(r);
    });
    match tokio::time::timeout(std::time::Duration::from_secs(30), rx).await {
        Ok(Ok(Ok(()))) => Ok0::sim(),
        Ok(Ok(Err(e))) => Ok0::nao(e),
        _ => Ok0::nao("O motor não respondeu a tempo."),
    }
}

// ── Jarvis e copiloto ────────────────────────────────────────────────

/// A escuta do Jarvis está viva na janela escondida? Com `true`, a aba não pega o microfone.
#[tauri::command]
pub fn app_jarvis_escondido(app: AppHandle<Wry>) -> bool {
    crate::jarvis::viva(&app)
}

#[derive(Serialize)]
pub struct RespostaDeAtalhos {
    registrados: std::collections::HashMap<String, bool>,
}

/// Os atalhos do copiloto, registrados no sistema inteiro em nome da PÁGINA que pediu (o rótulo
/// da webview). É ela que recebe o disparo de volta, e é ela que solta tudo quando recarrega.
#[tauri::command]
pub fn app_copiloto_atalhos(
    webview: tauri::Webview<Wry>,
    app: AppHandle<Wry>,
    combinacoes: Vec<String>,
) -> RespostaDeAtalhos {
    RespostaDeAtalhos {
        registrados: atalhos::registrar_do_copiloto(&app, webview.label(), &combinacoes),
    }
}

/// O que a escuta escondida escreve no console (só aviso e erro). Só a janela `jarvis` alcança.
#[tauri::command]
pub fn jarvis_console(nivel: String, mensagem: String) {
    crate::jarvis::registrar_console(&nivel, &mensagem);
}

/// O PERFIL É UM SÓ para as abas — apagar os cookies desloga de TUDO, inclusive do próprio Flow
/// onde o botão foi clicado. Por isso o app se relança em seguida: deixar as abas de pé com a
/// sessão apagada mostraria telas de erro e nenhuma explicação. O aviso é dado na tela, antes.
#[tauri::command]
pub async fn app_manutencao_sair_das_contas(app: AppHandle<Wry>) -> Ok0 {
    if let Some(motor) = app.try_state::<Motor>() {
        motor.encerrar().await;
    }
    if let Some((_, v)) = app.webviews().into_iter().next() {
        let _ = v.clear_all_browsing_data();
    }
    crate::marcar_saindo(&app);
    app.restart();
}

#[tauri::command]
pub fn app_manutencao_abrir_pasta(app: AppHandle<Wry>) -> Ok0 {
    match app.path().app_data_dir() {
        Ok(dir) => abrir_caminho(&app, dir.to_string_lossy().as_ref()),
        Err(e) => Ok0::nao(e.to_string()),
    }
}

#[tauri::command]
pub fn app_manutencao_abrir_log(app: AppHandle<Wry>) -> Ok0 {
    match log::caminho_do_log() {
        Some(p) => abrir_caminho(&app, p.to_string_lossy().as_ref()),
        None => Ok0::nao("O log ainda não foi criado."),
    }
}

#[tauri::command]
pub fn app_manutencao_limpar_log() -> Ok0 {
    if log::limpar() {
        Ok0::sim()
    } else {
        Ok0::nao("Não consegui limpar o log.")
    }
}

#[tauri::command]
pub async fn app_reiniciar(app: AppHandle<Wry>) -> Ok0 {
    if let Some(motor) = app.try_state::<Motor>() {
        motor.encerrar().await;
    }
    crate::marcar_saindo(&app);
    app.restart();
}

fn abrir_caminho(app: &AppHandle<Wry>, caminho: &str) -> Ok0 {
    use tauri_plugin_opener::OpenerExt;
    match app.opener().open_path(caminho, None::<&str>) {
        Ok(()) => Ok0::sim(),
        Err(e) => Ok0::nao(e.to_string()),
    }
}

// ── Widget (chamado pela bandeja e pelo atalho, exposto para simetria) ──

#[tauri::command]
pub async fn widget_alternar(app: AppHandle<Wry>) {
    widget::alternar(&app);
}

#[tauri::command]
pub fn app_estado_inicial(app: AppHandle<Wry>) -> serde_json::Value {
    // O que a barra de título precisa saber para se desenhar no primeiro quadro, numa chamada
    // só: duas idas separadas fariam a barra piscar com a aba errada marcada.
    let abas = app.state::<Abas>();
    serde_json::json!({
        "abas": app_abas(),
        "visiveis": settings::ler_ajustes().visible_tabs,
        "ativa": abas.ativa(),
        // A barra desenha ESTA lista: as abas do Flow na ordem delas, com o nome da tela em que
        // cada uma está, e depois os serviços.
        "barra": abas.barra(),
        "widgetAberto": store::last_widget_open(),
    })
}

// ── Motor do Claude no computador ────────────────────────────────────

#[tauri::command]
pub async fn motor_estado(app: AppHandle<Wry>) -> EstadoDoMotorNoApp {
    if let Some(motor) = app.try_state::<Motor>() {
        return motor.estado().await;
    }
    EstadoDoMotorNoApp {
        pareado: false,
        computador_id: None,
        conectado: false,
        nome_do_computador: std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows".to_string()),
        versao_do_app: app.package_info().version.to_string(),
        claude: Default::default(),
        processos: 0,
        erro: Some("Motor não inicializado.".to_string()),
    }
}

#[tauri::command]
pub async fn motor_parear(
    app: AppHandle<Wry>,
    token: String,
    computador_id: String,
    url: String,
) -> Result<(), String> {
    let motor = app
        .try_state::<Motor>()
        .ok_or_else(|| "Motor não inicializado.".to_string())?;
    motor.parear(token, computador_id, url).await
}

#[tauri::command]
pub async fn motor_desparear(app: AppHandle<Wry>) -> Result<(), String> {
    let motor = app
        .try_state::<Motor>()
        .ok_or_else(|| "Motor não inicializado.".to_string())?;
    motor.desparear().await
}
