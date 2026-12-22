/// DECLARAR OS COMANDOS AQUI É O QUE TORNA A CERCA POSSÍVEL.
///
/// Sem `app_manifest`, comandos próprios não têm permissão nenhuma associada — e aí a única
/// regra que sobra é a do runtime: origem remota NUNCA alcança comando próprio
/// (`crates/tauri/src/webview/mod.rs`: "This ensures remote content can never reach custom
/// commands unless an explicit `remote` capability has been configured for them"). Ou seja,
/// sem isto o Flow, que é servido de flow2.haxys.com.br, não conseguiria falar com o app —
/// a seção "Este dispositivo" simplesmente não apareceria.
///
/// Declarando, o tauri-build gera um par `allow-<comando>` / `deny-<comando>` (com `_` virando
/// `-`) para cada nome, e as capabilities passam a poder citá-los.
///
/// EFEITO COLATERAL A NÃO ESQUECER: a partir do momento em que o app tem manifesto, TODO
/// comando exige permissão explícita, inclusive vindo da nossa própria barra de título. É por
/// isso que `capabilities/default.json` também lista os comandos que ela usa.
fn main() {
    // SEM ISTO, `npm run dist` GERA DUAS EDIÇÕES IDÊNTICAS — em silêncio.
    //
    // `edicao.rs` lê `HAXYS_EDICAO` com `option_env!`, que é resolvido na COMPILAÇÃO. O cargo
    // não sabe disso: para ele nada mudou entre um build e o outro, então ele reaproveita o
    // binário do primeiro. O resultado seria a edição interna saindo sem Hub e sem Core, e o
    // instalador parecendo correto.
    println!("cargo:rerun-if-env-changed=HAXYS_EDICAO");

    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            // Janela e abas — usados pela barra de título (webview local `chrome`).
            "janela_minimizar",
            "janela_fechar",
            "janela_alternar_maximizada",
            "aba_trocar",
            "aba_ativa",
            "aba_fechar",
            "widget_alternar",
            "app_estado_inicial",
            // Teclado das abas — abertos também para as abas de terceiro (ver
            // capabilities/abas-teclado.json).
            "zoom_ajustar",
            "aba_recarregar",
            "aba_tecla",
            "aba_devtools",
            // A ponte do Flow (`window.haxys.app`) — só a origem do Flow alcança.
            "aba_abrir",
            "app_jarvis_escondido",
            "app_copiloto_atalhos",
            // Só a janela escondida do Jarvis (capabilities/jarvis-console.json).
            "jarvis_console",
            "abrir_externo",
            "app_versao",
            "app_abas",
            "app_ajustes_ler",
            "app_ajustes_gravar",
            "app_atualizacao_procurar",
            "app_atualizacao_instalar",
            "app_manutencao_limpar_cache",
            "app_manutencao_sair_das_contas",
            "app_manutencao_abrir_pasta",
            "app_manutencao_abrir_log",
            "app_manutencao_limpar_log",
            "app_reiniciar",
            "motor_estado",
            "motor_parear",
            "motor_desparear",
        ])),
    )
    .expect("falhou ao rodar o tauri-build");
}
