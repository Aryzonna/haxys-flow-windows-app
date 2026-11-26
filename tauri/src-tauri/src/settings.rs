//! OS AJUSTES DO APLICATIVO — porte de `desktop-app/src/main/settings.js`.
//!
//! Fonte única: a bandeja e a tela do Flow leem e gravam pelas MESMAS funções. Antes deste
//! arquivo (no lado Electron) havia dois donos para `startWithWindows` — o menu da bandeja e a
//! tela — e duas verdades sobre o mesmo interruptor viravam bug garantido: marcar na tela e
//! ver a bandeja desmarcada.
//!
//! ── OS VALORES VÊM DA TELA, LOGO NÃO SÃO CONFIÁVEIS ──
//! Todo ajuste é NORMALIZADO na entrada e na saída: enum que não conhece cai no padrão, zoom é
//! preso na faixa, e a aba do Flow é forçada de volta na lista de visíveis. Esta última não é
//! preciosismo: sem a aba do Flow não existe tela de ajustes, e o app fica sem caminho de
//! volta — só reinstalando ou editando o JSON na mão.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::edicao::{eh_interna, edicao};
use crate::store;

pub struct Aba {
    pub nome: &'static str,
    pub titulo: &'static str,
    pub url: &'static str,
    pub fixa: bool,
    pub so_interna: bool,
}

/// A ordem aqui é a ordem das abas na barra de título.
pub const CATALOGO: &[Aba] = &[
    Aba { nome: "haxys",      titulo: "Haxys Flow", url: "https://flow2.haxys.com.br/",              fixa: true,  so_interna: false },
    Aba { nome: "haxyshub",   titulo: "Haxys Hub",  url: "https://hub.haxys.com.br",                 fixa: false, so_interna: true  },
    Aba { nome: "haxyscore",  titulo: "Haxys Core", url: "https://core.haxys.com.br",                fixa: false, so_interna: true  },
    Aba { nome: "gemini",     titulo: "Gemini",     url: "https://gemini.google.com",                fixa: false, so_interna: false },
    Aba { nome: "googleflow", titulo: "Google Flow",url: "https://labs.google/fx/pt/tools/flow",     fixa: false, so_interna: false },
];

pub const ABA_FIXA: &str = "haxys";
pub const ZOOM_MINIMO: f64 = 0.5;
pub const ZOOM_MAXIMO: f64 = 2.0;

const MODOS_DE_INICIO: &[&str] = &["window", "maximized", "minimized", "tray"];
const ACOES_DE_FECHAR: &[&str] = &["tray", "quit"];
const ATALHO_PADRAO: &str = "Ctrl+Shift+G";

/// O que ESTA edição tem. Todo o resto do app deriva daqui — não há segunda lista.
pub fn abas() -> Vec<&'static Aba> {
    CATALOGO.iter().filter(|a| !a.so_interna || eh_interna()).collect()
}

pub fn nomes_das_abas() -> Vec<&'static str> {
    abas().iter().map(|a| a.nome).collect()
}

pub fn aba_por_nome(nome: &str) -> Option<&'static Aba> {
    CATALOGO.iter().find(|a| a.nome == nome)
}

// ── O formato que a tela do Flow recebe ──────────────────────────────
// Os nomes dos campos são o contrato com `src/lib/desktop/bridge.ts` (AjustesDoApp).

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ajustes {
    pub start_with_windows: bool,
    pub start_mode: String,
    pub close_action: String,
    pub hidden_tabs: Vec<String>,
    pub zoom: std::collections::BTreeMap<String, f64>,
    pub widget_shortcut: String,
    pub hardware_acceleration: bool,
    /// Derivado do catálogo desta edição; o disco guarda as DESLIGADAS, não estas.
    pub visible_tabs: Vec<String>,
    pub edicao: String,
}

// ── Normalização ─────────────────────────────────────────────────────

fn um_de(valor: Option<&str>, lista: &[&str], padrao: &str) -> String {
    match valor {
        Some(v) if lista.contains(&v) => v.to_string(),
        _ => padrao.to_string(),
    }
}

/// Valida contra o CATÁLOGO INTEIRO, não contra as abas desta edição: rodar a edição pública
/// não pode apagar o "desliguei o Hub" de quem alterna entre as duas.
///
/// A aba do Flow nunca entra — é ela que hospeda a tela de ajustes, e sem ela o app fica sem
/// caminho de volta (só editando o JSON na mão).
fn normalizar_abas_ocultas(valor: Option<&Value>) -> Vec<String> {
    let lista: Vec<String> = valor
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();

    CATALOGO
        .iter()
        .filter(|a| a.nome != ABA_FIXA && lista.iter().any(|n| n == a.nome))
        .map(|a| a.nome.to_string())
        .collect()
}

/// As visíveis DESTA edição, derivadas — é o que a tela recebe.
fn visiveis_a_partir_de_ocultas(ocultas: &[String]) -> Vec<String> {
    nomes_das_abas()
        .into_iter()
        .filter(|n| !ocultas.iter().any(|o| o == n))
        .map(String::from)
        .collect()
}

/// O QUE É GRAVADO É O QUE FOI DESLIGADO, não o que está ligado — e a inversão conserta um
/// defeito real.
///
/// Guardando a lista de LIGADAS, uma aba que não existia quando a pessoa mexeu na tela nasce
/// fora dela e fica invisível para sempre, sem erro nenhum. Acontece em dois casos que vão
/// acontecer: instalar a edição interna por cima da pública (Hub e Core não estariam na lista
/// gravada) e acrescentar uma sexta aba numa versão futura.
///
/// As desligadas de OUTRA edição são preservadas: desligar o Hub na interna não pode se perder
/// porque o app rodou uma vez na pública, onde aquela aba nem existe.
fn ocultas_a_partir_de_visiveis(visiveis: &[String]) -> Vec<String> {
    let daqui = nomes_das_abas();
    let mut saida: Vec<String> = normalizar_abas_ocultas(store::get("hiddenTabs").as_ref())
        .into_iter()
        .filter(|n| !daqui.iter().any(|d| d == n))
        .collect();

    for nome in daqui {
        if nome != ABA_FIXA && !visiveis.iter().any(|v| v == nome) {
            saida.push(nome.to_string());
        }
    }

    normalizar_abas_ocultas(Some(&json!(saida)))
}

fn normalizar_zoom(valor: Option<&Value>) -> std::collections::BTreeMap<String, f64> {
    let mut saida = std::collections::BTreeMap::new();
    let Some(obj) = valor.and_then(|v| v.as_object()) else { return saida };

    for nome in nomes_das_abas() {
        if let Some(n) = obj.get(nome).and_then(|v| v.as_f64()) {
            if n.is_finite() && n != 1.0 {
                saida.insert(nome.to_string(), n.clamp(ZOOM_MINIMO, ZOOM_MAXIMO));
            }
        }
    }
    saida
}

/// Atalho global. String vazia = desligado, que é um estado legítimo (a pessoa pode preferir a
/// combinação livre para outro programa). Só aceita o formato de acelerador do Electron —
/// mantido idêntico porque é o que a tela do Flow captura e envia, e ela não sabe (nem deve
/// saber) qual dos dois aplicativos está do outro lado.
fn atalho_valido(s: &str) -> bool {
    let partes: Vec<&str> = s.split('+').collect();
    if partes.len() < 2 || partes.len() > 4 {
        return false;
    }

    let (modificadores, tecla) = partes.split_at(partes.len() - 1);
    let tecla = tecla[0];

    let modificador_ok = |m: &str| {
        matches!(
            m,
            "Ctrl" | "Control" | "Alt" | "Shift" | "Super" | "CommandOrControl" | "CmdOrCtrl"
        )
    };
    if !modificadores.iter().all(|m| modificador_ok(m)) {
        return false;
    }

    let nomeada = matches!(
        tecla,
        "Space" | "Tab" | "Backspace" | "Insert" | "Delete" | "Home" | "End" | "PageUp"
            | "PageDown" | "Up" | "Down" | "Left" | "Right"
    );
    let alfanumerica = tecla.len() == 1 && tecla.chars().all(|c| c.is_ascii_alphanumeric());
    let funcao = tecla.starts_with('F')
        && tecla[1..].parse::<u32>().map(|n| (1..=12).contains(&n)).unwrap_or(false);

    nomeada || alfanumerica || funcao
}

fn normalizar_atalho(valor: Option<&Value>) -> String {
    let Some(s) = valor.and_then(|v| v.as_str()) else { return ATALHO_PADRAO.to_string() };
    let limpo = s.trim();
    if limpo.is_empty() {
        return String::new();
    }
    if atalho_valido(limpo) { limpo.to_string() } else { ATALHO_PADRAO.to_string() }
}

// ── Leitura e escrita ────────────────────────────────────────────────

pub fn ler_ajustes() -> Ajustes {
    let hidden_tabs = normalizar_abas_ocultas(store::get("hiddenTabs").as_ref());
    let visible_tabs = visiveis_a_partir_de_ocultas(&hidden_tabs);

    Ajustes {
        start_with_windows: store::get("startWithWindows")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        start_mode: um_de(
            store::get("startMode").as_ref().and_then(|v| v.as_str()),
            MODOS_DE_INICIO,
            "window",
        ),
        close_action: um_de(
            store::get("closeAction").as_ref().and_then(|v| v.as_str()),
            ACOES_DE_FECHAR,
            "tray",
        ),
        zoom: normalizar_zoom(store::get("zoom").as_ref()),
        // `!= Some(false)` e não `unwrap_or(true)` sobre as_bool: o padrão é LIGADA, e só um
        // `false` explícito desliga — igual ao `(v) => v !== false` do lado Electron.
        hardware_acceleration: store::get("hardwareAcceleration")
            .and_then(|v| v.as_bool())
            != Some(false),
        widget_shortcut: normalizar_atalho(store::get("widgetShortcut").as_ref()),
        hidden_tabs,
        visible_tabs,
        edicao: edicao().to_string(),
    }
}

/// Grava um ajuste e devolve o estado completo já normalizado — a tela redesenha a partir do
/// que o app REALMENTE gravou, nunca do que ela mandou. É assim que "desmarquei a aba do Flow"
/// aparece como a caixa voltando sozinha, em vez de uma tela mentindo sobre o estado.
pub fn gravar_ajuste(chave: &str, valor: Value) -> Result<Ajustes, String> {
    match chave {
        // A tela pede em "visíveis"; o disco guarda em "ocultas". Ver o bloco acima.
        "visibleTabs" => {
            let lista: Vec<String> = valor
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            store::set("hiddenTabs", json!(ocultas_a_partir_de_visiveis(&lista)));
        }
        "startWithWindows" => store::set("startWithWindows", json!(valor.as_bool() == Some(true))),
        "startMode" => store::set(
            "startMode",
            json!(um_de(valor.as_str(), MODOS_DE_INICIO, "window")),
        ),
        "closeAction" => store::set(
            "closeAction",
            json!(um_de(valor.as_str(), ACOES_DE_FECHAR, "tray")),
        ),
        "hiddenTabs" => store::set("hiddenTabs", json!(normalizar_abas_ocultas(Some(&valor)))),
        "zoom" => store::set("zoom", json!(normalizar_zoom(Some(&valor)))),
        "widgetShortcut" => store::set("widgetShortcut", json!(normalizar_atalho(Some(&valor)))),
        "hardwareAcceleration" => {
            store::set("hardwareAcceleration", json!(valor.as_bool() != Some(false)))
        }
        outro => return Err(format!("Ajuste desconhecido: {outro}")),
    }

    Ok(ler_ajustes())
}

pub fn zoom_da_aba(nome: &str) -> f64 {
    ler_ajustes().zoom.get(nome).copied().unwrap_or(1.0)
}

pub fn gravar_zoom_da_aba(nome: &str, fator: f64) -> Ajustes {
    if !nomes_das_abas().contains(&nome) {
        return ler_ajustes();
    }
    let mut zoom = ler_ajustes().zoom;
    zoom.insert(nome.to_string(), fator);
    gravar_ajuste("zoom", json!(zoom)).unwrap_or_else(|_| ler_ajustes())
}

/// A 1.1.15 do app Electron gravava `visibleTabs`. Quem instalar este app numa máquina que já
/// teve aquele formato encontra o JSON velho — a conversão é a mesma, e roda uma vez só.
pub fn migrar_abas_legadas() {
    if store::has("hiddenTabs") || !store::has("visibleTabs") {
        return;
    }
    let visiveis: Vec<String> = store::get("visibleTabs")
        .and_then(|v| v.as_array().cloned())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();

    store::set("hiddenTabs", json!(ocultas_a_partir_de_visiveis(&visiveis)));
    store::delete("visibleTabs");
    crate::log_info!("preferência de abas convertida para o formato novo");
}
