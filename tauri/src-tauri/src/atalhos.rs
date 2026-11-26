//! O ATALHO GLOBAL DO WIDGET — porte de `desktop-app/src/main/shortcuts.js`.
//!
//! A COMBINAÇÃO PODE SIMPLESMENTE NÃO SER NOSSA: o registro falha quando outro programa já
//! segurou a tecla (é o sistema todo disputando, não só este app). Antes isso virava um aviso
//! que ninguém lia e o atalho ficava morto sem explicação — o retorno sobe até a tela, que
//! consegue dizer "essa combinação já está em uso" enquanto a pessoa ainda olha para o campo.

use std::sync::Mutex;

use tauri::{AppHandle, Wry};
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
}
