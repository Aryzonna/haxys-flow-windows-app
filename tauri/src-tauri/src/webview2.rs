//! O QUE O TAURI NÃO EXPÕE E O WEBVIEW2 TEM — acesso direto ao motor, via `with_webview`.
//!
//! Cada função aqui cobre uma coisa que o Electron fazia por API própria:
//! - microfone sem diálogo para o Flow (o Electron concede tudo por padrão; o WebView2 pergunta,
//!   e numa janela escondida a pergunta nunca aparece — a escuta do Jarvis ficaria surda);
//! - recarregar ignorando o cache (`reloadIgnoringCache`);
//! - limpar só o cache, sem deslogar (`session.clearCache`);
//! - manter a página "visível" com a janela escondida (`backgroundThrottling: false`);
//! - saber quando a carga falhou ou o processo da página caiu (`did-fail-load`,
//!   `render-process-gone`).
//!
//! Tudo roda na thread principal (é o `with_webview` que leva para lá).

use tauri::{Runtime, Webview};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CallDevToolsProtocolMethodCompletedHandler, ClearBrowsingDataCompletedHandler,
    NavigationCompletedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler,
};
use windows::core::{Interface, BOOL, HSTRING, PWSTR};

use crate::log_warn;

/// Os sites do Haxys (Flow, Hub, Core) por HTTPS — os únicos que ganham permissão sem perguntar.
fn eh_site_do_haxys(uri: &str) -> bool {
    uri.parse::<tauri::Url>()
        .ok()
        .filter(|u| u.scheme() == "https")
        .and_then(|u| u.host_str().map(|h| h == "haxys.com.br" || h.ends_with(".haxys.com.br")))
        .unwrap_or(false)
}

#[cfg(test)]
mod testes {
    use super::eh_site_do_haxys;

    #[test]
    fn so_os_sites_do_haxys() {
        assert!(eh_site_do_haxys("https://flow2.haxys.com.br/inbox"));
        assert!(eh_site_do_haxys("https://hub.haxys.com.br/"));
        assert!(eh_site_do_haxys("https://core.haxys.com.br/x?y=1"));
        assert!(!eh_site_do_haxys("http://flow2.haxys.com.br/"));
        assert!(!eh_site_do_haxys("https://gemini.google.com/app"));
        assert!(!eh_site_do_haxys("https://haxys.com.br.evil.com/"));
        assert!(!eh_site_do_haxys("https://evilhaxys.com.br/"));
    }
}

/// TODA permissão do navegador liberada SEM PERGUNTAR — só para os sites do Haxys. É o que o
/// Electron fazia (ele concede tudo por padrão). Medido em 03/12/2026: com a lista curta de antes
/// (microfone, notificação, leitura da área de transferência, e só no Flow), localização e câmera
/// ficavam presas numa pergunta, e no Hub e no Core nem o microfone passava. Gemini e Google Flow
/// seguem com o diálogo padrão do WebView2.
pub fn liberar_permissoes_do_haxys<R: Runtime>(webview: &Webview<R>) {
    let r = webview.with_webview(|pw| unsafe {
        let Ok(core) = pw.controller().CoreWebView2() else { return };
        let mut token = 0i64;
        let handler = PermissionRequestedEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut uri = PWSTR::null();
            args.Uri(&mut uri)?;
            let uri = webview2_com::take_pwstr(uri);
            if eh_site_do_haxys(&uri) {
                args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
            }
            Ok(())
        }));
        if let Err(e) = core.add_PermissionRequested(&handler, &mut token) {
            log_warn!("não consegui ligar as permissões do Flow: {e}");
        }
    });
    if let Err(e) = r {
        log_warn!("with_webview (permissões): {e}");
    }
}

/// Recarrega ignorando o cache — Ctrl+Shift+R / Shift+F5. O WebView2 não tem o método; o
/// protocolo do DevTools tem, e funciona sem o DevTools aberto.
pub fn recarregar_sem_cache<R: Runtime>(webview: &Webview<R>) {
    let _ = webview.with_webview(|pw| unsafe {
        let Ok(core) = pw.controller().CoreWebView2() else { return };
        let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = core.CallDevToolsProtocolMethod(
            &HSTRING::from("Page.reload"),
            &HSTRING::from(r#"{"ignoreCache":true}"#),
            &handler,
        );
    });
}

/// Apaga SÓ o cache de disco do perfil (que é um só para todas as abas). Os cookies ficam: é o
/// `clearCache` do Electron, que não desloga ninguém. O `clear_all_browsing_data` do Tauri
/// apagaria tudo.
pub fn limpar_cache<R: Runtime>(webview: &Webview<R>, pronto: impl FnOnce(Result<(), String>) + Send + 'static) {
    let pronto = std::sync::Arc::new(std::sync::Mutex::new(Some(pronto)));
    let pronto_erro = pronto.clone();
    let r = webview.with_webview(move |pw| unsafe {
        let resultado = (|| -> windows::core::Result<()> {
            let core = pw.controller().CoreWebView2()?;
            let perfil = core.cast::<ICoreWebView2_13>()?.Profile()?.cast::<ICoreWebView2Profile2>()?;
            let pronto = pronto.clone();
            perfil.ClearBrowsingData(
                COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
                &ClearBrowsingDataCompletedHandler::create(Box::new(move |hr| {
                    if let Some(f) = pronto.lock().ok().and_then(|mut g| g.take()) {
                        f(hr.map_err(|e| e.to_string()));
                    }
                    Ok(())
                })),
            )
        })();
        if let Err(e) = resultado {
            if let Some(f) = pronto.lock().ok().and_then(|mut g| g.take()) {
                f(Err(e.to_string()));
            }
        }
    });
    if let Err(e) = r {
        if let Some(f) = pronto_erro.lock().ok().and_then(|mut g| g.take()) {
            f(Err(e.to_string()));
        }
    }
}

/// A página continua "visível" para o motor mesmo com a janela escondida.
///
/// No Tauri `background_throttling` não existe no Windows. Sem isto, a página de uma janela
/// escondida fica `visibilityState=hidden` e o Chromium desacelera timers e áudio — a escuta do
/// Jarvis cochilaria. O controle do WebView2 decide a visibilidade da página pelo `IsVisible`
/// dele, não pela janela.
pub fn manter_visivel<R: Runtime>(webview: &Webview<R>) {
    let _ = webview.with_webview(|pw| unsafe {
        let _ = pw.controller().SetIsVisible(true);
    });
}

/// O que acontece com a carga e com o processo da página — para quem precisa reagir (a janela
/// escondida do Jarvis volta sozinha quando cai).
pub enum Ocorrencia {
    /// A carga terminou bem, nesta URL.
    Carregou(String),
    /// A carga falhou (código de erro do WebView2).
    Falhou(i32),
    /// O processo da página caiu.
    ProcessoCaiu(i32),
}

pub fn vigiar<R: Runtime>(webview: &Webview<R>, aviso: impl Fn(Ocorrencia) + Send + Sync + 'static) {
    let aviso = std::sync::Arc::new(aviso);
    let r = webview.with_webview(move |pw| unsafe {
        let Ok(core) = pw.controller().CoreWebView2() else { return };

        let a = aviso.clone();
        let mut token = 0i64;
        let _ = core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                let Some(args) = args else { return Ok(()) };
                let mut ok = BOOL::default();
                args.IsSuccess(&mut ok)?;
                if ok.as_bool() {
                    let mut fonte = PWSTR::null();
                    if let Some(s) = sender.as_ref() {
                        s.Source(&mut fonte)?;
                    }
                    a(Ocorrencia::Carregou(webview2_com::take_pwstr(fonte)));
                } else {
                    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    args.WebErrorStatus(&mut status)?;
                    a(Ocorrencia::Falhou(status.0));
                }
                Ok(())
            })),
            &mut token,
        );

        let a = aviso.clone();
        let mut token = 0i64;
        let _ = core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut tipo = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut tipo)?;
                a(Ocorrencia::ProcessoCaiu(tipo.0));
                Ok(())
            })),
            &mut token,
        );
    });
    if let Err(e) = r {
        log_warn!("with_webview (vigia): {e}");
    }
}
