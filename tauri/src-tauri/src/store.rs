//! A PERSISTÊNCIA — porte de `desktop-app/src/main/store.js` (electron-store).
//!
//! Um JSON só, no diretório de dados do app, com o MESMO nome de arquivo do Electron
//! (`haxysflow-settings.json`) por familiaridade de suporte. Não é o mesmo ARQUIVO: o
//! identifier difere (`com.haxys.tauri-spike` contra `com.haxys.flow`), então cada app tem a
//! sua pasta. Isso é de propósito — os dois vão rodar na mesma máquina ao mesmo tempo, e dois
//! processos escrevendo o mesmo JSON perderiam gravação um do outro sem avisar.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

const ARQUIVO: &str = "haxysflow-settings.json";

struct Estado {
    caminho: PathBuf,
    dados: Map<String, Value>,
}

static ESTADO: OnceLock<Mutex<Estado>> = OnceLock::new();

/// Chamado uma vez no `setup`, quando o diretório de dados do app já é conhecido.
pub fn iniciar(dir_de_dados: PathBuf) {
    let caminho = dir_de_dados.join(ARQUIVO);
    let dados = std::fs::read_to_string(&caminho)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();

    let _ = ESTADO.set(Mutex::new(Estado { caminho, dados }));
}

fn com_estado<T>(f: impl FnOnce(&mut Estado) -> T) -> Option<T> {
    let mutex = ESTADO.get()?;
    let mut guarda = mutex.lock().ok()?;
    Some(f(&mut guarda))
}

pub fn get(chave: &str) -> Option<Value> {
    com_estado(|e| e.dados.get(chave).cloned()).flatten()
}

pub fn has(chave: &str) -> bool {
    com_estado(|e| e.dados.contains_key(chave)).unwrap_or(false)
}

pub fn set(chave: &str, valor: Value) {
    com_estado(|e| {
        e.dados.insert(chave.to_string(), valor);
        gravar(e);
    });
}

pub fn delete(chave: &str) {
    com_estado(|e| {
        e.dados.remove(chave);
        gravar(e);
    });
}

/// Grava o arquivo inteiro a cada mudança, como o electron-store faz. São poucos ajustes e a
/// escrita é rara (clique numa tela de configuração); trocar isso por escrita adiada só
/// criaria a chance de perder o último ajuste num desligamento.
fn gravar(e: &Estado) {
    if let Some(pai) = e.caminho.parent() {
        let _ = std::fs::create_dir_all(pai);
    }
    if let Ok(texto) = serde_json::to_string_pretty(&Value::Object(e.dados.clone())) {
        let _ = std::fs::write(&e.caminho, texto);
    }
}

// ── Bounds das janelas ───────────────────────────────────────────────

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Bounds {
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
}

fn ler_bounds(chave: &str, padrao: Bounds) -> Bounds {
    get(chave)
        .and_then(|v| serde_json::from_value::<Bounds>(v).ok())
        .unwrap_or(padrao)
}

/// Minimizada, a janela do Windows vai para (-32000, -32000) com 160x28. Gravar isso faz o app
/// renascer fora da tela, do tamanho de um botão — parece que não abriu. Medido em 26/11/2026.
fn bounds_validos(b: &Bounds) -> bool {
    let fora = |p: Option<f64>| p.map(|v| v <= -10_000.0).unwrap_or(false);
    b.width >= 400.0 && b.height >= 300.0 && !fora(b.x) && !fora(b.y)
}

pub fn main_bounds() -> Bounds {
    let padrao = Bounds { width: 1280.0, height: 800.0, x: None, y: None };
    let b = ler_bounds("mainWindowBounds", padrao);
    if bounds_validos(&b) { b } else { padrao }
}

pub fn set_main_bounds(b: Bounds) {
    if !bounds_validos(&b) {
        return;
    }
    if let Ok(v) = serde_json::to_value(b) {
        set("mainWindowBounds", v);
    }
}

pub fn widget_bounds() -> Bounds {
    let padrao = Bounds { width: 420.0, height: 620.0, x: None, y: None };
    let b = ler_bounds("widgetBounds", padrao);
    if bounds_validos(&b) { b } else { padrao }
}

pub fn set_widget_bounds(b: Bounds) {
    if !bounds_validos(&b) {
        return;
    }
    if let Ok(v) = serde_json::to_value(b) {
        set("widgetBounds", v);
    }
}

pub fn last_widget_open() -> bool {
    get("lastWidgetOpen").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn set_last_widget_open(v: bool) {
    set("lastWidgetOpen", Value::Bool(v));
}
