//! O WIDGET FLUTUANTE — porte de `desktop-app/src/main/widget.js`.
//!
//! Uma janela pequena e sempre no topo com o Gemini, chamada pelo atalho global. Divide o
//! mesmo perfil de dados das abas, então já entra logada.
//!
//! Esconde em vez de fechar: recriar a janela recarregaria o Gemini do zero e perderia a
//! conversa em andamento, que é justamente o que quem usa o atalho não quer.

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder, Wry};

use crate::navegacao;
use crate::store;
use crate::{log_info, log_warn};

const ROTULO: &str = "widget";
const GEMINI: &str = "https://gemini.google.com";

/// A faixa de arrasto e o lembrete do atalho: a janela não tem decoração, então sem isto não
/// há por onde pegá-la, e nada na tela diz como fechá-la.
const CSS: &str = r#"
  html {
    border: 1px solid rgba(255, 255, 255, 0.06);
    border-radius: 12px;
  }
  html::before {
    content: '';
    position: fixed;
    top: 0; left: 0; right: 0;
    height: 48px;
    -webkit-app-region: drag;
  }
  button, a, input, select, textarea,
  [role="button"], [role="link"], [role="menuitem"],
  [role="tab"], [role="combobox"], [role="listbox"],
  [data-tooltip], mat-icon, .mdc-icon-button,
  .gmat-mdc-button, .navigation-rail, .toolbar-actions {
    -webkit-app-region: no-drag !important;
  }
"#;

pub fn esta_aberto(app: &AppHandle<Wry>) -> bool {
    app.get_webview_window(ROTULO)
        .and_then(|j| j.is_visible().ok())
        .unwrap_or(false)
}

pub fn alternar(app: &AppHandle<Wry>) {
    if esta_aberto(app) {
        esconder(app);
    } else {
        mostrar(app);
    }
}

pub fn mostrar(app: &AppHandle<Wry>) {
    if let Some(janela) = app.get_webview_window(ROTULO) {
        let _ = janela.show();
        let _ = janela.set_focus();
        store::set_last_widget_open(true);
        return;
    }
    criar(app);
    store::set_last_widget_open(true);
}

pub fn esconder(app: &AppHandle<Wry>) {
    if let Some(janela) = app.get_webview_window(ROTULO) {
        let _ = janela.hide();
    }
    store::set_last_widget_open(false);
}

fn criar(app: &AppHandle<Wry>) {
    let b = store::widget_bounds();
    let url = match GEMINI.parse() {
        Ok(u) => u,
        Err(e) => {
            log_warn!("URL do widget inválida: {e}");
            return;
        }
    };

    // O CSS entra por script de inicialização (não por `insertCSS`, que o Tauri não tem):
    // roda antes da página e sobrevive à navegação interna do Gemini, que troca de rota sem
    // recarregar — um `insertCSS` uma-vez-só sumiria na primeira troca de conversa.
    let estilo = format!(
        r#"window.addEventListener('DOMContentLoaded',function(){{
             var s=document.createElement('style');
             s.textContent={};
             document.head.appendChild(s);
           }});"#,
        serde_json::to_string(CSS).unwrap_or_else(|_| "''".into())
    );

    let mut construtor = WebviewWindowBuilder::new(app, ROTULO, WebviewUrl::External(url))
        .title("Gemini")
        .inner_size(b.width, b.height)
        .min_inner_size(320.0, 400.0)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(true)
        .user_agent(&navegacao::user_agent_desktop())
        .initialization_script(navegacao::script_da_ponte())
        .initialization_script(estilo)
        // Ver o comentário em `abas.rs`: sem isto, arrastar arquivo para o Gemini não funciona.
        .disable_drag_drop_handler()
        // Sem isto o WebView2 engole o link de "nova aba" (fonte citada numa resposta do
        // Gemini, por exemplo) e nada acontece. Vai para o navegador do sistema.
        .on_new_window({
            let app = app.clone();
            move |url, _| {
                let url = url.to_string();
                crate::depois(&app, move |app| crate::abrir_no_sistema(app, &url));
                tauri::webview::NewWindowResponse::Deny
            }
        });

    if let (Some(x), Some(y)) = (b.x, b.y) {
        construtor = construtor.position(x, y);
    }

    match construtor.build() {
        Ok(janela) => {
            log_info!("widget flutuante aberto");
            // Fechar pelo X do sistema (Alt+F4) esconde, para não perder a conversa — é o
            // mesmo tratamento do `close` interceptado no widget.js.
            let app_clone = app.clone();
            let janela_clone = janela.clone();
            janela.on_window_event(move |evento| match evento {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if !crate::esta_saindo(&app_clone) {
                        api.prevent_close();
                        let _ = janela_clone.hide();
                        store::set_last_widget_open(false);
                    }
                }
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                    gravar_bounds(&janela_clone);
                }
                _ => {}
            });
        }
        Err(e) => log_warn!("não consegui abrir o widget: {e}"),
    }
}

fn gravar_bounds(janela: &tauri::WebviewWindow<Wry>) {
    let escala = janela.scale_factor().unwrap_or(1.0);
    let Ok(tamanho) = janela.inner_size() else { return };
    let posicao = janela.outer_position().ok();

    store::set_widget_bounds(store::Bounds {
        width: tamanho.width as f64 / escala,
        height: tamanho.height as f64 / escala,
        x: posicao.map(|p| p.x as f64 / escala),
        y: posicao.map(|p| p.y as f64 / escala),
    });
}
