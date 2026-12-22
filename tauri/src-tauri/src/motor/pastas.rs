//! Estrutura de diretórios isolada do motor e junção segura de caminhos relativos.
//!
//! Tudo o que o `claude.exe` toca mora dentro de `<app_local_data_dir>/motor` para não
//! misturar com o perfil pessoal (`%USERPROFILE%\.claude`) nem escapar das pastas declaradas.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager, Wry};

/// Árvore de pastas do motor sob `<app_local_data_dir>/motor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pastas {
    pub base: PathBuf,
    pub claude: PathBuf,
    pub perfil: PathBuf,
    pub tmp: PathBuf,
    pub sessoes: PathBuf,
    pub trabalho: PathBuf,
    pub plugins: PathBuf,
}

impl Pastas {
    /// Monta os caminhos a partir de `<app_local_data_dir>/motor`.
    pub fn do_app(app: &AppHandle<Wry>) -> Result<Self, String> {
        let local = app
            .path()
            .app_local_data_dir()
            .map_err(|e| format!("falha ao obter app_local_data_dir: {e}"))?;
        Ok(Self::de_base(local.join("motor")))
    }

    /// Monta os caminhos a partir de uma pasta base explícita.
    pub fn de_base(base: PathBuf) -> Self {
        Self {
            claude: base.join("claude"),
            perfil: base.join("perfil"),
            tmp: base.join("tmp"),
            sessoes: base.join("sessoes"),
            trabalho: base.join("trabalho"),
            plugins: base.join("plugins"),
            base,
        }
    }

    /// Pasta `AppData/Roaming` dentro do perfil isolado do motor.
    pub fn appdata_roaming(&self) -> PathBuf {
        self.perfil.join("AppData").join("Roaming")
    }

    /// Pasta `AppData/Local` dentro do perfil isolado do motor.
    pub fn appdata_local(&self) -> PathBuf {
        self.perfil.join("AppData").join("Local")
    }

    /// Cria todas as pastas do motor (incluindo `perfil/AppData/Roaming` e `perfil/AppData/Local`).
    pub fn criar_todas(&self) -> Result<(), String> {
        let roaming = self.appdata_roaming();
        let local = self.appdata_local();
        let todas = [
            &self.base,
            &self.claude,
            &self.perfil,
            &roaming,
            &local,
            &self.tmp,
            &self.sessoes,
            &self.trabalho,
            &self.plugins,
        ];
        for pasta in todas {
            std::fs::create_dir_all(pasta)
                .map_err(|e| format!("falha ao criar pasta '{}': {e}", pasta.display()))?;
        }
        Ok(())
    }
}

/// Junta um caminho relativo (com `/` ou `\`) a `base` recusando qualquer tentativa de escape.
///
/// Recusa vazio, caminho absoluto ou UNC, letra de unidade (`C:...` ou `:`), byte nulo,
/// segmentos vazios e segmentos `.` ou `..`.
pub fn juntar_seguro(base: &Path, relativo: &str) -> Result<PathBuf, String> {
    if relativo.is_empty() {
        return Err("caminho relativo vazio".into());
    }
    if relativo.contains('\0') {
        return Err("caminho relativo contém byte nulo".into());
    }
    if relativo.starts_with('/') || relativo.starts_with('\\') {
        return Err(format!("caminho absoluto recusado: '{relativo}'"));
    }

    let bytes = relativo.as_bytes();
    if (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || relativo.contains(':')
    {
        return Err(format!("letra de unidade ou ':' recusada: '{relativo}'"));
    }

    let mut resultado = base.to_path_buf();
    for segmento in relativo.split(['/', '\\']) {
        if segmento.is_empty() {
            return Err(format!("segmento vazio em caminho relativo: '{relativo}'"));
        }
        if segmento == "." || segmento == ".." {
            return Err(format!("segmento '{segmento}' recusado em '{relativo}'"));
        }
        resultado.push(segmento);
    }

    Ok(resultado)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn criar_todas_cria_arvore_completa() {
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_pastas_teste_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&raiz);

        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().expect("criar_todas deve ter sucesso");

        assert!(pastas.base.is_dir());
        assert!(pastas.claude.is_dir());
        assert!(pastas.perfil.is_dir());
        assert!(pastas.appdata_roaming().is_dir());
        assert!(pastas.appdata_local().is_dir());
        assert!(pastas.tmp.is_dir());
        assert!(pastas.sessoes.is_dir());
        assert!(pastas.trabalho.is_dir());
        assert!(pastas.plugins.is_dir());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn juntar_seguro_aceita_relativos_validos() {
        let base = Path::new("base_motor");
        assert_eq!(
            juntar_seguro(base, "projects/chave/sessao.jsonl").unwrap(),
            base.join("projects").join("chave").join("sessao.jsonl")
        );
        assert_eq!(
            juntar_seguro(base, r"agencia\cliente\sub").unwrap(),
            base.join("agencia").join("cliente").join("sub")
        );
        assert_eq!(
            juntar_seguro(base, ".claude.json").unwrap(),
            base.join(".claude.json")
        );
        assert_eq!(
            juntar_seguro(base, "a..b/c.txt").unwrap(),
            base.join("a..b").join("c.txt")
        );
    }

    #[test]
    fn juntar_seguro_recusa_caminhos_inseguros() {
        let base = Path::new("base_motor");
        let invalidos = [
            "",
            "/",
            "\\",
            "/etc/passwd",
            r"\Windows\System32",
            r"\\servidor\compartilhado",
            "C:arquivo.txt",
            r"C:\arquivo.txt",
            "c:/arquivo.txt",
            "pasta/arquivo:stream",
            ".",
            "./pasta",
            "pasta/.",
            "pasta/./arquivo",
            "..",
            "../fora",
            "pasta/../fora",
            r"pasta\..\fora",
            "pasta//arquivo",
            "pasta/",
            "pasta\\",
            "a\0b",
        ];

        for caso in invalidos {
            assert!(
                juntar_seguro(base, caso).is_err(),
                "esperava erro para '{caso}'"
            );
        }
    }
}
