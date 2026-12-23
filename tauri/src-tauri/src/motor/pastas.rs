//! Estrutura de diretórios isolada do motor e junção segura de caminhos relativos.
//!
//! Tudo o que o `claude.exe` toca mora dentro de `<app_local_data_dir>/motor` para não
//! misturar com o perfil pessoal (`%USERPROFILE%\.claude`) nem escapar das pastas declaradas.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

static CONTADOR_TEMP_CWD: AtomicU64 = AtomicU64::new(1);

const NOMES_DISPOSITIVO_WINDOWS: [&str; 24] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
    "LPT8", "LPT9",
];

fn eh_nome_dispositivo_windows(componente: &str) -> bool {
    let base = componente.split('.').next().unwrap_or(componente);
    NOMES_DISPOSITIVO_WINDOWS
        .iter()
        .any(|reservado| base.eq_ignore_ascii_case(reservado))
}

fn validar_caminho_relativo_cwd(caminho: &str) -> Result<Vec<&str>, String> {
    if caminho.is_empty() {
        return Err("caminho relativo vazio".into());
    }
    if caminho.chars().any(|c| c.is_control()) {
        return Err(format!(
            "caminho relativo contém caractere de controle: '{caminho}'"
        ));
    }
    if caminho.starts_with('/') {
        return Err(format!("caminho absoluto recusado: '{caminho}'"));
    }
    if caminho.contains('\\') {
        return Err(format!("separador '\\' recusado em '{caminho}'"));
    }
    if caminho.contains(':') {
        return Err(format!("caractere ':' recusado em '{caminho}'"));
    }

    let mut componentes = Vec::new();
    for componente in caminho.split('/') {
        if componente.is_empty() {
            return Err(format!("componente vazio em caminho relativo: '{caminho}'"));
        }
        if componente == "." || componente == ".." {
            return Err(format!("componente '{componente}' recusado em '{caminho}'"));
        }
        if componente.ends_with('.') || componente.ends_with(' ') {
            return Err(format!(
                "sufixo de ponto ou espaço recusado em '{componente}'"
            ));
        }
        if eh_nome_dispositivo_windows(componente) {
            return Err(format!(
                "nome de dispositivo Windows recusado: '{componente}'"
            ));
        }
        componentes.push(componente);
    }

    Ok(componentes)
}

#[cfg(windows)]
mod os_impl {
    use std::fs::{File, OpenOptions};
    use std::io::ErrorKind;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK,
    };

    /// `WinBase.h`: abre o próprio reparse point sem seguir o alvo.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    /// `WinBase.h`: necessário para abrir handle de diretório via `CreateFileW`.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    /// `winnt.h`: entrada possui atributo de diretório.
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    /// `winnt.h`: entrada é um reparse point (symlink, junction etc.).
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    /// `winnt.h`: permite leitores concorrentes enquanto a guarda está aberta.
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    /// `winnt.h`: permite criação/substituição de filhos no diretório guardado (sem `FILE_SHARE_DELETE`).
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    /// `winnt.h`: acesso mínimo para consultar atributos e metadados do handle.
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    /// `winnt.h`: listar o diretório. Com apenas `FILE_READ_ATTRIBUTES` o NTFS não confronta o
    /// compartilhamento do handle com um `DELETE`/renomeação; este acesso faz a guarda valer.
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;

    pub fn abrir_diretorio_guarda(caminho: &Path) -> Result<File, String> {
        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))?;

        let meta = dir
            .metadata()
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        let attrs = meta.file_attributes();

        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado no caminho '{}'",
                caminho.display()
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || !meta.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        Ok(dir)
    }

    pub fn abrir_folha_leitura(caminho: &Path) -> Result<File, String> {
        let arquivo = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(caminho)
            .map_err(|e| {
                format!(
                    "falha ao abrir arquivo '{}' para leitura: {e}",
                    caminho.display()
                )
            })?;

        verificar_arquivo_regular_no_handle(&arquivo, caminho)?;
        Ok(arquivo)
    }

    pub fn criar_temporario_exclusivo(caminho: &Path) -> std::io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(caminho)
    }

    pub fn inspecionar_folha_se_existir(caminho: &Path) -> Result<(), String> {
        let arquivo = match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "falha ao inspecionar folha '{}': {e}",
                    caminho.display()
                ));
            }
        };

        verificar_arquivo_regular_no_handle(&arquivo, caminho)
    }

    fn verificar_arquivo_regular_no_handle(arquivo: &File, caminho: &Path) -> Result<(), String> {
        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        let attrs_meta = meta.file_attributes();

        if (attrs_meta & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("reparse point recusado em '{}'", caminho.display()));
        }
        if (attrs_meta & FILE_ATTRIBUTE_DIRECTORY) != 0 || !meta.is_file() {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }

        let handle = HANDLE(arquivo.as_raw_handle());
        let tipo = unsafe { GetFileType(handle) };
        if tipo != FILE_TYPE_DISK {
            return Err(format!(
                "folha '{}' não é arquivo em disco",
                caminho.display()
            ));
        }

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|e| {
            format!(
                "falha ao consultar informações de handle de '{}': {e}",
                caminho.display()
            )
        })?;

        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("reparse point recusado em '{}'", caminho.display()));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }
        if info.nNumberOfLinks > 1 {
            return Err(format!(
                "arquivo '{}' possui múltiplos hard links ({})",
                caminho.display(),
                info.nNumberOfLinks
            ));
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod os_impl {
    use std::fs::{File, OpenOptions};
    use std::io::ErrorKind;
    use std::path::Path;

    pub fn abrir_diretorio_guarda(caminho: &Path) -> Result<File, String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "symlink recusado no caminho '{}'",
                caminho.display()
            ));
        }
        if !meta.file_type().is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        let dir = File::open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))?;
        let meta_handle = dir
            .metadata()
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if !meta_handle.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }
        Ok(dir)
    }

    pub fn abrir_folha_leitura(caminho: &Path) -> Result<File, String> {
        inspecionar_folha_existente(caminho)?;
        let arquivo = File::open(caminho).map_err(|e| {
            format!(
                "falha ao abrir arquivo '{}' para leitura: {e}",
                caminho.display()
            )
        })?;
        verificar_handle_regular(&arquivo, caminho)?;
        Ok(arquivo)
    }

    pub fn criar_temporario_exclusivo(caminho: &Path) -> std::io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(caminho)
    }

    pub fn inspecionar_folha_se_existir(caminho: &Path) -> Result<(), String> {
        match std::fs::symlink_metadata(caminho) {
            Ok(_) => inspecionar_folha_existente(caminho),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "falha ao inspecionar folha '{}': {e}",
                caminho.display()
            )),
        }
    }

    fn inspecionar_folha_existente(caminho: &Path) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar folha '{}': {e}", caminho.display()))?;
        verificar_metadata_regular(&meta, caminho)
    }

    fn verificar_handle_regular(arquivo: &File, caminho: &Path) -> Result<(), String> {
        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        verificar_metadata_regular(&meta, caminho)
    }

    fn verificar_metadata_regular(meta: &std::fs::Metadata, caminho: &Path) -> Result<(), String> {
        if meta.file_type().is_symlink() {
            return Err(format!("symlink recusado em '{}'", caminho.display()));
        }
        if !meta.file_type().is_file() {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Err(format!(
                    "arquivo '{}' possui múltiplos hard links ({})",
                    caminho.display(),
                    meta.nlink()
                ));
            }
        }
        Ok(())
    }
}

fn abrir_ou_criar_base_trabalho(base_trabalho: &Path) -> Result<File, String> {
    if base_trabalho.as_os_str().is_empty() {
        return Err("pasta base de trabalho vazia".into());
    }
    match std::fs::symlink_metadata(base_trabalho) {
        Ok(_) => os_impl::abrir_diretorio_guarda(base_trabalho),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Err(err_criar) = std::fs::create_dir_all(base_trabalho) {
                if err_criar.kind() != ErrorKind::AlreadyExists {
                    return Err(format!(
                        "falha ao criar pasta base de trabalho '{}': {err_criar}",
                        base_trabalho.display()
                    ));
                }
            }
            os_impl::abrir_diretorio_guarda(base_trabalho)
        }
        Err(e) => Err(format!(
            "falha ao inspecionar pasta base de trabalho '{}': {e}",
            base_trabalho.display()
        )),
    }
}

fn garantir_e_abrir_subdiretorio(caminho: &Path) -> Result<File, String> {
    if let Err(e) = std::fs::create_dir(caminho) {
        if e.kind() != ErrorKind::AlreadyExists {
            return Err(format!(
                "falha ao criar diretório '{}': {e}",
                caminho.display()
            ));
        }
    }
    os_impl::abrir_diretorio_guarda(caminho)
}

fn criar_arquivo_temporario_no_pai(pai: &Path) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = CONTADOR_TEMP_CWD.fetch_add(1, Ordering::Relaxed);
        let caminho_temp = pai.join(format!(".haxys-tmp-{pid}-{seq}"));
        match os_impl::criar_temporario_exclusivo(&caminho_temp) {
            Ok(arquivo) => return Ok((caminho_temp, arquivo)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "falha ao criar arquivo temporário em '{}': {e}",
                    pai.display()
                ));
            }
        }
    }
    Err(format!(
        "não foi possível alocar arquivo temporário único em '{}'",
        pai.display()
    ))
}

/// Raiz de trabalho (`cwd`) validada a partir de `Pastas.trabalho` sem seguir reparse points.
#[derive(Debug)]
pub struct CwdSeguro {
    base_trabalho: PathBuf,
    cwd_componentes: Vec<String>,
    raiz: PathBuf,
    _guardas: Vec<File>,
}

impl CwdSeguro {
    /// Abre e valida a raiz `cwd_relativo` sob `base_trabalho`, criando um componente por vez
    /// e mantendo guardas sem compartilhamento de exclusão contra substituição por reparse points.
    pub fn abrir(base_trabalho: &Path, cwd_relativo: &str) -> Result<CwdSeguro, String> {
        let componentes = validar_caminho_relativo_cwd(cwd_relativo)?;
        let mut guardas = Vec::with_capacity(1 + componentes.len());
        guardas.push(abrir_ou_criar_base_trabalho(base_trabalho)?);

        let mut atual = base_trabalho.to_path_buf();
        let mut cwd_componentes = Vec::with_capacity(componentes.len());
        for componente in componentes {
            atual.push(componente);
            guardas.push(garantir_e_abrir_subdiretorio(&atual)?);
            cwd_componentes.push(componente.to_string());
        }

        Ok(Self {
            base_trabalho: base_trabalho.to_path_buf(),
            cwd_componentes,
            raiz: atual,
            _guardas: guardas,
        })
    }

    /// Caminho completo da raiz do `cwd` validado.
    pub fn raiz(&self) -> &Path {
        &self.raiz
    }

    /// Valida `caminho` dentro deste `cwd`, abre e guarda todos os diretórios pais
    /// (criando-os um a um se `criar_pais` for verdadeiro) e recusa folhas existentes
    /// não regulares, reparse points ou múltiplos hard links.
    pub fn proteger(&self, caminho: &str, criar_pais: bool) -> Result<CaminhoCwdSeguro, String> {
        let componentes = validar_caminho_relativo_cwd(caminho)?;
        let (pais, folha) = componentes.split_at(componentes.len() - 1);
        let folha = folha[0];

        let mut guardas = Vec::with_capacity(1 + self.cwd_componentes.len() + pais.len());
        let mut atual = self.base_trabalho.clone();
        guardas.push(os_impl::abrir_diretorio_guarda(&atual)?);

        for componente in &self.cwd_componentes {
            atual.push(componente);
            guardas.push(os_impl::abrir_diretorio_guarda(&atual)?);
        }

        for componente in pais {
            atual.push(componente);
            let guarda = if criar_pais {
                garantir_e_abrir_subdiretorio(&atual)?
            } else {
                os_impl::abrir_diretorio_guarda(&atual)?
            };
            guardas.push(guarda);
        }

        let pai = atual.clone();
        atual.push(folha);
        os_impl::inspecionar_folha_se_existir(&atual)?;

        Ok(CaminhoCwdSeguro {
            caminho: atual,
            pai,
            _guardas: guardas,
        })
    }
}

/// Caminho de arquivo regular protegido sob um `CwdSeguro`, mantendo abertas as guardas dos pais.
#[derive(Debug)]
pub struct CaminhoCwdSeguro {
    caminho: PathBuf,
    pai: PathBuf,
    _guardas: Vec<File>,
}

impl CaminhoCwdSeguro {
    /// Caminho final do arquivo protegido dentro do `cwd`.
    pub fn caminho(&self) -> &Path {
        &self.caminho
    }

    /// Abre o arquivo existente para leitura com `FILE_FLAG_OPEN_REPARSE_POINT` e verifica no
    /// handle que é arquivo regular em disco, sem reparse point e sem múltiplos hard links.
    pub fn abrir_leitura(&self) -> Result<File, String> {
        os_impl::abrir_folha_leitura(&self.caminho)
    }

    /// Grava `conteudo` criando um arquivo temporário exclusivo no diretório pai protegido e
    /// renomeando para o destino, sem abrir um destino existente para escrita.
    pub fn gravar(&self, conteudo: &[u8]) -> Result<(), String> {
        let mut gravacao = self.iniciar_gravacao()?;
        gravacao
            .arquivo_mut()?
            .write_all(conteudo)
            .map_err(|e| format!("falha ao gravar '{}': {e}", self.caminho.display()))?;
        gravacao.concluir()
    }

    /// Inicia uma gravação em arquivo temporário dentro do diretório pai protegido.
    pub fn iniciar_gravacao(&self) -> Result<GravacaoCwdSeguro<'_>, String> {
        os_impl::inspecionar_folha_se_existir(&self.caminho)?;
        let (caminho_temp, arquivo) = criar_arquivo_temporario_no_pai(&self.pai)?;
        Ok(GravacaoCwdSeguro {
            destino: self,
            caminho_temp,
            arquivo: Some(arquivo),
            concluido: false,
        })
    }
}

/// Gravação em andamento em arquivo temporário dentro do pai protegido de `CaminhoCwdSeguro`.
pub struct GravacaoCwdSeguro<'a> {
    destino: &'a CaminhoCwdSeguro,
    caminho_temp: PathBuf,
    arquivo: Option<File>,
    concluido: bool,
}

impl GravacaoCwdSeguro<'_> {
    /// Handle gravável do arquivo temporário.
    pub fn arquivo_mut(&mut self) -> Result<&mut File, String> {
        self.arquivo
            .as_mut()
            .ok_or_else(|| "arquivo temporário já encerrado".to_string())
    }

    /// Descarrega o temporário, confere que o destino (se existir) segue regular e renomeia.
    pub fn concluir(mut self) -> Result<(), String> {
        if let Some(mut arquivo) = self.arquivo.take() {
            arquivo.flush().map_err(|e| {
                format!(
                    "falha ao descarregar arquivo temporário '{}': {e}",
                    self.caminho_temp.display()
                )
            })?;
            drop(arquivo);
        }

        os_impl::inspecionar_folha_se_existir(&self.destino.caminho)?;

        std::fs::rename(&self.caminho_temp, &self.destino.caminho).map_err(|e| {
            format!(
                "falha ao renomear '{}' para '{}': {e}",
                self.caminho_temp.display(),
                self.destino.caminho.display()
            )
        })?;

        self.concluido = true;
        Ok(())
    }
}

impl Drop for GravacaoCwdSeguro<'_> {
    fn drop(&mut self) {
        self.arquivo.take();
        if !self.concluido {
            let _ = std::fs::remove_file(&self.caminho_temp);
        }
    }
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

    fn nova_pasta_teste(nome: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "haxys_motor_pastas_{nome}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("falha ao criar pasta temporária de teste");
        dir
    }

    #[test]
    fn cwd_seguro_caminho_valido_grava_e_le_arquivo() {
        let base = nova_pasta_teste("valido");
        let trabalho = base.join("trabalho");

        let cwd = CwdSeguro::abrir(&trabalho, "agencia/cliente").expect("deve abrir cwd válido");
        assert_eq!(cwd.raiz(), trabalho.join("agencia").join("cliente"));
        assert!(cwd.raiz().is_dir());

        let ausente = cwd
            .proteger("nao_existe/arq.txt", false)
            .expect_err("não deve criar pais quando criar_pais=false");
        assert!(!ausente.is_empty());
        assert!(!cwd.raiz().join("nao_existe").exists());

        let futuro = cwd
            .proteger("sub/notas.txt", true)
            .expect("deve proteger caminho com criação de pais");
        assert_eq!(futuro.caminho(), cwd.raiz().join("sub").join("notas.txt"));
        assert!(
            futuro.abrir_leitura().is_err(),
            "folha ausente não pode ser aberta para leitura"
        );

        futuro
            .gravar(b"conteudo inicial")
            .expect("deve gravar arquivo novo via temporário e rename");
        let mut leitura = futuro
            .abrir_leitura()
            .expect("deve abrir arquivo gravado para leitura");
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut leitura, &mut buf).unwrap();
        assert_eq!(buf, "conteudo inicial");
        drop(leitura);

        futuro
            .gravar(b"conteudo atualizado")
            .expect("deve substituir arquivo regular existente sem abri-lo para escrita");
        let mut leitura2 = futuro.abrir_leitura().unwrap();
        let mut buf2 = String::new();
        std::io::Read::read_to_string(&mut leitura2, &mut buf2).unwrap();
        assert_eq!(buf2, "conteudo atualizado");
        drop(leitura2);

        let oculto = cwd
            .proteger(".claude.json", false)
            .expect("arquivo oculto válido na raiz do cwd");
        oculto.gravar(br#"{"ok":true}"#).unwrap();

        drop(oculto);
        drop(futuro);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_seguro_recusa_vazio_absoluto_escape_ads_e_ambiguos() {
        let base = nova_pasta_teste("lexico");
        let trabalho = base.join("trabalho");
        let cwd = CwdSeguro::abrir(&trabalho, "projeto").expect("cwd inicial válido");

        let invalidos = [
            // vazio e barras vazias
            "",
            "/",
            "pasta/",
            "pasta//arquivo.txt",
            // absoluto, drive e UNC
            "/etc/passwd",
            "\\",
            r"\Windows\System32",
            r"\\servidor\compartilhado\arq.txt",
            "C:arquivo.txt",
            "C:/arquivo.txt",
            r"C:\arquivo.txt",
            // escape
            "..",
            "../fora",
            "sub/../fora",
            "sub/..",
            // ADS
            "arquivo.txt:stream",
            "sub/arquivo.txt::$DATA",
            ":oculto",
            // caminho ambíguo: barra invertida, ponto isolado, sufixos, controle, dispositivos
            r"sub\arquivo.txt",
            ".",
            "./arquivo.txt",
            "sub/.",
            "sub/./arquivo.txt",
            "arquivo.",
            "arquivo ",
            "sub./arquivo.txt",
            "sub /arquivo.txt",
            "...",
            " ",
            "arq\0.txt",
            "arq\n.txt",
            "arq\r.txt",
            "arq\t.txt",
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "nul.txt",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.bin",
            "sub/CON.json",
            "CONIN$",
            "conout$.txt",
        ];

        for caso in invalidos {
            assert!(
                CwdSeguro::abrir(&trabalho, caso).is_err(),
                "CwdSeguro::abrir deveria recusar '{caso}'"
            );
            assert!(
                cwd.proteger(caso, true).is_err(),
                "CwdSeguro::proteger deveria recusar '{caso}'"
            );
        }

        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_seguro_recusa_folha_nao_regular_e_hardlink() {
        let base = nova_pasta_teste("folha_nao_regular");
        let trabalho = base.join("trabalho");
        let cwd = CwdSeguro::abrir(&trabalho, "sessao").unwrap();

        std::fs::create_dir(cwd.raiz().join("pasta_folha")).unwrap();
        assert!(
            cwd.proteger("pasta_folha", false).is_err(),
            "diretório existente como folha deve ser recusado"
        );

        let original = cwd.raiz().join("original.txt");
        let atalho_hard = cwd.raiz().join("hardlink.txt");
        std::fs::write(&original, b"dados").unwrap();
        std::fs::hard_link(&original, &atalho_hard).unwrap();

        assert!(
            cwd.proteger("hardlink.txt", false).is_err(),
            "arquivo com múltiplos hard links deve ser recusado em proteger"
        );

        // Testa também criação de hard link após proteger (verificação no handle em abrir_leitura).
        let unico = cwd.raiz().join("unico.txt");
        std::fs::write(&unico, b"unico").unwrap();
        let protegido = cwd.proteger("unico.txt", false).unwrap();
        let outro_hard = cwd.raiz().join("unico_clone.txt");
        std::fs::hard_link(&unico, &outro_hard).unwrap();
        assert!(
            protegido.abrir_leitura().is_err(),
            "abrir_leitura deve recusar arquivo quando múltiplos hard links surgem"
        );

        drop(protegido);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn criar_junction_windows(atalho: &Path, alvo: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(atalho)
            .arg(alvo)
            .status()
            .expect("falha ao executar cmd mklink /J");
        assert!(
            status.success(),
            "mklink /J falhou para '{}' -> '{}'",
            atalho.display(),
            alvo.display()
        );
    }

    #[cfg(windows)]
    #[test]
    fn cwd_seguro_windows_recusa_junction_no_cwd_pais_e_folha_e_trava_exclusao() {
        let base = nova_pasta_teste("junction_win");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("segredo.txt"), b"segredo").unwrap();

        // 1) Junction no próprio cwd
        let cwd_junction = trabalho.join("cwd_junction");
        criar_junction_windows(&cwd_junction, &fora);
        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_junction").is_err(),
            "junction no próprio cwd deve ser recusada"
        );
        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_junction/sub").is_err(),
            "junction em ancestral do cwd deve ser recusada"
        );

        // 2) Junction como pai dentro do cwd
        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        let sub_junction = cwd.raiz().join("sub_j");
        criar_junction_windows(&sub_junction, &fora);
        assert!(
            cwd.proteger("sub_j/segredo.txt", false).is_err(),
            "junction em pasta pai dentro do cwd deve ser recusada"
        );
        assert!(
            cwd.proteger("sub_j/segredo.txt", true).is_err(),
            "junction em pasta pai deve ser recusada mesmo com criar_pais=true"
        );

        // 3) Junction como folha e junction quebrada (alvo removido)
        assert!(
            cwd.proteger("sub_j", false).is_err(),
            "junction existente como folha deve ser recusada"
        );
        let alvo_removivel = base.join("alvo_removivel");
        std::fs::create_dir_all(&alvo_removivel).unwrap();
        let junction_quebrada = cwd.raiz().join("quebrada");
        criar_junction_windows(&junction_quebrada, &alvo_removivel);
        std::fs::remove_dir(&alvo_removivel).unwrap();
        assert!(
            cwd.proteger("quebrada", false).is_err(),
            "junction quebrada deve ser recusada"
        );

        // 4) Guarda aberta bloqueia renomeação/exclusão do pai durante a operação
        let protegido = cwd.proteger("pasta_guardada/arq.txt", true).unwrap();
        protegido.gravar(b"ok").unwrap();
        let pasta_guardada = cwd.raiz().join("pasta_guardada");
        let pasta_renomeada = cwd.raiz().join("pasta_renomeada");
        assert!(
            std::fs::rename(&pasta_guardada, &pasta_renomeada).is_err(),
            "guarda sem FILE_SHARE_DELETE deve impedir renomeação do pai durante I/O"
        );

        drop(protegido);
        drop(cwd);
        std::fs::rename(&pasta_guardada, &pasta_renomeada)
            .expect("após soltar as guardas, renomeação deve voltar a funcionar");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn cwd_seguro_windows_recusa_symlinks() {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

        let base = nova_pasta_teste("symlink_win");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        let segredo = fora.join("segredo.txt");
        std::fs::write(&segredo, b"segredo").unwrap();

        let cwd_sym = trabalho.join("cwd_sym");
        match std::os::windows::fs::symlink_dir(&fora, &cwd_sym) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
            Err(e) => panic!("erro inesperado ao criar symlink_dir: {e}"),
        }

        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_sym").is_err(),
            "symlink de diretório no cwd deve ser recusado"
        );

        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        let sub_sym = cwd.raiz().join("sub_sym");
        std::os::windows::fs::symlink_dir(&fora, &sub_sym).unwrap();
        assert!(cwd.proteger("sub_sym/segredo.txt", false).is_err());

        let arq_sym = cwd.raiz().join("arq_sym.txt");
        std::os::windows::fs::symlink_file(&segredo, &arq_sym).unwrap();
        assert!(cwd.proteger("arq_sym.txt", false).is_err());

        let futuro_sym = cwd.proteger("trocado_para_sym.txt", false).unwrap();
        std::os::windows::fs::symlink_file(&segredo, futuro_sym.caminho()).unwrap();
        assert!(
            futuro_sym.abrir_leitura().is_err(),
            "abrir_leitura deve recusar symlink surgido após proteger"
        );
        assert!(
            futuro_sym.gravar(b"x").is_err(),
            "gravar deve recusar destino que virou symlink após proteger"
        );

        drop(futuro_sym);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(not(windows))]
    #[test]
    fn cwd_seguro_unix_recusa_symlinks() {
        let base = nova_pasta_teste("symlink_unix");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        let segredo = fora.join("segredo.txt");
        std::fs::write(&segredo, b"segredo").unwrap();

        std::os::unix::fs::symlink(&fora, trabalho.join("cwd_sym")).unwrap();
        assert!(CwdSeguro::abrir(&trabalho, "cwd_sym").is_err());

        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        std::os::unix::fs::symlink(&fora, cwd.raiz().join("sub_sym")).unwrap();
        assert!(cwd.proteger("sub_sym/segredo.txt", false).is_err());

        std::os::unix::fs::symlink(&segredo, cwd.raiz().join("arq_sym.txt")).unwrap();
        assert!(cwd.proteger("arq_sym.txt", false).is_err());

        let futuro_sym = cwd.proteger("trocado_para_sym.txt", false).unwrap();
        std::os::unix::fs::symlink(&segredo, futuro_sym.caminho()).unwrap();
        assert!(futuro_sym.abrir_leitura().is_err());
        assert!(futuro_sym.gravar(b"x").is_err());

        drop(futuro_sym);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }
}
