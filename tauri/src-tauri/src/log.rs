//! O LOG EM ARQUIVO — porte de `desktop-app/src/main/log.js`.
//!
//! Existe para o botão "Ver log" da tela de ajustes ter o que abrir. Em desenvolvimento o
//! `println!` vai para o terminal; no app instalado ele não vai a lugar nenhum. Ou seja: todo
//! aviso que este app já escreve ("atalho global recusado", "não consegui gravar o início
//! automático", erro do atualizador) EXISTIA e era invisível justamente para quem precisava
//! dele. Sem arquivo, suporte remoto vira adivinhação.
//!
//! Rotação de UM arquivo só (.log → .log.1): dois bastam para o uso real — ninguém vai ler o
//! terceiro mais antigo — e o limite fixo impede que o log encha o disco de quem deixa o app
//! aberto por semanas.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const TAMANHO_MAXIMO: u64 = 1024 * 1024; // 1 MB

static CAMINHO: OnceLock<PathBuf> = OnceLock::new();
static TRAVA: Mutex<()> = Mutex::new(());

pub fn iniciar(dir_de_dados: PathBuf) {
    let _ = CAMINHO.set(dir_de_dados.join("haxysflow.log"));
}

pub fn caminho_do_log() -> Option<PathBuf> {
    CAMINHO.get().cloned()
}

fn rotacionar_se_preciso(arquivo: &PathBuf) {
    if let Ok(info) = std::fs::metadata(arquivo) {
        if info.len() >= TAMANHO_MAXIMO {
            let _ = std::fs::rename(arquivo, arquivo.with_extension("log.1"));
        }
    }
}

/// Escreve no arquivo E no stdout. Log que derruba o app é pior que log nenhum, então todo
/// erro daqui é engolido de propósito.
pub fn escrever(nivel: &str, texto: &str) {
    println!("[HaxysFlow] {texto}");

    let Some(arquivo) = CAMINHO.get() else { return };
    let Ok(_guarda) = TRAVA.lock() else { return };

    rotacionar_se_preciso(arquivo);

    if let Some(pai) = arquivo.parent() {
        let _ = std::fs::create_dir_all(pai);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(arquivo) {
        // Sem dependência de data/hora externa: segundos desde a época bastam para ordenar
        // linhas e medir distância entre eventos, que é para o que o log serve no suporte.
        let carimbo = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{carimbo} [{nivel}] {texto}");
    }
}

pub fn limpar() -> bool {
    let Some(arquivo) = CAMINHO.get() else { return false };
    let Ok(_guarda) = TRAVA.lock() else { return false };
    let ok = std::fs::write(arquivo, "").is_ok();
    let _ = std::fs::remove_file(arquivo.with_extension("log.1"));
    ok
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log::escrever("LOG", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log::escrever("WARN", &format!($($arg)*)) };
}
