//! O POPUP DE LOGIN DA GOOGLE — porte de `openLoginPopup` do main.js.
//!
//! A Google recusa navegador embarcado na tela de login. A saída que o app Electron encontrou
//! e que continua valendo: abrir o login numa janela separada anunciando-se como Chrome de
//! CELULAR — a versão para telefone passa sem a checagem que barra Chromium hospedado.
//!
//! A janela divide o mesmo perfil de dados do WebView2 com as abas, então o cookie que ela
//! recebe já vale para todas — é o equivalente ao `partition: 'persist:haxysflow'`.

use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder, Wry};

use crate::navegacao;
use crate::{log_info, log_warn};

const ROTULO: &str = "login";

pub fn abrir_popup(app: &AppHandle<Wry>, url: Url, aba_de_origem: String) {
    if let Some(existente) = app.get_webview_window(ROTULO) {
        let _ = existente.set_focus();
        return;
    }

    let app_para_guarda = app.clone();
    let construtor = WebviewWindowBuilder::new(app, ROTULO, WebviewUrl::External(url))
        .title("Fazer login — Google")
        .inner_size(460.0, 720.0)
        .resizable(true)
        .minimizable(false)
        .maximizable(false)
        .user_agent(&navegacao::user_agent_mobile())
        .on_navigation(move |destino| {
            // Terminou de autenticar quando sai do domínio de login. Aí a janela fecha e a
            // aba que pediu o login vai para a URL de chegada — é ela que carrega o token do
            // redirecionamento, então mandar a aba para "a mesma de antes" perderia a sessão.
            let host = destino.host_str().unwrap_or("");
            let ainda_no_login = matches!(
                host,
                "accounts.google.com" | "ssl.gstatic.com" | "apis.google.com" | "myaccount.google.com"
            );
            if ainda_no_login {
                return true;
            }

            fechar(&app_para_guarda);

            if let Some(view) = app_para_guarda
                .webview_windows()
                .into_iter()
                .find(|(rotulo, _)| rotulo == "main")
                .map(|(_, w)| w)
            {
                let _ = view.set_focus();
            }
            if let Some(aba) = app_para_guarda
                .webviews()
                .into_iter()
                .find(|(rotulo, _)| rotulo == &aba_de_origem)
                .map(|(_, v)| v)
            {
                let _ = aba.navigate(destino.clone());
            }
            false
        });

    match construtor.build() {
        Ok(_) => log_info!("popup de login aberto com user agent de celular"),
        Err(e) => log_warn!("não consegui abrir o popup de login: {e}"),
    }
}

pub fn fechar(app: &AppHandle<Wry>) {
    if let Some(janela) = app.get_webview_window(ROTULO) {
        let _ = janela.close();
    }
}
