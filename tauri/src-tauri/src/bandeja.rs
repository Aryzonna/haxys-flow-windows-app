//! O ÍCONE DA BANDEJA — porte de `desktop-app/src/main/tray.js`.
//!
//! O menu e a tela de ajustes do Flow leem e gravam pelo MESMO módulo (`settings`). Com dois
//! lugares mexendo no mesmo interruptor, o menu mostraria "desmarcado" para algo que a tela
//! acabou de ligar — por isso `atualizar_menu` é chamado depois de toda gravação, venha ela da
//! tela ou daqui.

use std::sync::Mutex;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};

use crate::abas::Abas;
use crate::edicao::eh_interna;
use crate::settings;
use crate::{abas, atalhos, log_warn, ponte, widget};

static BANDEJA: Mutex<Option<TrayIcon<Wry>>> = Mutex::new(None);

const ID_ABRIR: &str = "abrir";
const ID_WIDGET: &str = "widget";
const ID_RECARREGAR: &str = "recarregar";
const ID_INICIAR: &str = "iniciar-com-windows";
const ID_AJUSTES: &str = "ajustes";
const ID_SAIR: &str = "sair";

fn montar_menu(app: &AppHandle<Wry>) -> tauri::Result<Menu<Wry>> {
    let ajustes = settings::ler_ajustes();

    let rotulo_widget = if ajustes.widget_shortcut.is_empty() {
        "Widget Flutuante".to_string()
    } else {
        format!("Widget Flutuante ({})", ajustes.widget_shortcut)
    };

    Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, ID_ABRIR, "Abrir Haxys Flow", true, None::<&str>)?,
            &MenuItem::with_id(app, ID_WIDGET, rotulo_widget, true, None::<&str>)?,
            &MenuItem::with_id(app, ID_RECARREGAR, "Recarregar página", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &CheckMenuItem::with_id(
                app,
                ID_INICIAR,
                "Iniciar com Windows",
                true,
                ajustes.start_with_windows,
                None::<&str>,
            )?,
            &MenuItem::with_id(app, ID_AJUSTES, "Ajustes do aplicativo…", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, ID_SAIR, "Sair", true, None::<&str>)?,
        ],
    )
}

pub fn criar(app: &AppHandle<Wry>) -> tauri::Result<()> {
    let menu = montar_menu(app)?;

    let mut construtor = TrayIconBuilder::with_id("principal")
        .menu(&menu)
        // O rótulo distingue as duas edições no ícone — é o jeito mais rápido de saber qual
        // está instalada antes de investigar "sumiu a aba do Hub".
        .tooltip(if eh_interna() { "Haxys Flow (interna)" } else { "Haxys Flow" })
        .show_menu_on_left_click(false)
        .on_menu_event(aoClicarNoMenu)
        .on_tray_icon_event(|bandeja, evento| {
            if let TrayIconEvent::DoubleClick { .. } = evento {
                mostrar_janela(bandeja.app_handle());
            }
        });

    if let Some(icone) = app.default_window_icon() {
        construtor = construtor.icon(icone.clone());
    }

    let bandeja = construtor.build(app)?;
    if let Ok(mut g) = BANDEJA.lock() {
        *g = Some(bandeja);
    }
    Ok(())
}

#[allow(non_snake_case)]
fn aoClicarNoMenu(app: &AppHandle<Wry>, evento: tauri::menu::MenuEvent) {
    match evento.id().as_ref() {
        ID_ABRIR => mostrar_janela(app),
        ID_WIDGET => widget::alternar(app),
        ID_RECARREGAR => abas::recarregar_ativa(&app.state::<Abas>()),
        ID_INICIAR => {
            // O clique já inverteu o visual do item; o valor gravado é o oposto do que estava.
            let novo = !settings::ler_ajustes().start_with_windows;
            match settings::gravar_ajuste("startWithWindows", serde_json::json!(novo)) {
                Ok(ajustes) => {
                    ponte::aplicar_ajustes(app, "startWithWindows", &ajustes);
                    atualizar_menu(app);
                }
                Err(e) => log_warn!("não consegui gravar o início com o Windows: {e}"),
            }
        }
        ID_AJUSTES => {
            mostrar_janela(app);
            abas::abrir_ajustes(&app.state::<Abas>());
        }
        ID_SAIR => {
            crate::marcar_saindo(app);
            atalhos::desregistrar_tudo(app);
            app.exit(0);
        }
        _ => {}
    }
}

fn mostrar_janela(app: &AppHandle<Wry>) {
    if let Some(janela) = app.get_window("main") {
        let _ = janela.unminimize();
        let _ = janela.show();
        let _ = janela.set_focus();
    }
}

/// A tela de ajustes muda os mesmos valores; sem isto o menu continuaria mostrando o estado de
/// quando o app subiu.
pub fn atualizar_menu(app: &AppHandle<Wry>) {
    let Ok(menu) = montar_menu(app) else { return };
    if let Ok(g) = BANDEJA.lock() {
        if let Some(bandeja) = g.as_ref() {
            let _ = bandeja.set_menu(Some(menu));
        }
    }
}
