//! HAXYS FLOW — edição Tauri.
//!
//! Porte do app Electron que mora em `desktop-app/`. Os dois são para COEXISTIR enquanto a
//! estabilidade deste é medida: identifier diferente (`com.haxys.tauri`), pasta de dados
//! diferente, canal de atualização diferente. Instalar um não mexe no outro.
//!
//! A arquitetura é a mesma do lado Electron e pela mesma razão: a janela principal não tem
//! conteúdo próprio, ela hospeda uma webview para a barra de título e uma por aba. Ver
//! `abas.rs`.

mod abas;
mod abas_do_flow;
mod atalhos;
mod atualizador;
mod bandeja;
mod edicao;
mod jarvis;
mod log;
mod login;
mod motor;
mod navegacao;
mod ponte;
mod settings;
mod store;
mod webview2;
mod widget;

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::window::WindowBuilder;
use tauri::{AppHandle, Manager, WindowEvent, Wry};

use abas::Abas;

/// Quem abriu o app: o Windows no login, ou uma pessoa clicando no ícone? A distinção decide o
/// que fazer com `startMode` — "iniciar minimizado" é sobre o login automático; quem clica no
/// ícone quer a janela na frente, sempre.
static ARRANQUE_AUTOMATICO: AtomicBool = AtomicBool::new(false);
static SAINDO: AtomicBool = AtomicBool::new(false);

pub fn marcar_saindo(app: &AppHandle<Wry>) {
    SAINDO.store(true, Ordering::SeqCst);
    // Antes de as janelas fecharem: a escuta escondida não pode se reagendar no caminho.
    jarvis::encerrar(app);
}

pub fn esta_saindo(_app: &AppHandle<Wry>) -> bool {
    SAINDO.load(Ordering::SeqCst)
}

/// Roda `f` na thread principal, DEPOIS — nunca dentro de quem chamou.
///
/// Toda reação a evento do motor (título mudou, carga terminou, pedido de janela nova, processo
/// caiu) passa por aqui. Esses avisos chegam na thread principal com o Tauri no meio do que
/// estava fazendo, e mexer em webview ali dentro trava o app inteiro. `run_on_main_thread`
/// sozinho NÃO adia: chamado da própria thread principal, ele executa na hora
/// (`send_user_message` no tauri-runtime-wry). Por isso o pulo por outra thread, que faz o pedido
/// entrar na fila de eventos.
pub fn depois(app: &AppHandle<Wry>, f: impl FnOnce(&AppHandle<Wry>) + Send + 'static) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let alvo = app.clone();
        let _ = app.run_on_main_thread(move || f(&alvo));
    });
}

pub fn abrir_no_sistema(app: &AppHandle<Wry>, url: &str) {
    use tauri_plugin_opener::OpenerExt;
    // `mailto:` e `tel:` também: o Flow tem botão de ligar e link de e-mail, e quem os abre é o
    // programa do sistema (o Electron fazia o mesmo com `shell.openExternal`).
    if ["http://", "https://", "mailto:", "tel:"].iter().any(|p| url.starts_with(p)) {
        // Registrado sempre: uma página mandada para fora sem aviso parece "o app abriu o
        // Chrome sozinho", e sem esta linha não há como saber qual endereço foi. Só até o `?`: a
        // consulta pode carregar token de sessão (o `SetSID` da Google carrega).
        let sem_consulta = url.split(['?', '#']).next().unwrap_or(url);
        log_info!("aberto no navegador do sistema: {sem_consulta}");
        let _ = app.opener().open_url(url, None::<&str>);
    }
}

pub fn sincronizar_inicio_com_windows(app: &AppHandle<Wry>, ligado: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let gerente = app.autolaunch();

    // NÃO CHAMAR `disable()` NO QUE JÁ ESTÁ DESLIGADO. O plugin apaga a entrada do registro do
    // Windows, e apagar o que não existe devolve "arquivo não encontrado" (os error 2) — que
    // caía no log como se gravar o ajuste tivesse falhado, em TODO arranque de quem nunca
    // ligou a opção. Um aviso que aparece sempre e não significa nada treina quem der suporte
    // a ignorar o log inteiro.
    let ja_esta = gerente.is_enabled().unwrap_or(false);
    if ja_esta == ligado {
        return;
    }

    let resultado = if ligado { gerente.enable() } else { gerente.disable() };
    match resultado {
        Ok(()) => log_info!("início com o Windows: {}", if ligado { "ligado" } else { "desligado" }),
        Err(e) => log_warn!("não consegui gravar o início automático: {e}"),
    }
}

/// O X da janela: bandeja ou sair de verdade, conforme o ajuste.
///
/// Até a 1.1.x do app Electron o X SEMPRE escondia, e só "Sair" no menu da bandeja encerrava —
/// quem não conhecia a bandeja fechava o app e ele continuava rodando.
pub fn fechar_janela_principal(app: &AppHandle<Wry>) {
    if settings::ler_ajustes().close_action == "quit" {
        marcar_saindo(app);
        atalhos::desregistrar_tudo(app);
        app.exit(0);
        return;
    }
    if let Some(janela) = app.get_window("main") {
        let _ = janela.hide();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Chamado pelo instalador, elevado: cria as regras e sai, antes de existir janela.
    if let Some(codigo) = motor::processos::firewall::atender_instalador(std::env::args()) {
        std::process::exit(codigo);
    }

    ARRANQUE_AUTOMATICO.store(
        std::env::args().any(|a| a.contains("--autostart") || a.contains("--hidden")),
        Ordering::SeqCst,
    );

    // ACELERAÇÃO POR HARDWARE — precisa ser decidida ANTES de qualquer webview existir, e a
    // única via no WebView2 é um argumento de linha de comando do navegador. Depois que o
    // motor sobe não há como desligar, e é por isso que a tela avisa que só vale reiniciando.
    //
    // A leitura do disco aqui é direta (o `store` ainda não subiu, porque depende do diretório
    // de dados que só o `setup` conhece) — é o mesmo ovo-e-galinha do `disableHardwareAcceleration`
    // no lado Electron, resolvido do mesmo jeito: ler cru, uma vez, antes de tudo.
    //
    // O MESMO conjunto vale para todas as webviews: elas dividem um perfil, e o WebView2 recusa
    // criar uma webview com argumentos diferentes dos do perfil já aberto.
    //
    // `--autoplay-policy` é da escuta escondida do Jarvis, que fala sem ninguém clicar nela. No
    // Electron isso era só daquela janela; aqui é argumento do navegador e vale para todas as
    // abas — não há como ligar numa só.
    //
    // O que já vier na variável é mantido: é por ela que se liga `--remote-debugging-port` para
    // inspecionar o app instalado (inclusive a janela escondida do Jarvis).
    let mut argumentos = vec!["--autoplay-policy=no-user-gesture-required".to_string()];
    if aceleracao_desligada_no_disco() {
        argumentos.extend(["--disable-gpu".to_string(), "--disable-gpu-compositing".to_string()]);
    }
    if let Ok(de_fora) = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS") {
        if !de_fora.trim().is_empty() {
            argumentos.push(de_fora);
        }
    }
    std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", argumentos.join(" "));

    tauri::Builder::default()
        // Precisa ser o PRIMEIRO plugin, por exigência do próprio: é ele que intercepta a
        // segunda instância antes de ela montar janela nenhuma.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // Se a segunda instância também veio do arranque automático, não mostrar a janela:
            // acontece quando há entradas duplicadas no registro do Windows.
            let escondida = argv
                .iter()
                .any(|a| a.contains("--autostart") || a.contains("--hidden"));
            if escondida {
                return;
            }
            if let Some(janela) = app.get_window("main") {
                let _ = janela.unminimize();
                let _ = janela.show();
                let _ = janela.set_focus();
            }
        }))
        // SEM O SCRIPT DE LINKS DO OPENER. Por padrão ele injeta em TODA webview um ouvinte que
        // cancela o clique em `<a target="_blank">` (e em Ctrl/Shift+clique) e pede ao plugin
        // para abrir o link — só que as abas são sites remotos, sem permissão para o plugin, e o
        // pedido morria calado: link de fora no inbox não fazia NADA (medido em 03/12/2026).
        // Desligado, o clique vira pedido de janela nova e segue `pedir_janela_nova` (abas.rs).
        .plugin(tauri_plugin_opener::Builder::new().open_js_links_on_click(false).build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // O argumento é o que faz o app saber, no arranque, que quem o abriu foi o Windows
            // e não uma pessoa clicando no ícone.
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        // O ENDEREÇO DO CANAL NÃO É ESCOLHIDO AQUI, e não por preguiça: o plugin do updater não
        // aceita endpoint em tempo de execução (só `target`, `pubkey`, `headers`). Então o
        // canal de cada edição vem do config — `tauri.conf.json` para a pública e
        // `tauri.interna.conf.json` sobrepondo para a interna, que é o mesmo desenho do
        // `--config.publish.channel=interna` no lado electron-builder.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Abas::default())
        .invoke_handler(tauri::generate_handler![
            ponte::janela_minimizar,
            ponte::janela_fechar,
            ponte::janela_alternar_maximizada,
            ponte::aba_trocar,
            ponte::aba_ativa,
            ponte::aba_fechar,
            ponte::aba_tecla,
            ponte::aba_abrir,
            ponte::aba_devtools,
            ponte::app_jarvis_escondido,
            ponte::app_copiloto_atalhos,
            ponte::jarvis_console,
            ponte::zoom_ajustar,
            ponte::aba_recarregar,
            ponte::abrir_externo,
            ponte::app_versao,
            ponte::app_abas,
            ponte::app_ajustes_ler,
            ponte::app_ajustes_gravar,
            ponte::app_atualizacao_procurar,
            ponte::app_atualizacao_instalar,
            ponte::app_manutencao_limpar_cache,
            ponte::app_manutencao_sair_das_contas,
            ponte::app_manutencao_abrir_pasta,
            ponte::app_manutencao_abrir_log,
            ponte::app_manutencao_limpar_log,
            ponte::app_reiniciar,
            ponte::widget_alternar,
            ponte::app_estado_inicial,
            ponte::motor_estado,
            ponte::motor_parear,
            ponte::motor_desparear,
        ])
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir).ok();
            store::iniciar(dir.clone());
            log::iniciar(dir);
            settings::migrar_abas_legadas();

            let ajustes = settings::ler_ajustes();
            log_info!(
                "versão {} — edição {} — canal {} — WebView2 {} — abas: {}",
                app.package_info().version,
                edicao::edicao(),
                atualizador::canal(),
                navegacao::versao_do_chromium(),
                settings::nomes_das_abas().join(", ")
            );

            let janela = montar_janela(app.handle())?;
            // As abas ANTES da barra: a barra pede a lista assim que carrega, e com as abas ainda
            // por nascer ela se desenharia vazia.
            abas::montar(&janela, &app.state::<Abas>());
            log_info!("[arranque] abas montadas: {:?}", app.state::<Abas>().ordem_da_barra());
            abas::criar_chrome(&janela)?;
            abas::reposicionar(&janela, &app.state::<Abas>());

            bandeja::criar(app.handle())?;
            atalhos::registrar(app.handle());
            atualizador::iniciar(app.handle());

            // O interruptor da tela e o registro do Windows precisam concordar já no arranque:
            // desinstalar/reinstalar o app apaga a entrada do registro e deixaria a tela
            // afirmando "ligado" para algo que não acontece mais.
            sincronizar_inicio_com_windows(app.handle(), ajustes.start_with_windows);

            if store::last_widget_open() {
                widget::mostrar(app.handle());
            }

            aplicar_modo_de_arranque(&janela, &ajustes.start_mode);

            jarvis::iniciar(app.handle());

            let motor = motor::Motor::iniciar(app.handle().clone());
            app.manage(motor.clone());
            log_info!("motor: inicializado");
            tauri::async_runtime::spawn(async move {
                motor.iniciar_se_pareado().await;
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, evento| {
            if matches!(
                evento,
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
            ) {
                if let Some(motor) = app.try_state::<motor::Motor>() {
                    tauri::async_runtime::block_on(motor.encerrar());
                }
            }
        });
}

fn aceleracao_desligada_no_disco() -> bool {
    let Some(base) = dirs_do_app() else { return false };
    let arquivo = base.join("haxysflow-settings.json");
    let Ok(texto) = std::fs::read_to_string(arquivo) else { return false };
    serde_json::from_str::<serde_json::Value>(&texto)
        .ok()
        .and_then(|v| v.get("hardwareAcceleration").and_then(|x| x.as_bool()))
        == Some(false)
}

/// O mesmo caminho que o Tauri usa para `app_data_dir`, calculado sem o AppHandle — que ainda
/// não existe no momento em que a aceleração precisa ser decidida.
fn dirs_do_app() -> Option<std::path::PathBuf> {
    let base = std::env::var("APPDATA").ok()?;
    Some(std::path::PathBuf::from(base).join("com.haxys.tauri"))
}

fn montar_janela(app: &AppHandle<Wry>) -> tauri::Result<tauri::Window<Wry>> {
    let b = store::main_bounds();

    let mut construtor = WindowBuilder::new(app, "main")
        .title("Haxys Flow")
        .inner_size(b.width, b.height)
        .min_inner_size(900.0, 600.0)
        .visible(false)
        // O Tauri não tem equivalente ao `titleBarOverlay` do Electron no Windows
        // (titleBarStyle é macOS-only; ver tauri#9458). Então a decoração inteira sai e os
        // três botões são desenhados por nós, na barra. O custo é o Snap Layouts do Windows 11
        // (tauri#4531): sem o botão de maximizar NATIVO, o menu de layouts não abre no hover.
        .decorations(false)
        .background_color(tauri::window::Color(10, 10, 10, 255));

    if let (Some(x), Some(y)) = (b.x, b.y) {
        construtor = construtor.position(x, y);
    }

    let janela = construtor.build()?;

    let app_para_eventos = app.clone();
    let janela_para_eventos = janela.clone();
    janela.on_window_event(move |evento| match evento {
        WindowEvent::Resized(_) => {
            abas::reposicionar(&janela_para_eventos, &app_para_eventos.state::<Abas>());
            gravar_bounds(&janela_para_eventos);
        }
        WindowEvent::Moved(_) => gravar_bounds(&janela_para_eventos),
        WindowEvent::CloseRequested { api, .. } => {
            if !esta_saindo(&app_para_eventos) {
                api.prevent_close();
                fechar_janela_principal(&app_para_eventos);
            }
        }
        _ => {}
    });

    Ok(janela)
}

fn gravar_bounds(janela: &tauri::Window<Wry>) {
    if janela.is_maximized().unwrap_or(false) || janela.is_minimized().unwrap_or(false) {
        return;
    }
    let escala = janela.scale_factor().unwrap_or(1.0);
    let Ok(tamanho) = janela.inner_size() else { return };
    let posicao = janela.outer_position().ok();

    store::set_main_bounds(store::Bounds {
        width: tamanho.width as f64 / escala,
        height: tamanho.height as f64 / escala,
        x: posicao.map(|p| p.x as f64 / escala),
        y: posicao.map(|p| p.y as f64 / escala),
    });
}

/// "Maximizada" vale sempre; "minimizada" e "só na bandeja" valem quando foi o WINDOWS que
/// abriu o app. Quem clica no ícone está pedindo a janela — abrir minimizado nesse caso parece
/// que o clique não funcionou, e a pessoa clica de novo (e esbarra na instância única).
fn aplicar_modo_de_arranque(janela: &tauri::Window<Wry>, modo: &str) {
    let automatico = ARRANQUE_AUTOMATICO.load(Ordering::SeqCst);
    let modo = if automatico {
        modo
    } else if modo == "maximized" {
        "maximized"
    } else {
        "window"
    };

    match modo {
        "tray" => {}
        "maximized" => {
            let _ = janela.maximize();
            let _ = janela.show();
        }
        "minimized" => {
            let _ = janela.show();
            let _ = janela.minimize();
        }
        _ => {
            let _ = janela.show();
        }
    }
}
