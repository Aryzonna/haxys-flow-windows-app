//! O CICLO DE VIDA DAS ABAS — porte do que `main.js` faz com as `WebContentsView`.
//!
//! A janela principal não tem conteúdo próprio: ela hospeda uma webview `chrome` (a barra de
//! título, que é a nossa página local) e uma webview por aba. Trocar de aba é mostrar uma e
//! esconder as outras — nunca recarregar.
//!
//! O Flow pode ter VÁRIAS abas (`haxys`, `haxys:2`…); cada serviço de terceiro, uma só. Tudo que
//! é do SERVIÇO (zoom, ligar/desligar) passa por `servico_da_aba`. As regras moram em
//! `abas_do_flow.rs`; aqui é só a mecânica.
//!
//! Nenhuma chamada ao motor (mostrar, esconder, fechar, criar) acontece com o cadeado preso:
//! algumas disparam eventos que voltam para cá, e o `Mutex` do std não é reentrante.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::Serialize;
use tauri::webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, Url, Webview, WebviewUrl, Window, Wry};

use crate::abas_do_flow::{self as regras, eh_aba_do_flow, servico_da_aba, NOME_PADRAO};
use crate::navegacao;
use crate::settings::{self, ABA_FIXA, CATALOGO, ZOOM_MAXIMO, ZOOM_MINIMO};
use crate::{atalhos, jarvis, log_info, log_warn, webview2};

/// 38 é a altura da title bar do app Electron (`titleBarOverlay.height` no main.js).
pub const ALTURA_DA_BARRA: f64 = 38.0;
pub const ROTULO_DO_CHROME: &str = "chrome";

#[derive(Default)]
struct Estado {
    views: HashMap<String, Webview<Wry>>,
    ativa: String,
    /// A ordem das abas do Flow na barra (os serviços seguem a ordem do catálogo).
    ordem_do_flow: Vec<String>,
    nomes: HashMap<String, String>,
    /// A última aba do Flow que esteve na tela — destino dos ajustes e do copiloto quando a
    /// ativa é um serviço de terceiro.
    ultima_do_flow: String,
    proximo_numero: u32,
}

#[derive(Default)]
pub struct Abas {
    estado: Mutex<Estado>,
}

#[derive(Serialize, Clone)]
pub struct AbaDaBarra {
    pub id: String,
    pub titulo: String,
    pub flow: bool,
    pub fechavel: bool,
}

impl Abas {
    fn com<T>(&self, f: impl FnOnce(&mut Estado) -> T) -> T {
        let mut g = self.estado.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    pub fn ativa(&self) -> String {
        self.com(|e| if e.ativa.is_empty() { ABA_FIXA.to_string() } else { e.ativa.clone() })
    }

    fn view(&self, id: &str) -> Option<Webview<Wry>> {
        self.com(|e| e.views.get(id).cloned())
    }

    fn todas(&self) -> Vec<(String, Webview<Wry>)> {
        self.com(|e| e.views.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    fn servico_aberto(&self, nome: &str) -> bool {
        self.com(|e| e.views.keys().any(|id| servico_da_aba(id) == nome))
    }

    /// A aba do Flow que está na tela, ou a última que esteve.
    pub fn aba_do_flow_em_foco(&self) -> Option<String> {
        self.com(|e| {
            if eh_aba_do_flow(&e.ativa) && e.views.contains_key(&e.ativa) {
                return Some(e.ativa.clone());
            }
            if e.views.contains_key(&e.ultima_do_flow) {
                return Some(e.ultima_do_flow.clone());
            }
            e.ordem_do_flow.first().cloned()
        })
    }

    /// A ordem em que as abas aparecem: as do Flow, depois os serviços na ordem do catálogo.
    pub fn ordem_da_barra(&self) -> Vec<String> {
        self.com(|e| {
            let mut ordem = e.ordem_do_flow.clone();
            for aba in CATALOGO {
                if aba.nome != ABA_FIXA && e.views.contains_key(aba.nome) {
                    ordem.push(aba.nome.to_string());
                }
            }
            ordem
        })
    }

    pub fn barra(&self) -> Vec<AbaDaBarra> {
        let ordem = self.ordem_da_barra();
        self.com(|e| {
            let fechaveis = e.ordem_do_flow.len() > 1;
            ordem
                .iter()
                .map(|id| {
                    let flow = eh_aba_do_flow(id);
                    let titulo = if flow {
                        e.nomes.get(id).cloned().unwrap_or_else(|| NOME_PADRAO.to_string())
                    } else {
                        settings::aba_por_nome(id).map(|a| a.titulo.to_string()).unwrap_or_default()
                    };
                    AbaDaBarra { id: id.clone(), titulo, flow, fechavel: flow && fechaveis }
                })
                .collect()
        })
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

/// Reposiciona a barra e TODAS as webviews. Sem isto elas ficam do tamanho do arranque.
pub fn reposicionar(janela: &Window<Wry>, abas: &Abas) {
    let Some((pos, tam)) = area_do_conteudo(janela) else { return };
    let Ok(tamanho) = janela.inner_size() else { return };
    let escala = janela.scale_factor().unwrap_or(1.0);
    let barra = (ALTURA_DA_BARRA * escala).round() as u32;

    if let Some(chrome) = janela.webviews().into_iter().find(|w| w.label() == ROTULO_DO_CHROME) {
        let _ = chrome.set_position(PhysicalPosition::new(0, 0));
        let _ = chrome.set_size(PhysicalSize::new(tamanho.width, barra));
    }

    for (_, view) in abas.todas() {
        let _ = view.set_position(pos);
        let _ = view.set_size(tam);
    }
}

// ── Criação e destruição ─────────────────────────────────────────────

/// A barra de título: a nossa página local, hospedada como webview FILHA.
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

/// Para onde vai um pedido de janela nova (link com `target=_blank`, `window.open`).
fn pedir_janela_nova(app: &AppHandle<Wry>, id: &str, url: Url) {
    if navegacao::eh_login(&url) {
        crate::login::abrir_popup(app, url, id.to_string());
        return;
    }
    // Link do Flow aberto "em outro lugar" vira ABA do Flow — nunca janela, e nunca a página
    // de outro site: a cerca é a origem exata. Rodinha e Ctrl+clique (que abrem ATRÁS) a ponte
    // pega antes, porque o WebView2 não conta qual foi o clique.
    if eh_aba_do_flow(id) && regras::eh_endereco_do_flow(&url) {
        abrir_aba_do_flow(app, Some(url), Some(id.to_string()), true);
        return;
    }
    if navegacao::permitida(&url) {
        if let Some(view) = app.state::<Abas>().view(id) {
            let _ = view.navigate(url);
        }
        return;
    }
    crate::abrir_no_sistema(app, url.as_str());
}

fn criar_view(
    janela: &Window<Wry>,
    abas: &Abas,
    id: &str,
    url: Option<Url>,
    depois_de: Option<&str>,
) -> Option<Webview<Wry>> {
    if let Some(v) = abas.view(id) {
        return Some(v);
    }
    let aba = settings::aba_por_nome(servico_da_aba(id))?;
    let (pos, tam) = area_do_conteudo(janela)?;
    let url = match url {
        Some(u) => u,
        None => aba.url.parse().ok()?,
    };
    let flow = eh_aba_do_flow(id);

    // Todo aviso do motor abaixo reage por `crate::depois`: mexer em webview DENTRO do aviso
    // trava o app (ver o comentário de `depois`).
    let app = janela.app_handle().clone();
    let origem = id.to_string();
    let app_janela_nova = app.clone();
    let id_janela_nova = id.to_string();
    let app_titulo = app.clone();
    let app_carga = app.clone();

    let mut construtor = WebviewBuilder::new(id, WebviewUrl::External(url))
        .user_agent(&navegacao::user_agent_desktop())
        .initialization_script(navegacao::script_da_ponte())
        .initialization_script(navegacao::script_fora_do_ar())
        // O Tauri intercepta, por padrão, o arquivo arrastado para dentro da janela (para
        // entregá-lo ao Rust como evento), e a PÁGINA nunca recebe o `drop` — as áreas de anexo
        // do Flow (inbox, tarefas…) não acendiam, e no navegador funcionavam. Medido em
        // 03/12/2026. O app não usa esse evento: o arquivo vai direto para a página.
        .disable_drag_drop_handler()
        // Os atalhos nativos de zoom do WebView2 mudariam a página sem passar pelo nosso
        // ajuste — e o valor voltaria sozinho na próxima carga, parecendo que não salvou.
        .zoom_hotkeys_enabled(false)
        .devtools(true)
        .on_navigation(move |url| {
            if navegacao::eh_login(url) {
                let (url, origem) = (url.clone(), origem.clone());
                crate::depois(&app, move |app| crate::login::abrir_popup(app, url, origem));
                return false;
            }
            if navegacao::permitida(url) {
                return true;
            }
            // Fora da lista abre no navegador do sistema, e a aba fica onde estava.
            let url = url.to_string();
            crate::depois(&app, move |app| crate::abrir_no_sistema(app, &url));
            false
        })
        .on_new_window(move |url, _| {
            // Documento que a própria página gerou (`blob:`, o "abrir em nova aba" do painel do
            // Copiloto): só existe dentro deste perfil, então nem o navegador do sistema nem uma
            // aba nossa o alcançam. Fica na janela que o próprio WebView2 abre. Antes era
            // negado e o botão não fazia nada.
            if url.scheme() == "blob" {
                return NewWindowResponse::Allow;
            }
            let id = id_janela_nova.clone();
            crate::depois(&app_janela_nova, move |app| pedir_janela_nova(app, &id, url));
            NewWindowResponse::Deny
        })
        .on_page_load(move |view, carga| {
            let rotulo = view.label().to_string();
            match carga.event() {
                // Documento novo: os atalhos do copiloto que a página antiga pediu morreram com
                // ela. (Troca de tela do roteador do Next não passa aqui — não é documento novo.)
                PageLoadEvent::Started => {
                    crate::depois(&app_carga, move |app| atalhos::soltar_do_copiloto(app, &rotulo))
                }
                PageLoadEvent::Finished => crate::depois(&app_carga, move |app| {
                    // O zoom é reaplicado a cada carga, como no Electron.
                    aplicar_zoom(&app.state::<Abas>(), &rotulo);
                    // Uma aba do Flow carregou (talvez logo depois do login): se a escuta
                    // escondida estava fora, tenta já.
                    if eh_aba_do_flow(&rotulo) {
                        jarvis::recarregar(app);
                    }
                }),
            }
        });

    if flow {
        construtor = construtor.on_document_title_changed(move |view, titulo| {
            let rotulo = view.label().to_string();
            crate::depois(&app_titulo, move |app| {
                let nome = regras::nome_da_aba(&titulo);
                let mudou = app.state::<Abas>().com(|e| {
                    if e.nomes.get(&rotulo) == Some(&nome) || !e.views.contains_key(&rotulo) {
                        false
                    } else {
                        e.nomes.insert(rotulo.clone(), nome);
                        true
                    }
                });
                if mudou {
                    redesenhar_barra(app);
                }
            });
        });
    }

    match janela.add_child(construtor, pos, tam) {
        Ok(view) => {
            abas.com(|e| {
                e.views.insert(id.to_string(), view.clone());
                if flow {
                    e.ordem_do_flow = regras::inserir_na_ordem(&e.ordem_do_flow, id, depois_de);
                    e.nomes.insert(id.to_string(), NOME_PADRAO.to_string());
                }
            });
            if id != abas.ativa() {
                let _ = view.hide();
            }
            // Em toda aba: quem decide é a ORIGEM de cada pedido (só os sites do Haxys passam),
            // e assim o Hub e o Core ganham o mesmo que o Flow.
            webview2::liberar_permissoes_do_haxys(&view);
            aplicar_zoom(abas, id);
            Some(view)
        }
        Err(e) => {
            log_warn!("não consegui criar a aba {id}: {e}");
            None
        }
    }
}

fn destruir_view(app: &AppHandle<Wry>, abas: &Abas, id: &str) {
    // Sair de cena ANTES de destruir: fechar a aba aberta não pode deixar a janela vazia.
    let mostrar = abas.com(|e| {
        if e.ativa != id {
            return None;
        }
        let destino = if eh_aba_do_flow(id) {
            regras::vizinha_ao_fechar(&e.ordem_do_flow, id)
        } else if e.views.contains_key(&e.ultima_do_flow) {
            Some(e.ultima_do_flow.clone())
        } else {
            e.ordem_do_flow.first().cloned()
        };
        e.ativa = destino.unwrap_or_else(|| ABA_FIXA.to_string());
        if eh_aba_do_flow(&e.ativa) {
            e.ultima_do_flow = e.ativa.clone();
        }
        e.views.get(&e.ativa).cloned()
    });
    if let Some(v) = mostrar {
        let _ = v.show();
        let _ = v.set_focus();
    }

    let view = abas.com(|e| {
        let v = e.views.remove(id);
        if eh_aba_do_flow(id) {
            e.ordem_do_flow.retain(|o| o != id);
            e.nomes.remove(id);
            if e.ultima_do_flow == id {
                e.ultima_do_flow = e.ordem_do_flow.first().cloned().unwrap_or_else(|| ABA_FIXA.to_string());
            }
        }
        v
    });
    atalhos::soltar_do_copiloto(app, id);
    if let Some(view) = view {
        let _ = view.close();
    }
}

pub fn aplicar_abas_visiveis(janela: &Window<Wry>, abas: &Abas, visiveis: &[String]) {
    let app = janela.app_handle().clone();
    for (id, _) in abas.todas() {
        if !visiveis.iter().any(|v| v == servico_da_aba(&id)) {
            destruir_view(&app, abas, &id);
        }
    }
    for nome in visiveis {
        if !abas.servico_aberto(nome) {
            criar_view(janela, abas, nome, None, None);
        }
    }
    reposicionar(janela, abas);
    redesenhar_barra(&app);
}

// ── Abas do Flow ─────────────────────────────────────────────────────

/// Abre uma aba nova do Flow. Sem `url`, é o "+": a raiz, que leva cada pessoa à primeira tela
/// que ela alcança — o app não sabe de permissão, e não precisa saber.
pub fn abrir_aba_do_flow(
    app: &AppHandle<Wry>,
    url: Option<Url>,
    depois_de: Option<String>,
    na_frente: bool,
) -> Option<String> {
    if let Some(u) = &url {
        if !regras::eh_endereco_do_flow(u) {
            return None;
        }
    }
    let janela = app.get_window("main")?;
    let abas = app.state::<Abas>();
    let id = abas.com(|e| {
        // O 1 é o `haxys` original; reabrir depois de fechá-lo não pode reusar um id vivo.
        loop {
            e.proximo_numero = e.proximo_numero.max(2);
            let id = regras::id_de_aba_do_flow(e.proximo_numero);
            e.proximo_numero += 1;
            if !e.views.contains_key(&id) {
                break id;
            }
        }
    });
    let url = url.or_else(|| format!("{}/", navegacao::ORIGEM_DO_FLOW).parse().ok());
    criar_view(&janela, &abas, &id, url, depois_de.as_deref())?;
    reposicionar(&janela, &abas);
    if na_frente {
        trocar(app, &id);
    } else {
        redesenhar_barra(app);
    }
    log_info!("aba {id} aberta{}", if na_frente { "" } else { " atrás" });
    Some(id)
}

pub fn fechar_aba_do_flow(app: &AppHandle<Wry>, id: &str) {
    let abas = app.state::<Abas>();
    if !abas.com(|e| regras::pode_fechar(&e.ordem_do_flow, id)) {
        return;
    }
    destruir_view(app, &abas, id);
    if let Some(janela) = app.get_window("main") {
        reposicionar(&janela, &abas);
    }
    redesenhar_barra(app);
}

/// Ctrl+Tab / Ctrl+Shift+Tab — na ordem da barra, serviços inclusive.
pub fn ir_para_vizinha(app: &AppHandle<Wry>, passo: i32) {
    let abas = app.state::<Abas>();
    let destino = regras::vizinha_na_fila(&abas.ordem_da_barra(), &abas.ativa(), passo);
    if let Some(d) = destino {
        trocar(app, &d);
    }
}

pub fn trocar(app: &AppHandle<Wry>, id: &str) {
    let abas = app.state::<Abas>();
    // Aba fechada não é destino: ignorar é melhor que esconder todas e mostrar janela vazia.
    let mudou = abas.com(|e| {
        if e.ativa == id || !e.views.contains_key(id) {
            return false;
        }
        e.ativa = id.to_string();
        if eh_aba_do_flow(id) {
            e.ultima_do_flow = id.to_string();
        }
        true
    });
    if !mudou {
        return;
    }
    // Mostrar a nova ANTES de esconder as outras: nunca um quadro de janela vazia.
    let todas = abas.todas();
    if let Some((_, v)) = todas.iter().find(|(k, _)| k == id) {
        let _ = v.show();
        // O foco do teclado vai junto: sem isto, Ctrl+W logo depois de trocar agiria na anterior.
        let _ = v.set_focus();
    }
    for (k, v) in &todas {
        if k != id {
            let _ = v.hide();
        }
    }
    redesenhar_barra(app);
}

// ── Zoom ─────────────────────────────────────────────────────────────

/// O zoom é do SERVIÇO: todas as abas do Flow têm o mesmo tamanho.
pub fn aplicar_zoom(abas: &Abas, id: &str) {
    let fator = settings::zoom_da_aba(servico_da_aba(id));
    if let Some(v) = abas.view(id) {
        let _ = v.set_zoom(fator);
    }
}

pub fn aplicar_zoom_em_todas(abas: &Abas) {
    for (id, _) in abas.todas() {
        aplicar_zoom(abas, &id);
    }
}

/// Ctrl+= / Ctrl+− / Ctrl+0 na aba ativa.
pub fn ajustar_zoom_da_ativa(abas: &Abas, passo: f64) {
    let servico = servico_da_aba(&abas.ativa()).to_string();
    let atual = settings::zoom_da_aba(&servico);
    let alvo = if passo == 0.0 {
        1.0
    } else {
        ((atual + passo) * 100.0).round() / 100.0
    }
    .clamp(ZOOM_MINIMO, ZOOM_MAXIMO);

    settings::gravar_zoom_da_aba(&servico, alvo);
    for (id, _) in abas.todas() {
        if servico_da_aba(&id) == servico {
            aplicar_zoom(abas, &id);
        }
    }
    log_info!("zoom de {servico} em {:.0}%", alvo * 100.0);
}

// ── Arranque ─────────────────────────────────────────────────────────

pub fn montar(janela: &Window<Wry>, abas: &Abas) {
    abas.com(|e| {
        e.ativa = ABA_FIXA.to_string();
        e.ultima_do_flow = ABA_FIXA.to_string();
        e.proximo_numero = 2;
    });
    for nome in settings::ler_ajustes().visible_tabs {
        criar_view(janela, abas, &nome, None, None);
    }
    reposicionar(janela, abas);
}

/// Recarrega a aba ativa. Recarregar a JANELA apagaria a barra de título, que é uma webview
/// irmã — por isso todo reload é redirecionado para a aba.
pub fn recarregar_ativa(abas: &Abas, sem_cache: bool) {
    let Some(v) = abas.view(&abas.ativa()) else { return };
    if sem_cache {
        webview2::recarregar_sem_cache(&v);
    } else {
        let _ = v.reload();
    }
}

/// F12 / Ctrl+Shift+I na aba ativa.
pub fn devtools_da_ativa(abas: &Abas) {
    if let Some(v) = abas.view(&abas.ativa()) {
        if v.is_devtools_open() {
            v.close_devtools();
        } else {
            v.open_devtools();
        }
    }
}

/// Uma webview qualquer das abas — o perfil é um só, então serve para o que é do perfil.
pub fn qualquer_view(abas: &Abas) -> Option<Webview<Wry>> {
    abas.todas().into_iter().next().map(|(_, v)| v)
}

/// Leva a aba do Flow em foco para a tela de ajustes — o caminho de ida do menu da bandeja.
pub fn abrir_ajustes(app: &AppHandle<Wry>) {
    let abas = app.state::<Abas>();
    let Some(id) = abas.aba_do_flow_em_foco() else { return };
    trocar(app, &id);
    let alvo = format!("{}/settings/dispositivo", navegacao::ORIGEM_DO_FLOW);
    if let (Ok(url), Some(v)) = (alvo.parse(), abas.view(&id)) {
        let _ = v.navigate(url);
    }
}

/// Manda a barra se redesenhar. A barra é outra webview: o Rust é o único caminho até ela.
pub fn redesenhar_barra(app: &AppHandle<Wry>) {
    if let Some(chrome) = app.get_webview(ROTULO_DO_CHROME) {
        let _ = chrome.eval("window.__haxysRedesenhar && window.__haxysRedesenhar()");
    }
}
