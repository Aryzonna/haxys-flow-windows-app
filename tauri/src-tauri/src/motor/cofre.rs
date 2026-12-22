//! Guarda das credenciais e dados de pareamento do motor.
//!
//! O token (`hxc_...`) fica no Gerenciador de Credenciais do Windows via `keyring`, nunca em
//! texto claro no disco; só o `computadorId` e a `url` do servidor ficam em `<base>/pareamento.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const SERVICO_KEYRING: &str = "HaxysFlow/motor";
const USUARIO_KEYRING: &str = "token";
const ARQUIVO_PAREAMENTO: &str = "pareamento.json";

/// Dados não-sensíveis do pareamento persistidos em `<base>/pareamento.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pareamento {
    pub computador_id: String,
    pub url: String,
}

fn caminho_pareamento(base: &Path) -> PathBuf {
    base.join(ARQUIVO_PAREAMENTO)
}

/// Salva o token do computador no Gerenciador de Credenciais do Windows.
pub fn guardar_token(token: &str) -> Result<(), String> {
    let entrada = keyring::Entry::new(SERVICO_KEYRING, USUARIO_KEYRING)
        .map_err(|e| format!("falha ao abrir entrada do cofre: {e}"))?;
    entrada
        .set_password(token)
        .map_err(|e| format!("falha ao gravar token no cofre: {e}"))
}

/// Lê o token do computador no Gerenciador de Credenciais do Windows, se existir.
pub fn ler_token() -> Option<String> {
    let entrada = match keyring::Entry::new(SERVICO_KEYRING, USUARIO_KEYRING) {
        Ok(e) => e,
        Err(e) => {
            crate::log_warn!("motor: falha ao abrir entrada do cofre: {e}");
            return None;
        }
    };
    match entrada.get_password() {
        Ok(token) if !token.is_empty() => Some(token),
        Ok(_) | Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            crate::log_warn!("motor: falha ao ler token do cofre: {e}");
            None
        }
    }
}

/// Remove o token do Gerenciador de Credenciais do Windows (ignora se já estiver ausente).
pub fn apagar_token() -> Result<(), String> {
    let entrada = keyring::Entry::new(SERVICO_KEYRING, USUARIO_KEYRING)
        .map_err(|e| format!("falha ao abrir entrada do cofre: {e}"))?;
    match entrada.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("falha ao apagar token do cofre: {e}")),
    }
}

/// Lê `<base>/pareamento.json`, devolvendo `None` se ausente ou inválido.
pub fn ler_pareamento(base: &Path) -> Option<Pareamento> {
    let texto = std::fs::read_to_string(caminho_pareamento(base)).ok()?;
    serde_json::from_str::<Pareamento>(&texto).ok()
}

/// Grava `<base>/pareamento.json` em formato camelCase.
pub fn gravar_pareamento(base: &Path, pareamento: &Pareamento) -> Result<(), String> {
    std::fs::create_dir_all(base)
        .map_err(|e| format!("falha ao criar pasta do pareamento: {e}"))?;
    let json = serde_json::to_string_pretty(pareamento)
        .map_err(|e| format!("falha ao serializar pareamento: {e}"))?;
    std::fs::write(caminho_pareamento(base), json)
        .map_err(|e| format!("falha ao gravar pareamento.json: {e}"))
}

/// Apaga `<base>/pareamento.json` (ignora se já não existir).
pub fn apagar_pareamento(base: &Path) -> Result<(), String> {
    match std::fs::remove_file(caminho_pareamento(base)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("falha ao apagar pareamento.json: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pareamento_ida_e_volta_em_disco() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_cofre_teste_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(ler_pareamento(&base), None);

        let p = Pareamento {
            computador_id: "cmp_123".into(),
            url: "https://flow2.haxys.com.br".into(),
        };
        gravar_pareamento(&base, &p).expect("gravar_pareamento deve funcionar");

        let bruto = std::fs::read_to_string(caminho_pareamento(&base)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&bruto).unwrap();
        assert_eq!(json["computadorId"], "cmp_123");
        assert_eq!(json["url"], "https://flow2.haxys.com.br");

        assert_eq!(ler_pareamento(&base), Some(p));

        apagar_pareamento(&base).expect("apagar_pareamento deve funcionar");
        assert_eq!(ler_pareamento(&base), None);
        apagar_pareamento(&base).expect("apagar ausente deve ser idempotente");

        let _ = std::fs::remove_dir_all(&base);
    }
}
