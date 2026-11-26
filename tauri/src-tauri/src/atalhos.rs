//! O ATALHO GLOBAL DO WIDGET — porte de `desktop-app/src/main/shortcuts.js`.
//!
//! A COMBINAÇÃO PODE SIMPLESMENTE NÃO SER NOSSA: o registro falha quando outro programa já
//! segurou a tecla (é o sistema todo disputando, não só este app). Antes isso virava um aviso
//! que ninguém lia e o atalho ficava morto sem explicação — o retorno sobe até a tela, que
//! consegue dizer "essa combinação já está em uso" enquanto a pessoa ainda olha para o campo.

use std::collections::HashMap;
use std::sync::Mutex;

use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::settings;
use crate::{log_info, log_warn, widget};

static ATUAL: Mutex<Option<String>> = Mutex::new(None);

/// O formato gravado é o acelerador do Electron (`Ctrl+Shift+G`), porque é o que a tela do
/// Flow captura e envia — e ela não sabe (nem deve saber) qual dos dois aplicativos está do
/// outro lado. A conversão para o formato do Tauri é aqui.
fn traduzir(acelerador: &str) -> Option<Shortcut> {
    let convertido = acelerador
        .replace("CommandOrControl", "CmdOrCtrl")
        .replace("CmdOrCtrl", "Control")
        .replace("Ctrl", "Control")
        .replace("Super", "Meta");
    convertido.parse::<Shortcut>().ok()
}

/// @returns true = registrado (ou desligado de propósito), false = recusado.
pub fn registrar(app: &AppHandle<Wry>) -> bool {
    let desejado = settings::ler_ajustes().widget_shortcut;

    let ja_registrado = ATUAL.lock().ok().and_then(|g| g.clone());
    if ja_registrado.as_deref() == Some(desejado.as_str()) {
        return true;
    }

    if let Some(anterior) = ja_registrado {
        if let Some(s) = traduzir(&anterior) {
            let _ = app.global_shortcut().unregister(s);
        }
        if let Ok(mut g) = ATUAL.lock() {
            *g = None;
        }
    }

    // String vazia é estado legítimo: a pessoa pode querer a combinação livre para outro app.
    if desejado.is_empty() {
        log_info!("atalho global do widget desligado");
        return true;
    }

    let Some(atalho) = traduzir(&desejado) else {
        log_warn!("atalho global inválido ({desejado})");
        return false;
    };

    let app_para_acao = app.clone();
    let resultado = app.global_shortcut().on_shortcut(atalho, move |_, _, evento| {
        // Sem este filtro o widget abre no pressionar E fecha no soltar, e o atalho parece
        // não funcionar.
        if evento.state == ShortcutState::Pressed {
            widget::alternar(&app_para_acao);
        }
    });

    match resultado {
        Ok(()) => {
            if let Ok(mut g) = ATUAL.lock() {
                *g = Some(desejado.clone());
            }
            log_info!("atalho global {desejado} registrado");
            true
        }
        Err(e) => {
            log_warn!("atalho global {desejado} recusado — outro programa já usa ({e})");
            false
        }
    }
}

/// Reaplica depois que a tela troca a combinação.
pub fn reregistrar(app: &AppHandle<Wry>) -> bool {
    registrar(app)
}

pub fn desregistrar_tudo(app: &AppHandle<Wry>) {
    let _ = app.global_shortcut().unregister_all();
    if let Ok(mut g) = ATUAL.lock() {
        *g = None;
    }
    if let Ok(mut g) = COPILOTO.lock() {
        *g = None;
    }
}

// ── Atalhos do COPILOTO, pedidos pela página ─────────────────────────
//
// Porte da metade nova de `shortcuts.js`. A do widget é do aplicativo (está nos ajustes); estas
// são do copiloto, que vive na página — e a página é a única que sabe o que a pessoa escolheu.
//
// UMA TECLA, VÁRIAS PÁGINAS: cada aba do Flow é uma página inteira e pede as mesmas
// combinações. A tecla é registrada uma vez no sistema; as abas entram na fila dela, e quem
// recebe o disparo é a aba do Flow em foco. "Não" fica só para quando outro PROGRAMA a segura.
//
// A página é identificada pelo rótulo da webview (`haxys`, `haxys:2`, `jarvis`).

struct PedidoDeTecla {
    atalho: Shortcut,
    paginas: Vec<String>,
}

static COPILOTO: Mutex<Option<HashMap<String, PedidoDeTecla>>> = Mutex::new(None);

fn com_copiloto<T>(f: impl FnOnce(&mut HashMap<String, PedidoDeTecla>) -> T) -> T {
    let mut g = COPILOTO.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

/// Solta tudo que uma página havia pedido. A tecla só sai do sistema quando a ÚLTIMA página que
/// a pedia desiste dela.
pub fn soltar_do_copiloto(app: &AppHandle<Wry>, pagina: &str) {
    let livres: Vec<Shortcut> = com_copiloto(|mapa| {
        let mut livres = Vec::new();
        mapa.retain(|_, pedido| {
            pedido.paginas.retain(|p| p != pagina);
            if pedido.paginas.is_empty() {
                livres.push(pedido.atalho);
                false
            } else {
                true
            }
        });
        livres
    });
    for atalho in livres {
        let _ = app.global_shortcut().unregister(atalho);
    }
}

fn disparar(app: &AppHandle<Wry>, combinacao: &str) {
    let paginas = com_copiloto(|mapa| mapa.get(combinacao).map(|p| p.paginas.clone()));
    let Some(paginas) = paginas else { return };
    // A página pode ter sumido sem passar pela limpeza.
    let vivas: Vec<String> = paginas.into_iter().filter(|p| app.get_webview(p).is_some()).collect();
    let Some(ultima) = vivas.last().cloned() else { return };
    // A aba do Flow que está na tela: sem isso o disparo cairia numa aba escondida.
    let em_foco = app.state::<crate::abas::Abas>().aba_do_flow_em_foco();
    let destino = em_foco.filter(|f| vivas.contains(f)).unwrap_or(ultima);
    if let Some(view) = app.get_webview(&destino) {
        let arg = serde_json::to_string(combinacao).unwrap_or_else(|_| "\"\"".into());
        let _ = view.eval(format!(
            "window.__haxysAtalhoGlobal && window.__haxysAtalhoGlobal({arg})"
        ));
    }
}

/// Registra, em nome da página, as combinações do copiloto. SUBSTITUI o conjunto anterior dela.
pub fn registrar_do_copiloto(
    app: &AppHandle<Wry>,
    pagina: &str,
    combinacoes: &[String],
) -> HashMap<String, bool> {
    soltar_do_copiloto(app, pagina);

    let mut registrados = HashMap::new();
    for combinacao in combinacoes {
        if combinacao.is_empty() {
            continue;
        }
        let ja_no_sistema = com_copiloto(|mapa| {
            mapa.get_mut(combinacao).map(|p| {
                if !p.paginas.iter().any(|x| x == pagina) {
                    p.paginas.push(pagina.to_string());
                }
            })
        });
        if ja_no_sistema.is_some() {
            registrados.insert(combinacao.clone(), true);
            continue;
        }

        let Some(atalho) = traduzir(combinacao) else {
            log_warn!("atalho do copiloto inválido ({combinacao})");
            registrados.insert(combinacao.clone(), false);
            continue;
        };
        let app_para_acao = app.clone();
        let nome = combinacao.clone();
        let ok = app
            .global_shortcut()
            .on_shortcut(atalho, move |_, _, evento| {
                if evento.state == ShortcutState::Pressed {
                    disparar(&app_para_acao, &nome);
                }
            })
            .is_ok();
        if ok {
            com_copiloto(|mapa| {
                mapa.insert(
                    combinacao.clone(),
                    PedidoDeTecla { atalho, paginas: vec![pagina.to_string()] },
                )
            });
        } else {
            log_warn!("atalho do copiloto {combinacao} recusado — já está em uso");
        }
        registrados.insert(combinacao.clone(), ok);
    }
    registrados
}
