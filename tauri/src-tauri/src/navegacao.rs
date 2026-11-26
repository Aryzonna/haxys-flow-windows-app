//! ONDE AS ABAS PODEM IR, E COM QUE CARA — porte das guardas de `main.js`.
//!
//! Três coisas moram aqui porque respondem à mesma pergunta ("esta janela está fingindo ser um
//! navegador comum, e até onde ela pode navegar?"): a lista de destinos permitidos, os user
//! agents, e o script que é injetado em toda webview.

use tauri::Url;

pub const ORIGEM_DO_FLOW: &str = "https://flow2.haxys.com.br";

/// O user agent do WebView2 desta máquina, com a marca do embarcador removida.
///
/// O WebView2 se anuncia como `Edg/<versão>` no fim da string. A tela de login da Google
/// trata Edge como navegador legítimo — diferente do Electron, que ela recusa — mas o resto
/// do produto foi escrito esperando um Chrome, então mantemos a mesma string do app Electron
/// para não estrear uma segunda variável no comportamento dos sites.
pub fn user_agent_desktop() -> String {
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{} Safari/537.36",
        versao_do_chromium()
    )
}

/// A tela de login da Google entrega a versão simplificada para telefone, que é a que passa
/// sem reclamar de navegador embarcado — o mesmo truque do `MOBILE_UA` no app Electron.
pub fn user_agent_mobile() -> String {
    format!(
        "Mozilla/5.0 (Linux; Android 14; Pixel 8 Pro) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{} Mobile Safari/537.36",
        versao_do_chromium()
    )
}

/// A versão REAL do WebView2 instalado. Vale a mesma regra do app Electron, que monta o UA a
/// partir de `process.versions.chrome`: inventar um número fixo é como o disfarce é descoberto
/// — a versão anunciada não bate com o comportamento do motor.
pub fn versao_do_chromium() -> String {
    tauri::webview_version().unwrap_or_else(|_| "151.0.0.0".to_string())
}

/// Espelha `isAllowedURL` do main.js. Fora desta lista, o link abre no navegador do sistema.
pub fn permitida(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };

    host == "flow2.haxys.com.br"
        || host.ends_with(".haxys.com.br")
        || matches!(
            host,
            "gemini.google.com"
                | "labs.google"
                | "accounts.google.com"
                | "myaccount.google.com"
                | "accounts.youtube.com"
                | "ssl.gstatic.com"
                | "apis.google.com"
                | "play.google.com"
                | "www.google.com"
                | "google.com"
                | "oauthaccountmanager.googleapis.com"
                | "content-push-notifications.googleapis.com"
                | "gds.google.com"
                | "lh3.googleusercontent.com"
                | "aisandbox-pa.googleapis.com"
                | "generativelanguage.googleapis.com"
        )
}

pub fn eh_login(url: &Url) -> bool {
    url.host_str() == Some("accounts.google.com")
}

/// O script da ponte, com os placeholders resolvidos. Ver `ponte.js` para o porquê de cada
/// pedaço.
pub fn script_da_ponte() -> String {
    include_str!("ponte.js")
        .replace("__CHROME_VERSION__", &versao_do_chromium())
        .replace("__ORIGEM_DO_FLOW__", ORIGEM_DO_FLOW)
}
