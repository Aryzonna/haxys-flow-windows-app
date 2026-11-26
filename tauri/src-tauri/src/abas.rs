//! O CICLO DE VIDA DAS ABAS — porte do que `main.js` faz com as `WebContentsView`.
//!
//! A janela principal não tem conteúdo próprio: ela hospeda uma webview `chrome` (a barra de
//! título, que é a nossa página local) e uma webview por aba ligada. Trocar de aba é mostrar
//! uma e esconder as outras — nunca recarregar.
//!
//! Só as abas LIGADAS viram webview. Antes (no Electron) as cinco subiam sempre: cinco
//! renderers carregando cinco sites no arranque, inclusive os que a agência não usa.

use std::collections::HashMap;
use std::sync::Mutex;

use tauri::webview::WebviewBuilder;
use tauri::{Manager, PhysicalPosition, PhysicalSize, Webview, WebviewUrl, Window, Wry};

use crate::navegacao;
use crate::settings::{self, ABA_FIXA, ZOOM_MAXIMO, ZOOM_MINIMO};
use crate::{log_info, log_warn};

/// 38 é a altura da title bar do app Electron (`titleBarOverlay.height` no main.js).
pub const ALTURA_DA_BARRA: f64 = 38.0;
pub const ROTULO_DO_CHROME: &str = "chrome";

#[derive(Default)]
pub struct Abas {
    views: Mutex<HashMap<String, Webview<Wry>>>,
    ativa: Mutex<String>,
}

impl Abas {
    pub fn ativa(&self) -> String {
        self.ativa.lock().map(|g| g.clone()).unwrap_or_else(|_| ABA_FIXA.to_string())
    }

    pub fn ligadas(&self) -> Vec<String> {
        self.views
            .lock()
            .map(|g| g.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn tem(&self, nome: &str) -> bool {
        self.views.lock().map(|g| g.contains_key(nome)).unwrap_or(false)
    }

    fn com_view<T>(&self, nome: &str, f: impl FnOnce(&Webview<Wry>) -> T) -> Option<T> {
        let guarda = self.views.lock().ok()?;
        guarda.get(nome).map(f)
    }
}

// ── Geometria ────────────────────────────────────────────────────────

fn area_do_conteudo(janela: &Window<Wry>) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
    let tamanho = janela.inner_size().ok()?;
    let escala = janela.scale_factor().unwrap_or(1.0);
    let barra = (ALTURA_DA_BARRA * escala).round() as u32;

    Some((
        PhysicalPosition::new(0, barra as i32),
        PhysicalSize::new(tamanho.width, tamanho.height.saturating_sub(barra)),
    ))
}

/// Reposiciona a barra e TODAS as webviews. Sem isto elas ficam do tamanho do arranque:
/// redimensionar a janela deixaria a barra cortada ou uma faixa vazia embaixo do conteúdo.
pub fn reposicionar(janela: &Window<Wry>, abas: &Abas) {
    let Some((pos, tam)) = area_do_conteudo(janela) else { return };
    let Ok(tamanho) = janela.inner_size() else { return };
    let escala = janela.scale_factor().unwrap_or(1.0);
    let barra = (ALTURA_DA_BARRA * escala).round() as u32;

    if let Some(chrome) = janela.webviews().into_iter().find(|w| w.label() == ROTULO_DO_CHROME) {
        let _ = chrome.set_position(PhysicalPosition::new(0, 0));
        let _ = chrome.set_size(PhysicalSize::new(tamanho.width, barra));
    }

    if let Ok(guarda) = abas.views.lock() {
        for view in guarda.values() {
            let _ = view.set_position(pos);
            let _ = view.set_size(tam);
        }
    }
}

// ── Criação e destruição ─────────────────────────────────────────────

/// A barra de título: a nossa página local, hospedada como webview FILHA. É ela que substitui
/// a title bar que o Electron injetava com `executeJavaScript`.
pub fn criar_chrome(janela: &Window<Wry>) -> tauri::Result<Webview<Wry>> {
    let tamanho = janela.inner_size()?;
    let escala = janela.scale_factor().unwrap_or(1.0);
    let barra = (ALTURA_DA_BARRA * escala).round() as u32;

    janela.add_child(
        WebviewBuilder::new(ROTULO_DO_CHROME, WebviewUrl::App(Default::default()))
            .transparent(true),
        PhysicalPosition::new(0, 0),
        PhysicalSize::new(tamanho.width, barra),
    )
}

pub fn criar_view(janela: &Window<Wry>, abas: &Abas, nome: &str) -> Option<Webview<Wry>> {
    if abas.tem(nome) {
        return abas.com_view(nome, |v| v.clone());
    }
    let aba = settings::aba_por_nome(nome)?;
    let (pos, tam) = area_do_conteudo(janela)?;

    let url = aba.url.parse().ok()?;
    let app = janela.app_handle().clone();
    // A aba que PEDIU o login precisa ser a que recebe a URL de chegada: é ela que carrega o
    // token do redirecionamento. Mandar a aba ativa perderia a sessão se a pessoa trocasse de
    // aba enquanto o popup estivesse aberto.
    let origem = nome.to_string();

    let construtor = WebviewBuilder::new(nome, WebviewUrl::External(url))
        .user_agent(&navegacao::user_agent_desktop())
        .initialization_script(navegacao::script_da_ponte())
        // Os atalhos nativos de zoom do WebView2 mudariam a página sem passar pelo nosso
        // ajuste — e o valor voltaria sozinho na próxima carga, parecendo que não salvou.
        // Ctrl+= / Ctrl+− / Ctrl+0 são tratados por nós (`ajustar_zoom_da_ativa`).
        .zoom_hotkeys_enabled(false)
        .on_navigation(move |url| {
            if navegacao::eh_login(url) {
                crate::login::abrir_popup(&app, url.clone(), origem.clone());
                return false;
            }
            if navegacao::permitida(url) {
                return true;
            }
            // Fora da lista abre no navegador do sistema, e a aba fica onde estava.
            crate::abrir_no_sistema(&app, url.as_str());
            false
        });

    match janela.add_child(construtor, pos, tam) {
        Ok(view) => {
            if let Ok(mut guarda) = abas.views.lock() {
                guarda.insert(nome.to_string(), view.clone());
            }
            if nome != abas.ativa() {
                let _ = view.hide();
            }
            aplicar_zoom(abas, nome);
            Some(view)
        }
        Err(e) => {
            log_warn!("não consegui criar a aba {nome}: {e}");
            None
        }
    }
}

pub fn destruir_view(abas: &Abas, nome: &str) {
    // Sair de cena ANTES de destruir: desligar a aba aberta não pode deixar a janela vazia.
    if abas.ativa() == nome {
        if let Ok(mut ativa) = abas.ativa.lock() {
            *ativa = ABA_FIXA.to_string();
        }
        if let Some(fixa) = abas.com_view(ABA_FIXA, |v| v.clone()) {
            let _ = fixa.show();
        }
    }

    let view = abas.views.lock().ok().and_then(|mut g| g.remove(nome));
    if let Some(view) = view {
        let _ = view.close();
    }
}

pub fn aplicar_abas_visiveis(janela: &Window<Wry>, abas: &Abas, visiveis: &[String]) {
    for nome in abas.ligadas() {
        if !visiveis.iter().any(|v| v == &nome) {
            destruir_view(abas, &nome);
        }
    }
    for nome in visiveis {
        if !abas.tem(nome) {
            criar_view(janela, abas, nome);
        }
    }
    reposicionar(janela, abas);
}

pub fn trocar(abas: &Abas, nome: &str) {
    if abas.ativa() == nome {
        return;
    }
    // Aba desligada não é destino: ignorar é melhor que esconder todas e mostrar janela vazia.
    if !abas.tem(nome) {
        return;
    }
    if let Ok(mut ativa) = abas.ativa.lock() {
        *ativa = nome.to_string();
    }
    if let Ok(guarda) = abas.views.lock() {
        for (rotulo, view) in guarda.iter() {
            let _ = if rotulo == nome { view.show() } else { view.hide() };
        }
    }
}

// ── Zoom ─────────────────────────────────────────────────────────────

pub fn aplicar_zoom(abas: &Abas, nome: &str) {
    let fator = settings::zoom_da_aba(nome);
    abas.com_view(nome, |v| {
        let _ = v.set_zoom(fator);
    });
}

pub fn aplicar_zoom_em_todas(abas: &Abas) {
    for nome in abas.ligadas() {
        aplicar_zoom(abas, &nome);
    }
}

/// Ctrl+= / Ctrl+− / Ctrl+0 na aba ativa. Existe porque aqui não há barra de navegador: sem
/// isto o único caminho para mudar o tamanho seria a tela de ajustes, e ninguém procura uma
/// tela de configuração para dar um zoom.
pub fn ajustar_zoom_da_ativa(abas: &Abas, passo: f64) {
    let ativa = abas.ativa();
    let atual = settings::zoom_da_aba(&ativa);
    let alvo = if passo == 0.0 {
        1.0
    } else {
        ((atual + passo) * 100.0).round() / 100.0
    }
    .clamp(ZOOM_MINIMO, ZOOM_MAXIMO);

    settings::gravar_zoom_da_aba(&ativa, alvo);
    aplicar_zoom(abas, &ativa);
    log_info!("zoom de {ativa} em {:.0}%", alvo * 100.0);
}

// ── Arranque ─────────────────────────────────────────────────────────

/// Sobe as abas ligadas e devolve o tamanho lógico usado, para quem precisar posicionar.
pub fn montar(janela: &Window<Wry>, abas: &Abas) {
    if let Ok(mut ativa) = abas.ativa.lock() {
        *ativa = ABA_FIXA.to_string();
    }
    for nome in settings::ler_ajustes().visible_tabs {
        criar_view(janela, abas, &nome);
    }
    reposicionar(janela, abas);
}

/// Recarrega a aba ativa (o pedido do menu da bandeja e do botão da barra). Recarregar a
/// JANELA apagaria a barra de título, que é uma webview irmã — por isso todo reload é
/// redirecionado para a aba.
pub fn recarregar_ativa(abas: &Abas) {
    let ativa = abas.ativa();
    abas.com_view(&ativa, |v| {
        let _ = v.eval("window.location.reload()");
    });
}

/// Leva a aba do Flow para a tela de ajustes — o caminho de ida do menu da bandeja.
pub fn abrir_ajustes(abas: &Abas) {
    trocar(abas, ABA_FIXA);
    let alvo = format!("{}/settings/dispositivo", navegacao::ORIGEM_DO_FLOW);
    if let Ok(url) = alvo.parse() {
        abas.com_view(ABA_FIXA, |v| {
            let _ = v.navigate(url);
        });
    }
}

/// Manda a barra se redesenhar. Necessário quando a lista de abas muda por FORA dela — pela
/// tela de ajustes do Flow, que é outra webview e não tem como saber que a barra existe.
pub fn redesenhar_barra(app: &tauri::AppHandle<Wry>) {
    if let Some(chrome) = app
        .webviews()
        .into_iter()
        .find(|(rotulo, _)| rotulo == ROTULO_DO_CHROME)
        .map(|(_, v)| v)
    {
        let _ = chrome.eval("window.__haxysRedesenhar && window.__haxysRedesenhar()");
    }
}
