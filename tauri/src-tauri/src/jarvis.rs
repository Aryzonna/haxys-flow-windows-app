//! A TELA ESCONDIDA DO JARVIS — porte de `src/main/jarvis-escondido.js`.
//!
//! Uma janela que ninguém vê, carregando `/jarvis-escuta` do próprio Flow: o MESMO código de
//! escuta e de voz das abas (a manutenção fica toda no Flow), só que viva o tempo inteiro — com o
//! app minimizado, na bandeja, ou com a pessoa em outra aba. As abas do Flow perguntam
//! `jarvisEscondido()` e, com `true`, não pegam o microfone.
//!
//! O que este arquivo garante:
//! - não dorme: a página fica "visível" para o motor com a janela escondida
//!   (`webview2::manter_visivel`), já que `background_throttling` não existe no Windows;
//! - fala sem clique: `--autoplay-policy=no-user-gesture-required` (em `lib.rs`; é argumento do
//!   navegador e vale para o perfil inteiro — não há como ligar só nesta janela);
//! - ouve sem perguntar: microfone liberado para a origem do Flow (`webview2`);
//! - volta sozinha: caiu o processo, falhou a carga, ou caiu no login (sem sessão) → tenta de
//!   novo, com espera crescente até 1 min. Uma aba do Flow que carrega chama `recarregar()`.

use std::sync::Mutex;
use std::time::Duration;

use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry};

use crate::navegacao::{self, ORIGEM_DO_FLOW};
use crate::webview2::{self, Ocorrencia};
use crate::{log, log_info};

pub const ROTULO: &str = "jarvis";
const CAMINHO: &str = "/jarvis-escuta";
const ESPERA_MAXIMA: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Estado {
    viva: bool,
    tentativas: u32,
    encerrado: bool,
    /// Cada agendamento novo invalida o anterior — é o `clearTimeout` daqui.
    geracao: u64,
}

static ESTADO: Mutex<Option<Estado>> = Mutex::new(None);

fn com<T>(f: impl FnOnce(&mut Estado) -> T) -> T {
    let mut g = ESTADO.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Estado::default))
}

fn url() -> Url {
    format!("{ORIGEM_DO_FLOW}{CAMINHO}").parse().expect("URL fixa da escuta")
}

fn eh_da_escuta(endereco: &str) -> bool {
    endereco
        .parse::<Url>()
        .map(|u| u.origin().ascii_serialization() == ORIGEM_DO_FLOW && u.path() == CAMINHO)
        .unwrap_or(false)
}

/// Embrulha `console.warn`/`console.error` desta janela e manda para o registro do app: ninguém
/// vê o console de uma janela escondida. Só aviso e erro, para o registro não inchar.
const SCRIPT_DO_CONSOLE: &str = r#"
(function () {
  if (window.location.origin !== '__ORIGEM__') return;
  ['warn', 'error'].forEach(function (nivel) {
    var original = console[nivel];
    console[nivel] = function () {
      try {
        var texto = Array.prototype.map.call(arguments, function (a) {
          if (a instanceof Error) return a.stack || a.message;
          if (typeof a === 'object') { try { return JSON.stringify(a); } catch (e) { return String(a); } }
          return String(a);
        }).join(' ').slice(0, 500);
        var i = window.__TAURI_INTERNALS__;
        if (i && i.invoke) i.invoke('jarvis_console', { nivel: nivel, mensagem: texto }).catch(function () {});
      } catch (e) {}
      return original.apply(console, arguments);
    };
  });
})();
"#;

pub fn iniciar(app: &AppHandle<Wry>) {
    abrir(app);
}

fn abrir(app: &AppHandle<Wry>) {
    if com(|e| e.encerrado) {
        return;
    }
    if app.get_webview_window(ROTULO).is_some() {
        return carregar(app);
    }

    let app_nav = app.clone();
    let construtor = WebviewWindowBuilder::new(app, ROTULO, WebviewUrl::External(url()))
        .title("Haxys Flow — escuta do Jarvis")
        .visible(false)
        .skip_taskbar(true)
        .focused(false)
        .inner_size(480.0, 320.0)
        .user_agent(&navegacao::user_agent_desktop())
        .initialization_script(navegacao::script_da_ponte())
        .initialization_script(SCRIPT_DO_CONSOLE.replace("__ORIGEM__", ORIGEM_DO_FLOW))
        .on_navigation(move |destino| {
            // O login da Google não acontece aqui: sem sessão, a escuta espera a pessoa entrar
            // numa aba (que chama `recarregar`).
            if navegacao::eh_login(destino) {
                return false;
            }
            if navegacao::permitida(destino) {
                return true;
            }
            crate::abrir_no_sistema(&app_nav, destino.as_str());
            false
        })
        // Nada de abrir janela nova a partir daqui.
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny);

    let janela = match construtor.build() {
        Ok(j) => j,
        Err(e) => {
            agendar(app, &format!("não abriu: {e}"));
            return;
        }
    };

    let webview = janela.as_ref().clone();
    webview2::liberar_permissoes_do_flow(&webview);
    webview2::manter_visivel(&webview);

    let app_vigia = app.clone();
    webview2::vigiar(&webview, move |ocorrencia| {
        let app = app_vigia.clone();
        // Reagir FORA do evento do motor: recarregar ou destruir a janela dentro dele trava.
        let _ = app_vigia.run_on_main_thread(move || match ocorrencia {
            Ocorrencia::Carregou(endereco) => {
                if eh_da_escuta(&endereco) {
                    com(|e| {
                        e.viva = true;
                        e.tentativas = 0;
                    });
                    log_info!("[Jarvis] tela escondida no ar");
                } else {
                    // Sem sessão o Flow manda para o login.
                    agendar(&app, &format!("parou em {endereco}"));
                }
            }
            Ocorrencia::Falhou(codigo) => agendar(&app, &format!("falha {codigo}")),
            // 0, 1 e 2: o navegador, a página ou a página travada. Os outros (iframe, GPU,
            // utilitários) o motor refaz sozinho e a página continua viva.
            Ocorrencia::ProcessoCaiu(tipo) if tipo <= 2 => {
                agendar(&app, &format!("processo caiu ({tipo})"));
                if let Some(j) = app.get_webview_window(ROTULO) {
                    let _ = j.destroy();
                }
            }
            Ocorrencia::ProcessoCaiu(_) => {}
        });
    });

    let app_fechou = app.clone();
    janela.on_window_event(move |evento| {
        if let WindowEvent::Destroyed = evento {
            if !com(|e| e.encerrado) {
                agendar(&app_fechou, "janela fechada");
            }
        }
    });
}

fn carregar(app: &AppHandle<Wry>) {
    if com(|e| e.encerrado) {
        return;
    }
    match app.get_webview_window(ROTULO) {
        Some(j) => {
            let _ = j.navigate(url());
        }
        None => abrir(app),
    }
}

fn agendar(app: &AppHandle<Wry>, motivo: &str) {
    let Some((espera, geracao)) = com(|e| {
        e.viva = false;
        if e.encerrado {
            return None;
        }
        let espera = (Duration::from_secs(5) * 2u32.pow(e.tentativas.min(4))).min(ESPERA_MAXIMA);
        e.tentativas += 1;
        e.geracao += 1;
        Some((espera, e.geracao))
    }) else {
        return;
    };
    log::escrever(
        "INFO",
        &format!("[Jarvis] tela escondida fora ({motivo}); nova tentativa em {} s", espera.as_secs()),
    );
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(espera);
        if com(|e| e.geracao == geracao && !e.encerrado) {
            let app2 = app.clone();
            let _ = app.run_on_main_thread(move || carregar(&app2));
        }
    });
}

/// A escuta está carregada na página certa (logada) agora?
pub fn viva(app: &AppHandle<Wry>) -> bool {
    com(|e| e.viva) && app.get_webview_window(ROTULO).is_some()
}

/// Tentar já (ex.: a pessoa acabou de entrar na conta numa aba).
pub fn recarregar(app: &AppHandle<Wry>) {
    if com(|e| e.encerrado) || viva(app) {
        return;
    }
    com(|e| {
        e.tentativas = 0;
        e.geracao += 1;
    });
    carregar(app);
}

/// Chamado na saída do app: nada de reagendar enquanto as janelas fecham.
pub fn encerrar(app: &AppHandle<Wry>) {
    com(|e| {
        e.encerrado = true;
        e.viva = false;
        e.geracao += 1;
    });
    if let Some(j) = app.get_webview_window(ROTULO) {
        let _ = j.destroy();
    }
}

/// O que a escuta avisou no console (ver `SCRIPT_DO_CONSOLE`).
pub fn registrar_console(nivel: &str, mensagem: &str) {
    let rotulo = if nivel == "warn" { "aviso" } else { "erro" };
    let mensagem: String = mensagem.chars().take(500).collect();
    log::escrever("WARN", &format!("[Jarvis] {rotulo}: {mensagem}"));
}
