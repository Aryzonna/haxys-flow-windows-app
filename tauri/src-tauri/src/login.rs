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
            //
            // Mais largo que o Electron de propósito: lá a aba recebe o passo intermediário por
            // `loadURL`, que não passa pela guarda de navegação. Aqui `navigate` passa, e o passo
            // regional (`accounts.google.com.br/accounts/SetSID`) caía no navegador do sistema.
            if navegacao::eh_passo_de_login(destino) {
                return true;
            }

            // Fechar e navegar DEPOIS: isto é um aviso do motor (ver `crate::depois`).
            let destino = destino.clone();
            let aba_de_origem = aba_de_origem.clone();
            crate::depois(&app_para_guarda, move |app| {
                fechar(app);
                if let Some(janela) = app.get_window("main") {
                    let _ = janela.set_focus();
                }
                if let Some(aba) = app.get_webview(&aba_de_origem) {
                    let _ = aba.navigate(destino);
                    let _ = aba.set_focus();
                }
            });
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
