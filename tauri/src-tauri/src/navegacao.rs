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
///
/// DIFERENÇA QUE OBRIGA A LISTA A SER MAIS COMPLETA QUE A DO ELECTRON: lá o `will-navigate` não
/// dispara em redirecionamento do servidor, então um site que redireciona para um domínio fora
/// da lista carrega na aba mesmo assim. Aqui o aviso de navegação vem também no redirecionamento,
/// e o domínio que faltar joga a aba para o navegador do sistema. Medido em 01/12/2026: o
/// `labs.google/fx/.../flow` redireciona para `flow.google.com`, e a aba do Google Flow abria no
/// Chrome logo no arranque.
pub fn permitida(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };

    host == "flow2.haxys.com.br"
        || host.ends_with(".haxys.com.br")
        || eh_conta_google_regional(host)
        || matches!(
            host,
            "gemini.google.com"
                | "labs.google"
                | "flow.google.com"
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

/// `accounts.google.com.br`, `accounts.google.co.uk`, `accounts.google.de`… Depois da senha, a
/// Google passa por essas cópias regionais (`/accounts/SetSID`) para gravar o cookie de sessão
/// no domínio do país. O sufixo é conferido (um ou dois rótulos curtos) para que
/// `accounts.google.qualquer-coisa.com` não passe.
fn eh_conta_google_regional(host: &str) -> bool {
    let Some(sufixo) = host.strip_prefix("accounts.google.") else { return false };
    let rotulos: Vec<&str> = sufixo.split('.').collect();
    rotulos.len() <= 2
        && rotulos
            .iter()
            .all(|r| (2..=3).contains(&r.len()) && r.chars().all(|c| c.is_ascii_lowercase()))
}

/// Ainda é um passo do login (o popup continua aberto)? O popup só pode fechar no DESTINO final:
/// fechar num passo intermediário — o `SetSID` regional, medido em 01/12/2026 — interrompe a
/// gravação do cookie, e o site de destino manda para o login de novo.
pub fn eh_passo_de_login(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    let caminho = url.path();
    eh_conta_google_regional(host)
        || matches!(
            host,
            "accounts.google.com"
                | "accounts.youtube.com"
                | "ssl.gstatic.com"
                | "apis.google.com"
                | "myaccount.google.com"
        )
        // Alguns serviços gravam o cookie no próprio domínio antes de liberar a página.
        || caminho.starts_with("/accounts/SetSID")
        || caminho.starts_with("/accounts/SetOSID")
}

#[cfg(test)]
mod testes {
    use super::*;

    fn u(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn conta_google_regional() {
        assert!(eh_conta_google_regional("accounts.google.com.br"));
        assert!(eh_conta_google_regional("accounts.google.co.uk"));
        assert!(eh_conta_google_regional("accounts.google.de"));
        assert!(!eh_conta_google_regional("accounts.google.evil.example.com"));
        assert!(!eh_conta_google_regional("accounts.google.example.com"));
        assert!(!eh_conta_google_regional("accounts.googlex.com"));
    }

    #[test]
    fn popup_so_fecha_no_destino() {
        assert!(eh_passo_de_login(&u("https://accounts.google.com.br/accounts/SetSID?x=1")));
        assert!(eh_passo_de_login(&u("https://flow.google.com/accounts/SetOSID?authuser=1")));
        assert!(eh_passo_de_login(&u("https://accounts.youtube.com/accounts/SetSID")));
        assert!(!eh_passo_de_login(&u("https://flow.google.com/?pli=1")));
        assert!(!eh_passo_de_login(&u("https://gemini.google.com/app")));
    }
}

/// A tela de "voltando já" que substitui o "Bad Gateway" do proxy durante um deploy. Ver
/// `fora-do-ar.js`.
pub fn script_fora_do_ar() -> String {
    let logo = base64(include_bytes!("../icons/128x128.png"));
    include_str!("fora-do-ar.js").replace("__LOGO__", &format!("data:image/png;base64,{logo}"))
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

#[cfg(test)]
mod testes_base64 {
    #[test]
    fn base64_confere() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}

/// O script da ponte, com os placeholders resolvidos. Ver `ponte.js` para o porquê de cada
/// pedaço.
pub fn script_da_ponte() -> String {
    include_str!("ponte.js")
        .replace("__CHROME_VERSION__", &versao_do_chromium())
        .replace("__ORIGEM_DO_FLOW__", ORIGEM_DO_FLOW)
}
