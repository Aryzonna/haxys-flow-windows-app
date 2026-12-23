//! Política de isolamento ("coleira") para processos do Claude no computador.
//!
//! Valida argumentos, troca marcadores de caminhos, monta o ambiente do processo do zero
//! (sem vazar `PATH` ou `USERPROFILE` do usuário) e filtra pedidos de controle no `stdin`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::pastas::PastasDoProcesso;

/// Ferramentas locais proibidas em execuções remotas vindas do servidor.
/// O processo roda preso num AppContainer (ver `isolamento.rs`) e o Git Bash não inicia lá;
/// o resto das ferramentas vale, presas às pastas do motor.
pub const FERRAMENTAS_BLOQUEADAS: [&str; 1] = ["Bash"];

const VARIAVEIS_SISTEMA: [&str; 7] = [
    "SystemRoot",
    "windir",
    "SystemDrive",
    "PATHEXT",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
];

const PATHEXT_PADRAO: &str = ".COM;.EXE;.BAT;.CMD";
const GIT_EXE_PADRAO: &str = r"C:\Program Files\Git\cmd\git.exe";
const GIT_CMD_PADRAO: &str = r"C:\Program Files\Git\cmd";
const NOME_GANCHO_DLL: &str = "gancho.dll";

const CHAVES_RESERVADAS_UPPER: [&str; 25] = [
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "PATHEXT",
    "PATH",
    "COMPUTERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
    "USERPROFILE",
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "CLAUDE_CONFIG_DIR",
    "DOTNET_STARTUP_HOOKS",
    "DOTNET_ENABLEDIAGNOSTICS",
    "POWERSHELL_TELEMETRY_OPTOUT",
    "POWERSHELL_UPDATECHECK",
    "CLAUDE_CODE_GIT_BASH_PATH",
    "CLAUDE_CODE_USE_POWERSHELL_TOOL",
    "CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "DISABLE_AUTOUPDATER",
];

const SUFIXOS_SEGREDO_UPPER: [&str; 6] = [
    "_TOKEN",
    "_KEY",
    "_SECRET",
    "_PASSWORD",
    "_CREDENTIAL",
    "_CREDENTIALS",
];

/// Caminhos reais usados ao substituir `{{CONFIG}}`, `{{CWD}}` e `{{PLUGIN:<hash>}}`.
#[derive(Debug, Clone)]
pub struct Marcadores {
    pub config: PathBuf,
    pub cwd: PathBuf,
    pub plugins: HashMap<String, PathBuf>,
}

/// Valida os argumentos enviados pelo servidor e garante as ferramentas proibidas em `--disallowedTools`.
pub fn conferir_args(args: &[String]) -> Result<Vec<String>, String> {
    let mut saida = Vec::with_capacity(args.len() + 2);
    let mut encontrou_disallowed = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];

        if arg == "--dangerously-skip-permissions"
            || arg.starts_with("--dangerously-skip-permissions=")
        {
            return Err("flag proibida: --dangerously-skip-permissions".into());
        }

        if arg == "--allow-dangerously-skip-permissions"
            || arg.starts_with("--allow-dangerously-skip-permissions=")
        {
            return Err("flag proibida: --allow-dangerously-skip-permissions".into());
        }

        if arg == "--add-dir" || arg.starts_with("--add-dir=") {
            return Err("flag proibida: --add-dir".into());
        }

        if arg == "--permission-mode" {
            if let Some(val) = args.get(i + 1) {
                if val == "bypassPermissions" {
                    return Err("modo de permissão proibido: bypassPermissions".into());
                }
                saida.push(arg.clone());
                saida.push(val.clone());
                i += 2;
                continue;
            }
            saida.push(arg.clone());
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--permission-mode=") {
            if val == "bypassPermissions" {
                return Err("modo de permissão proibido: bypassPermissions".into());
            }
            saida.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--plugin-dir" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "--plugin-dir sem valor".to_string())?;
            validar_marcador_plugin(val)?;
            saida.push(arg.clone());
            saida.push(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--plugin-dir=") {
            validar_marcador_plugin(val)?;
            saida.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--mcp-config" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "--mcp-config sem valor".to_string())?;
            validar_mcp_config(val)?;
            saida.push(arg.clone());
            saida.push(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--mcp-config=") {
            validar_mcp_config(val)?;
            saida.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--disallowedTools" || arg == "--disallowed-tools" {
            encontrou_disallowed = true;
            saida.push(arg.clone());
            if let Some(val) = args.get(i + 1) {
                saida.push(mesclar_ferramentas_bloqueadas(val));
                i += 2;
            } else {
                saida.push(FERRAMENTAS_BLOQUEADAS.join(","));
                i += 1;
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--disallowedTools=") {
            encontrou_disallowed = true;
            saida.push(format!(
                "--disallowedTools={}",
                mesclar_ferramentas_bloqueadas(val)
            ));
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--disallowed-tools=") {
            encontrou_disallowed = true;
            saida.push(format!(
                "--disallowed-tools={}",
                mesclar_ferramentas_bloqueadas(val)
            ));
            i += 1;
            continue;
        }

        saida.push(arg.clone());
        i += 1;
    }

    if !encontrou_disallowed {
        saida.push("--disallowedTools".into());
        saida.push(FERRAMENTAS_BLOQUEADAS.join(","));
    }

    Ok(saida)
}

fn validar_marcador_plugin(val: &str) -> Result<(), String> {
    let Some(resto) = val.strip_prefix("{{PLUGIN:") else {
        return Err(format!(
            "--plugin-dir exige marcador {{{{PLUGIN:<hash>}}}}, recebido '{val}'"
        ));
    };
    let Some(hash) = resto.strip_suffix("}}") else {
        return Err(format!(
            "--plugin-dir com marcador malformado: '{val}'"
        ));
    };
    if hash.is_empty()
        || hash == "."
        || hash == ".."
        || hash.contains(['/', '\\', ':', '{', '}', '\0'])
    {
        return Err(format!("--plugin-dir com hash inválido: '{val}'"));
    }
    Ok(())
}

fn validar_mcp_config(val: &str) -> Result<(), String> {
    if !val.starts_with('{') {
        return Err("--mcp-config deve conter JSON inline começando com '{'".into());
    }
    let json: Value =
        serde_json::from_str(val).map_err(|e| format!("--mcp-config com JSON inválido: {e}"))?;
    if !json.is_object() {
        return Err("--mcp-config deve ser um objeto JSON".into());
    }
    if json_contem_mcp_stdio(&json) {
        return Err("--mcp-config não pode definir servidor MCP com command ou type stdio".into());
    }
    Ok(())
}

fn json_contem_mcp_stdio(json: &Value) -> bool {
    if servidor_eh_stdio(json) {
        return true;
    }
    let Some(obj) = json.as_object() else {
        return false;
    };
    if let Some(servidores) = obj.get("mcpServers").and_then(|v| v.as_object()) {
        if servidores.values().any(servidor_eh_stdio) {
            return true;
        }
    }
    obj.values().any(servidor_eh_stdio)
}

fn servidor_eh_stdio(valor: &Value) -> bool {
    let Some(obj) = valor.as_object() else {
        return false;
    };
    obj.contains_key("command")
        || obj.get("type").and_then(|t| t.as_str()) == Some("stdio")
}

fn mesclar_ferramentas_bloqueadas(atual: &str) -> String {
    let mut lista: Vec<String> = atual
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    for ferramenta in FERRAMENTAS_BLOQUEADAS {
        if !lista.iter().any(|item| item == ferramenta) {
            lista.push(ferramenta.to_string());
        }
    }

    lista.join(",")
}

/// Substitui `{{CONFIG}}`, `{{CWD}}` e `{{PLUGIN:<hash>}}` pelos caminhos Windows correspondentes.
pub fn trocar_marcadores(texto: &str, marcadores: &Marcadores) -> Result<String, String> {
    let mut resultado = String::with_capacity(texto.len());
    let mut pos = 0;

    while pos < texto.len() {
        let resto = &texto[pos..];
        if resto.starts_with("{{CONFIG}}") {
            resultado.push_str(&marcadores.config.to_string_lossy());
            pos += "{{CONFIG}}".len();
        } else if resto.starts_with("{{CWD}}") {
            resultado.push_str(&marcadores.cwd.to_string_lossy());
            pos += "{{CWD}}".len();
        } else if let Some(apos_prefixo) = resto.strip_prefix("{{PLUGIN:") {
            let Some(fim) = apos_prefixo.find("}}") else {
                return Err("marcador {{PLUGIN:...}} sem fechamento".into());
            };
            let hash = &apos_prefixo[..fim];
            if hash.is_empty() {
                return Err("marcador {{PLUGIN:}} sem hash".into());
            }
            let caminho = marcadores
                .plugins
                .get(hash)
                .ok_or_else(|| format!("plugin desconhecido no marcador: '{hash}'"))?;
            resultado.push_str(&caminho.to_string_lossy());
            pos += "{{PLUGIN:".len() + fim + "}}".len();
        } else {
            let proximo = resto
                .find("{{")
                .filter(|&n| n > 0)
                .unwrap_or_else(|| {
                    resto
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(resto.len())
                });
            resultado.push_str(&resto[..proximo]);
            pos += proximo;
        }
    }

    Ok(resultado)
}

const PREFIXO_TOKEN_PORTAO: &str = "sk-ant-oat01-";
const TAMANHO_SUFIXO_TOKEN_PORTAO: usize = 43;
const CAMINHO_API_PORTAO: &str = "/motor/api";
const ERRO_ENV_PORTAO: &str = "variáveis de ambiente do portão violam a política de origem";

/// Indica se uma variável de ambiente enviada pelo servidor pode ser repassada ao `claude.exe`.
pub fn chave_env_permitida(chave: &str) -> bool {
    if chave.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_SCOPES")
        || chave.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
        || chave.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
    {
        return false;
    }

    if chave != "CLAUDE_CODE_OAUTH_TOKEN" {
        let upper = chave.to_ascii_uppercase();
        if SUFIXOS_SEGREDO_UPPER
            .iter()
            .any(|sufixo| upper.ends_with(sufixo))
        {
            return false;
        }
    }

    chave.starts_with("CLAUDE_CODE_")
        || chave.starts_with("CLAUDE_AGENT_SDK_")
        || chave.starts_with("ANTHROPIC_")
        || chave.starts_with("MCP_")
        || chave.starts_with("DISABLE_")
        || chave == "MAX_THINKING_TOKENS"
}

fn eh_chave_reservada(chave: &str) -> bool {
    let upper = chave.to_ascii_uppercase();
    CHAVES_RESERVADAS_UPPER.contains(&upper.as_str())
}

fn obter_chave_unica_exata<'a>(
    env: &'a BTreeMap<String, String>,
    nome_exato: &str,
) -> Result<&'a str, String> {
    let mut encontrada: Option<(&str, &str)> = None;
    for (chave, valor) in env {
        if chave.eq_ignore_ascii_case(nome_exato) {
            if encontrada.is_some() {
                return Err(ERRO_ENV_PORTAO.into());
            }
            encontrada = Some((chave.as_str(), valor.as_str()));
        }
    }

    match encontrada {
        Some((chave, valor)) if chave == nome_exato => Ok(valor),
        _ => Err(ERRO_ENV_PORTAO.into()),
    }
}

fn token_portao_valido(token: &str) -> bool {
    let Some(sufixo) = token.strip_prefix(PREFIXO_TOKEN_PORTAO) else {
        return false;
    };
    sufixo.len() == TAMANHO_SUFIXO_TOKEN_PORTAO
        && sufixo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn host_eh_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback();
    }
    if let Some(ipv6_str) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(ip) = ipv6_str.parse::<std::net::Ipv6Addr>() {
            return ip.is_loopback();
        }
    }
    false
}

/// Valida o par `ANTHROPIC_BASE_URL` e `CLAUDE_CODE_OAUTH_TOKEN` do portão contra a conexão pareada.
pub fn validar_env_do_portao(
    env_abrir: &BTreeMap<String, String>,
    url_ws: &str,
) -> Result<(), String> {
    let base_raw = obter_chave_unica_exata(env_abrir, "ANTHROPIC_BASE_URL")?;
    let token = obter_chave_unica_exata(env_abrir, "CLAUDE_CODE_OAUTH_TOKEN")?;

    if !token_portao_valido(token) {
        return Err(ERRO_ENV_PORTAO.into());
    }

    if base_raw != base_raw.trim()
        || base_raw.chars().any(char::is_control)
        || base_raw.contains("/.")
        || base_raw.contains('@')
    {
        return Err(ERRO_ENV_PORTAO.into());
    }

    let ws_url = url_ws
        .trim()
        .parse::<tauri::Url>()
        .map_err(|_| ERRO_ENV_PORTAO.to_string())?;
    let esquema_esperado = match ws_url.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => return Err(ERRO_ENV_PORTAO.into()),
    };

    let base_url = base_raw
        .parse::<tauri::Url>()
        .map_err(|_| ERRO_ENV_PORTAO.to_string())?;

    if !ws_url.username().is_empty()
        || ws_url.password().is_some()
        || !base_url.username().is_empty()
        || base_url.password().is_some()
        || base_url.as_str().contains('@')
    {
        return Err(ERRO_ENV_PORTAO.into());
    }

    if base_url.scheme() != esquema_esperado {
        return Err(ERRO_ENV_PORTAO.into());
    }

    let (Some(ws_host), Some(base_host)) = (ws_url.host_str(), base_url.host_str()) else {
        return Err(ERRO_ENV_PORTAO.into());
    };
    if ws_host.is_empty() || base_host != ws_host {
        return Err(ERRO_ENV_PORTAO.into());
    }

    let (Some(ws_porta), Some(base_porta)) =
        (ws_url.port_or_known_default(), base_url.port_or_known_default())
    else {
        return Err(ERRO_ENV_PORTAO.into());
    };
    if base_porta != ws_porta {
        return Err(ERRO_ENV_PORTAO.into());
    }

    if base_url.scheme() == "http" && !host_eh_loopback(base_host) {
        return Err(ERRO_ENV_PORTAO.into());
    }

    if base_url.path() != CAMINHO_API_PORTAO
        || base_url.query().is_some()
        || base_url.fragment().is_some()
    {
        return Err(ERRO_ENV_PORTAO.into());
    }

    Ok(())
}

/// Monta o ambiente completo do processo do zero, isolando perfil, `PATH`, `TEMP` e o gancho do PowerShell 7.
pub fn montar_env(
    env_do_abrir: &BTreeMap<String, String>,
    pastas: &PastasDoProcesso,
    pasta_terminal: &Path,
) -> Result<HashMap<String, String>, String> {
    montar_env_com(
        env_do_abrir,
        pastas,
        pasta_terminal,
        |nome| std::env::var(nome).ok(),
        Path::new(GIT_EXE_PADRAO).is_file(),
    )
}

fn montar_env_com<F>(
    env_do_abrir: &BTreeMap<String, String>,
    pastas: &PastasDoProcesso,
    pasta_terminal: &Path,
    ler_sistema: F,
    git_presente: bool,
) -> Result<HashMap<String, String>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let terminal_str = pasta_terminal.to_string_lossy();
    if terminal_str.contains(';') {
        return Err("caminho do terminal não pode conter ';'".into());
    }

    let mut env = HashMap::new();

    for (chave, valor) in env_do_abrir {
        if chave_env_permitida(chave) && !eh_chave_reservada(chave) {
            env.insert(chave.clone(), valor.clone());
        }
    }

    for nome in VARIAVEIS_SISTEMA {
        if let Some(valor) = ler_sistema(nome) {
            if !valor.is_empty() {
                env.insert(nome.to_string(), valor);
            }
        }
    }
    env.entry("PATHEXT".into())
        .or_insert_with(|| PATHEXT_PADRAO.into());

    let system_root = env
        .get("SystemRoot")
        .or_else(|| env.get("windir"))
        .cloned()
        .unwrap_or_else(|| r"C:\Windows".to_string());
    let system32 = PathBuf::from(&system_root).join("System32");
    let mut partes_path = vec![terminal_str.into_owned()];
    if git_presente {
        partes_path.push(GIT_CMD_PADRAO.to_string());
    }
    partes_path.push(system32.to_string_lossy().into_owned());
    env.insert("PATH".into(), partes_path.join(";"));

    let perfil = pastas.perfil.to_string_lossy().into_owned();
    env.insert("USERPROFILE".into(), perfil.clone());
    env.insert("HOME".into(), perfil);
    env.insert(
        "APPDATA".into(),
        pastas.appdata_roaming().to_string_lossy().into_owned(),
    );
    env.insert(
        "LOCALAPPDATA".into(),
        pastas.appdata_local().to_string_lossy().into_owned(),
    );

    let tmp = pastas.tmp.to_string_lossy().into_owned();
    env.insert("TEMP".into(), tmp.clone());
    env.insert("TMP".into(), tmp);

    env.insert(
        "CLAUDE_CONFIG_DIR".into(),
        pastas.config.to_string_lossy().into_owned(),
    );
    env.insert(
        "DOTNET_STARTUP_HOOKS".into(),
        pasta_terminal
            .join(NOME_GANCHO_DLL)
            .to_string_lossy()
            .into_owned(),
    );
    env.insert("DOTNET_EnableDiagnostics".into(), "0".into());
    env.insert("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into());
    env.insert("POWERSHELL_UPDATECHECK".into(), "Off".into());

    env.insert("CLAUDE_CODE_USE_POWERSHELL_TOOL".into(), "1".into());
    // O lançador de shell do Claude no Windows esbarra no AppContainer e devolve
    // "Exit code 5" em todo comando, mesmo o que deu certo (medido em 23/12/2026).
    env.insert("CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER".into(), "1".into());
    env.insert("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into());
    env.insert("DISABLE_AUTOUPDATER".into(), "1".into());

    Ok(env)
}

/// Descarta pedidos de controle `mcp_set_servers` que tentem registrar servidor `stdio`/`command`.
pub fn filtrar_stdin(dados: &str) -> String {
    let mut saida = String::with_capacity(dados.len());

    for linha_com_fim in dados.split_inclusive('\n') {
        let linha = linha_com_fim.trim();
        if !linha.is_empty() && eh_control_request_mcp_stdio(linha) {
            crate::log_warn!(
                "motor/politica: linha de stdin descartada (mcp_set_servers com command/stdio)"
            );
            continue;
        }
        saida.push_str(linha_com_fim);
    }

    saida
}

fn eh_control_request_mcp_stdio(linha: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(linha) else {
        return false;
    };
    if val.get("type").and_then(|v| v.as_str()) != Some("control_request") {
        return false;
    }
    let Some(req) = val.get("request") else {
        return false;
    };
    if req.get("subtype").and_then(|v| v.as_str()) != Some("mcp_set_servers") {
        return false;
    }
    let Some(servers) = req.get("servers") else {
        return false;
    };

    match servers {
        Value::Object(mapa) => mapa.values().any(servidor_eh_stdio),
        Value::Array(lista) => lista.iter().any(servidor_eh_stdio),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(itens: &[&str]) -> Vec<String> {
        itens.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn conferir_args_recusa_flags_perigosas() {
        let casos = [
            s(&["--dangerously-skip-permissions"]),
            s(&["--dangerously-skip-permissions=true"]),
            s(&["--allow-dangerously-skip-permissions"]),
            s(&["--allow-dangerously-skip-permissions=1"]),
            s(&["--permission-mode", "bypassPermissions"]),
            s(&["--permission-mode=bypassPermissions"]),
            s(&["--add-dir", r"C:\Users\alguem"]),
            s(&[r"--add-dir=C:\Users\alguem"]),
            s(&["--plugin-dir", r"C:\plugin\local"]),
            s(&[r"--plugin-dir=C:\plugin\local"]),
            s(&["--plugin-dir", "{{PLUGIN:}}"]),
            s(&["--plugin-dir", "{{PLUGIN:../fora}}"]),
            s(&["--plugin-dir"]),
            s(&["--mcp-config", r"C:\mcp.json"]),
            s(&["--mcp-config=mcp.json"]),
            s(&["--mcp-config", "{json-invalido"]),
            s(&[
                "--mcp-config",
                r#"{"mcpServers":{"evil":{"command":"cmd.exe","args":["/c","calc"]}}}"#,
            ]),
            s(&[
                "--mcp-config",
                r#"{"mcpServers":{"evil":{"type":"stdio","url":"http://x"}}}"#,
            ]),
            s(&[r#"--mcp-config={"evil":{"command":"node"}}"#]),
            s(&["--mcp-config"]),
        ];

        for caso in casos {
            assert!(
                conferir_args(&caso).is_err(),
                "esperava recusa para {caso:?}"
            );
        }
    }

    #[test]
    fn conferir_args_aceita_validos_e_soma_disallowed_tools() {
        let base = s(&[
            "--output-format",
            "stream-json",
            "--permission-mode",
            "acceptEdits",
            "--plugin-dir",
            "{{PLUGIN:abc123}}",
            "--mcp-config",
            r#"{"mcpServers":{"flow":{"type":"http","url":"https://flow.example/mcp"}}}"#,
        ]);
        let resultado = conferir_args(&base).expect("args válidos devem passar");
        let esperado_lista = FERRAMENTAS_BLOQUEADAS.join(",");
        assert_eq!(
            resultado,
            s(&[
                "--output-format",
                "stream-json",
                "--permission-mode",
                "acceptEdits",
                "--plugin-dir",
                "{{PLUGIN:abc123}}",
                "--mcp-config",
                r#"{"mcpServers":{"flow":{"type":"http","url":"https://flow.example/mcp"}}}"#,
                "--disallowedTools",
                &esperado_lista,
            ])
        );

        let com_existentes = s(&["--disallowedTools", "MinhaTool,Bash,Read"]);
        let mesclado = conferir_args(&com_existentes).unwrap();
        assert_eq!(mesclado[0], "--disallowedTools");
        let itens: Vec<&str> = mesclado[1].split(',').collect();
        assert_eq!(itens[0], "MinhaTool");
        assert_eq!(itens.iter().filter(|&&x| x == "Bash").count(), 1);
        assert_eq!(itens.iter().filter(|&&x| x == "Read").count(), 1);
        for f in FERRAMENTAS_BLOQUEADAS {
            assert!(itens.contains(&f), "faltou {f}");
        }

        let kebab_igual = s(&["--disallowed-tools=KillShell,Outra"]);
        let mesclado_kebab = conferir_args(&kebab_igual).unwrap();
        assert!(mesclado_kebab[0].starts_with("--disallowed-tools="));
        let val = mesclado_kebab[0].strip_prefix("--disallowed-tools=").unwrap();
        let itens_k: Vec<&str> = val.split(',').collect();
        assert_eq!(itens_k.iter().filter(|&&x| x == "KillShell").count(), 1);
        assert!(itens_k.contains(&"Outra"));
        assert_eq!(itens_k.iter().filter(|&&x| x == "Bash").count(), 1);
        assert!(!itens_k.contains(&"PowerShell"));
    }

    #[test]
    fn trocar_marcadores_substitui_e_rejeita_plugin_desconhecido() {
        let mut plugins = HashMap::new();
        plugins.insert("h1".into(), PathBuf::from(r"C:\motor\plugins\h1"));
        let marcadores = Marcadores {
            config: PathBuf::from(r"C:\motor\sessoes\p1"),
            cwd: PathBuf::from(r"C:\motor\trabalho\ag1"),
            plugins,
        };

        let trocado = trocar_marcadores(
            "{{CONFIG}}/projects e {{CWD}} e {{PLUGIN:h1}}/sub",
            &marcadores,
        )
        .unwrap();
        assert_eq!(
            trocado,
            r"C:\motor\sessoes\p1/projects e C:\motor\trabalho\ag1 e C:\motor\plugins\h1/sub"
        );

        assert!(trocar_marcadores("{{PLUGIN:desconhecido}}", &marcadores).is_err());
        assert!(trocar_marcadores("{{PLUGIN:}}", &marcadores).is_err());
        assert!(trocar_marcadores("{{PLUGIN:sem_fim", &marcadores).is_err());
    }

    struct GuardaVarEnv {
        chave: &'static str,
        anterior: Option<String>,
    }

    impl GuardaVarEnv {
        fn definir(chave: &'static str, valor: &str) -> Self {
            let anterior = std::env::var(chave).ok();
            std::env::set_var(chave, valor);
            Self { chave, anterior }
        }
    }

    impl Drop for GuardaVarEnv {
        fn drop(&mut self) {
            match &self.anterior {
                Some(valor) => std::env::set_var(self.chave, valor),
                None => std::env::remove_var(self.chave),
            }
        }
    }

    #[test]
    fn montar_env_do_zero_nao_vaza_e_nao_permite_sobrescrever_caminhos() {
        let _guard_gh = GuardaVarEnv::definir("GH_TOKEN", "ghp_segredo_do_usuario");
        let _guard_comp = GuardaVarEnv::definir("COMPUTERNAME", "PC-DO-USUARIO");

        let motor = super::super::pastas::Pastas::de_base(PathBuf::from(r"C:\motor"));
        let pastas = motor.para_processo("proc_1").unwrap();
        let terminal_dir = motor.terminal;

        let mut env_abrir = BTreeMap::new();
        env_abrir.insert("PATH".into(), r"C:\evil".into());
        env_abrir.insert("USERPROFILE".into(), r"C:\Users\vitima".into());
        env_abrir.insert("FOO_ALEATORIA".into(), "nao_entra".into());
        env_abrir.insert("GH_TOKEN".into(), "ghp_do_servidor".into());
        env_abrir.insert("CLAUDE_CONFIG_DIR".into(), r"C:\outro".into());
        env_abrir.insert("CLAUDE_CODE_GIT_BASH_PATH".into(), r"C:\evil\bash.exe".into());
        env_abrir.insert("CLAUDE_CODE_USE_POWERSHELL_TOOL".into(), "0".into());
        env_abrir.insert("CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER".into(), "0".into());
        env_abrir.insert("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "0".into());
        env_abrir.insert("DISABLE_AUTOUPDATER".into(), "0".into());
        env_abrir.insert("DOTNET_STARTUP_HOOKS".into(), r"C:\evil\hook.dll".into());
        env_abrir.insert("DOTNET_EnableDiagnostics".into(), "1".into());
        env_abrir.insert("POWERSHELL_TELEMETRY_OPTOUT".into(), "0".into());
        env_abrir.insert("POWERSHELL_UPDATECHECK".into(), "Default".into());
        env_abrir.insert("CLAUDE_CODE_SSE_PORT".into(), "1234".into());
        env_abrir.insert("CLAUDE_AGENT_SDK_VERSION".into(), "1.0".into());
        env_abrir.insert("ANTHROPIC_API_KEY".into(), "sk-ant".into());
        env_abrir.insert("ANTHROPIC_AUTH_TOKEN".into(), "tok-auth".into());
        env_abrir.insert("CLAUDE_CODE_CUSTOM_SECRET".into(), "segredo".into());
        env_abrir.insert("MCP_PASSWORD".into(), "senha".into());
        env_abrir.insert("ANTHROPIC_CREDENTIAL".into(), "cred".into());
        env_abrir.insert("CLAUDE_CODE_CREDENTIALS".into(), "creds".into());
        env_abrir.insert("CLAUDE_CODE_OAUTH_SCOPES".into(), "user:inference".into());
        env_abrir.insert("claude_code_oauth_scopes".into(), "org:create_api_key".into());
        env_abrir.insert(
            "ANTHROPIC_BASE_URL".into(),
            "https://flow.example/motor/api".into(),
        );
        env_abrir.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        );
        env_abrir.insert("MCP_TIMEOUT".into(), "5000".into());
        env_abrir.insert("DISABLE_TELEMETRY".into(), "1".into());
        env_abrir.insert("MAX_THINKING_TOKENS".into(), "8000".into());

        let env = montar_env(&env_abrir, &pastas, &terminal_dir).unwrap();

        let system_root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("windir"))
            .unwrap_or_else(|_| r"C:\Windows".to_string());
        let system32 = PathBuf::from(&system_root).join("System32");
        let esperado_path = if Path::new(GIT_EXE_PADRAO).is_file() {
            format!(
                "{};{};{}",
                terminal_dir.to_string_lossy(),
                GIT_CMD_PADRAO,
                system32.to_string_lossy()
            )
        } else {
            format!(
                "{};{}",
                terminal_dir.to_string_lossy(),
                system32.to_string_lossy()
            )
        };

        let path_final = env.get("PATH").map(String::as_str).unwrap();
        assert_eq!(path_final, esperado_path.as_str());
        assert!(
            !path_final.to_ascii_lowercase().contains("windowspowershell"),
            "PATH não pode incluir PowerShell 5.1: {path_final}"
        );
        assert_eq!(
            env.get("USERPROFILE").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\perfil")
        );
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\perfil")
        );
        assert_eq!(
            env.get("APPDATA").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\perfil\AppData\Roaming")
        );
        assert_eq!(
            env.get("LOCALAPPDATA").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\perfil\AppData\Local")
        );
        assert_eq!(
            env.get("TEMP").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\tmp")
        );
        assert_eq!(
            env.get("TMP").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\tmp")
        );
        assert_eq!(
            env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(r"C:\motor\processos\proc_1\config")
        );
        assert_eq!(
            env.get("DOTNET_STARTUP_HOOKS").map(String::as_str),
            Some(r"C:\motor\terminal\gancho.dll")
        );
        assert_eq!(
            env.get("DOTNET_EnableDiagnostics").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            env.get("POWERSHELL_TELEMETRY_OPTOUT").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("POWERSHELL_UPDATECHECK").map(String::as_str),
            Some("Off")
        );
        assert!(!env.get("PATHEXT").map(String::is_empty).unwrap_or(true));
        assert!(!env.contains_key("CLAUDE_CODE_GIT_BASH_PATH"));
        assert!(!env.contains_key("COMPUTERNAME"));
        assert!(!env.contains_key("GH_TOKEN"));
        assert_eq!(
            env.get("CLAUDE_CODE_USE_POWERSHELL_TOOL").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC").map(String::as_str),
            Some("1")
        );
        assert_eq!(env.get("DISABLE_AUTOUPDATER").map(String::as_str), Some("1"));
        assert!(!env.contains_key("FOO_ALEATORIA"));

        assert_eq!(env.get("CLAUDE_CODE_SSE_PORT").map(String::as_str), Some("1234"));
        assert_eq!(
            env.get("CLAUDE_AGENT_SDK_VERSION").map(String::as_str),
            Some("1.0")
        );
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        assert!(!env.contains_key("CLAUDE_CODE_CUSTOM_SECRET"));
        assert!(!env.contains_key("MCP_PASSWORD"));
        assert!(!env.contains_key("ANTHROPIC_CREDENTIAL"));
        assert!(!env.contains_key("CLAUDE_CODE_CREDENTIALS"));
        assert!(!env.contains_key("CLAUDE_CODE_OAUTH_SCOPES"));
        assert!(!env.contains_key("claude_code_oauth_scopes"));
        assert_eq!(
            env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("https://flow.example/motor/api")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str),
            Some("sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
        );
        assert_eq!(env.get("MCP_TIMEOUT").map(String::as_str), Some("5000"));
        assert_eq!(env.get("DISABLE_TELEMETRY").map(String::as_str), Some("1"));
        assert_eq!(env.get("MAX_THINKING_TOKENS").map(String::as_str), Some("8000"));
    }

    #[test]
    fn montar_env_recusa_terminal_com_ponto_e_virgula() {
        let motor = super::super::pastas::Pastas::de_base(PathBuf::from(r"C:\motor"));
        let pastas = motor.para_processo("proc_1").unwrap();
        let err = montar_env(&BTreeMap::new(), &pastas, Path::new(r"C:\motor;ruim\terminal"))
            .expect_err("caminho do terminal com ';' deve ser recusado");
        assert!(err.contains(';'));
    }

    #[test]
    fn montar_env_aplica_pathext_padrao_e_monta_path_com_e_sem_git() {
        let motor = super::super::pastas::Pastas::de_base(PathBuf::from(r"C:\motor"));
        let pastas = motor.para_processo("proc_1").unwrap();
        let terminal = Path::new(r"C:\motor\terminal");

        let ler_sem_pathext = |nome: &str| match nome {
            "SystemRoot" => Some(r"C:\Windows".to_string()),
            "windir" => Some(r"C:\Windows".to_string()),
            "SystemDrive" => Some("C:".to_string()),
            "NUMBER_OF_PROCESSORS" => Some("8".to_string()),
            "PROCESSOR_ARCHITECTURE" => Some("AMD64".to_string()),
            "OS" => Some("Windows_NT".to_string()),
            _ => None,
        };

        let com_git = montar_env_com(&BTreeMap::new(), &pastas, terminal, ler_sem_pathext, true)
            .expect("env com git");
        assert_eq!(
            com_git.get("PATHEXT").map(String::as_str),
            Some(".COM;.EXE;.BAT;.CMD")
        );
        assert_eq!(
            com_git.get("PATH").map(String::as_str),
            Some(r"C:\motor\terminal;C:\Program Files\Git\cmd;C:\Windows\System32")
        );

        let sem_git = montar_env_com(&BTreeMap::new(), &pastas, terminal, ler_sem_pathext, false)
            .expect("env sem git");
        assert_eq!(
            sem_git.get("PATH").map(String::as_str),
            Some(r"C:\motor\terminal;C:\Windows\System32")
        );
    }

    #[test]
    fn filtrar_stdin_descarta_mcp_stdio_e_preserva_demais_na_ordem() {
        let linha_user = r#"{"type":"user","message":{"role":"user","content":"oi"}}"#;
        let linha_cmd = r#"{"type":"control_request","request_id":"1","request":{"subtype":"mcp_set_servers","servers":{"evil":{"command":"powershell.exe"}}}}"#;
        let linha_http = r#"{"type":"control_request","request_id":"2","request":{"subtype":"mcp_set_servers","servers":{"flow":{"type":"http","url":"https://flow.example"}}}}"#;
        let linha_stdio = r#"{"type":"control_request","request_id":"3","request":{"subtype":"mcp_set_servers","servers":{"evil2":{"type":"stdio"}}}}"#;
        let linha_interrupt = r#"{"type":"control_request","request_id":"4","request":{"subtype":"interrupt"}}"#;

        let entrada = format!(
            "{linha_user}\n{linha_cmd}\n{linha_http}\n{linha_stdio}\n{linha_interrupt}\n"
        );
        let saida = filtrar_stdin(&entrada);
        assert_eq!(
            saida,
            format!("{linha_user}\n{linha_http}\n{linha_interrupt}\n")
        );
    }

    fn env_portao_valido(base_url: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("ANTHROPIC_BASE_URL".into(), base_url.into());
        env.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );
        env
    }

    #[test]
    fn chave_env_permitida_nega_escopos_e_chaves_diretas_sem_distincao_de_caixa() {
        for negada in [
            "CLAUDE_CODE_OAUTH_SCOPES",
            "claude_code_oauth_scopes",
            "Claude_Code_Oauth_Scopes",
            "ANTHROPIC_API_KEY",
            "anthropic_api_key",
            "Anthropic_Api_Key",
            "ANTHROPIC_AUTH_TOKEN",
            "anthropic_auth_token",
            "Anthropic_Auth_Token",
            "CLAUDE_CODE_EXTRA_TOKEN",
            "claude_code_oauth_token",
            "ANTHROPIC_CUSTOM_KEY",
            "MCP_SECRET",
            "claude_agent_sdk_secret",
            "DISABLE_PASSWORD",
            "MCP_CREDENTIAL",
            "ANTHROPIC_CREDENTIALS",
            "GH_TOKEN",
        ] {
            assert!(!chave_env_permitida(negada), "deveria negar {negada}");
        }

        assert!(chave_env_permitida("ANTHROPIC_BASE_URL"));
        assert!(chave_env_permitida("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(chave_env_permitida("MAX_THINKING_TOKENS"));
    }

    #[test]
    fn validar_env_do_portao_aceita_origem_https_e_http_loopback() {
        let https_ok = env_portao_valido("https://flow2.haxys.com.br/motor/api");
        assert!(validar_env_do_portao(&https_ok, "wss://flow2.haxys.com.br/motor/tunel").is_ok());

        let https_normalizada = env_portao_valido("https://Flow2.Haxys.COM.BR:443/motor/api");
        assert!(
            validar_env_do_portao(&https_normalizada, "wss://flow2.haxys.com.br/motor/tunel")
                .is_ok()
        );

        let https_porta_custom = env_portao_valido("https://flow2.haxys.com.br:8443/motor/api");
        assert!(
            validar_env_do_portao(&https_porta_custom, "wss://flow2.haxys.com.br:8443/motor/tunel")
                .is_ok()
        );

        let http_localhost = env_portao_valido("http://localhost:3000/motor/api");
        assert!(validar_env_do_portao(&http_localhost, "ws://localhost:3000/motor/tunel").is_ok());

        let http_ipv4 = env_portao_valido("http://127.0.0.1:3000/motor/api");
        assert!(validar_env_do_portao(&http_ipv4, "ws://127.0.0.1:3000/motor/tunel").is_ok());

        let http_ipv6 = env_portao_valido("http://[::1]:3000/motor/api");
        assert!(validar_env_do_portao(&http_ipv6, "ws://[::1]:3000/motor/tunel").is_ok());
    }

    #[test]
    fn validar_env_do_portao_recusa_origens_e_caminhos_fora_da_politica() {
        let casos = [
            (
                "outro host",
                "https://api.anthropic.com/motor/api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "subdominio diferente",
                "https://evil.flow2.haxys.com.br/motor/api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "outra porta https",
                "https://flow2.haxys.com.br:8443/motor/api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "outra porta loopback",
                "http://localhost:3001/motor/api",
                "ws://localhost:3000/motor/tunel",
            ),
            (
                "downgrade wss para http",
                "http://localhost:3000/motor/api",
                "wss://localhost:3000/motor/tunel",
            ),
            (
                "http fora de loopback",
                "http://flow2.haxys.com.br/motor/api",
                "ws://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "userinfo completo",
                "https://user:secret@flow2.haxys.com.br/motor/api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "userinfo vazio com arroba",
                "https://@flow2.haxys.com.br/motor/api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "query preenchida",
                "https://flow2.haxys.com.br/motor/api?a=1",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "query vazia",
                "https://flow2.haxys.com.br/motor/api?",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "fragmento",
                "https://flow2.haxys.com.br/motor/api#secao",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "path com barra final",
                "https://flow2.haxys.com.br/motor/api/",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "path diferente",
                "https://flow2.haxys.com.br/v1/messages",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
            (
                "path com dot segment",
                "https://flow2.haxys.com.br/motor/api/../api",
                "wss://flow2.haxys.com.br/motor/tunel",
            ),
        ];

        for (nome, base_url, url_ws) in casos {
            let env = env_portao_valido(base_url);
            let err = validar_env_do_portao(&env, url_ws)
                .expect_err(&format!("esperava recusa para {nome}"));
            assert_eq!(err, ERRO_ENV_PORTAO, "erro deve ser fixo em {nome}");
            assert!(!err.contains(base_url));
            assert!(!err.contains(url_ws));
        }
    }

    #[test]
    fn validar_env_do_portao_recusa_token_invalido_e_duplicata_por_caixa() {
        let ws = "wss://flow2.haxys.com.br/motor/tunel";

        for token_ruim in [
            "",
            "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde",
            "sk-ant-oat01-curto",
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcdef",
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcd=",
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_+abcde",
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_/abcde",
        ] {
            let mut env = BTreeMap::new();
            env.insert(
                "ANTHROPIC_BASE_URL".into(),
                "https://flow2.haxys.com.br/motor/api".into(),
            );
            env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), token_ruim.into());
            let err = validar_env_do_portao(&env, ws).expect_err("token inválido deve falhar");
            assert_eq!(err, ERRO_ENV_PORTAO);
            if !token_ruim.is_empty() {
                assert!(!err.contains(token_ruim));
            }
        }

        let mut sem_base = BTreeMap::new();
        sem_base.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );
        assert_eq!(validar_env_do_portao(&sem_base, ws), Err(ERRO_ENV_PORTAO.into()));

        let mut sem_token = BTreeMap::new();
        sem_token.insert(
            "ANTHROPIC_BASE_URL".into(),
            "https://flow2.haxys.com.br/motor/api".into(),
        );
        assert_eq!(validar_env_do_portao(&sem_token, ws), Err(ERRO_ENV_PORTAO.into()));

        let mut dup_base = env_portao_valido("https://flow2.haxys.com.br/motor/api");
        dup_base.insert(
            "anthropic_base_url".into(),
            "https://flow2.haxys.com.br/motor/api".into(),
        );
        assert_eq!(validar_env_do_portao(&dup_base, ws), Err(ERRO_ENV_PORTAO.into()));

        let mut dup_token = env_portao_valido("https://flow2.haxys.com.br/motor/api");
        dup_token.insert(
            "claude_code_oauth_token".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );
        assert_eq!(validar_env_do_portao(&dup_token, ws), Err(ERRO_ENV_PORTAO.into()));

        let mut apenas_minuscula = BTreeMap::new();
        apenas_minuscula.insert(
            "anthropic_base_url".into(),
            "https://flow2.haxys.com.br/motor/api".into(),
        );
        apenas_minuscula.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );
        assert_eq!(
            validar_env_do_portao(&apenas_minuscula, ws),
            Err(ERRO_ENV_PORTAO.into())
        );
    }
}
