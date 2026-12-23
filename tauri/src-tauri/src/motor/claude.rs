//! Download e verificação criptográfica/Authenticode do binário oficial do Claude.
//!
//! Mantém sob `<motor>/claude/<versao>/` o `claude.exe` na mesma versão do runner na nuvem e
//! registra `verificado.json` para não recalcular o SHA-256 a cada arranque.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::future::Future;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::pastas::{self, Pastas};
use super::{EstadoDoClaude, Motor};

/// URL base do repositório oficial de releases do Claude Code (sem versão nem barra final).
pub const BASE: &str =
    "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";

const NOME_BINARIO: &str = "claude.exe";
const NOME_PARCIAL: &str = "claude.exe.parcial";
const ARQUIVO_VERIFICADO: &str = "verificado.json";
const PLATAFORMA_WINDOWS: &str = "win32-x64";
const ASSINANTE_ESPERADO: &str = "Anthropic";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const INTERVALO_NOVA_TENTATIVA: Duration = Duration::from_secs(5 * 60);
const TIMEOUT_MANIFESTO: Duration = Duration::from_secs(30);
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_PEDACO: Duration = Duration::from_secs(60);
const TIMEOUT_AUTHENTICODE: Duration = Duration::from_secs(30);

/// Metadados da plataforma `win32-x64` lidos do `manifest.json` oficial.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PlataformaDoManifesto {
    #[serde(default = "binario_padrao")]
    pub binary: String,
    pub checksum: String,
    pub size: u64,
}

#[derive(Debug, Deserialize)]
struct Manifesto {
    #[serde(default)]
    platforms: BTreeMap<String, PlataformaDoManifesto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Verificado {
    sha256: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RespostaAuthenticode {
    status: String,
    subject: Option<String>,
}

#[derive(Default)]
struct EstadoTentativas {
    versao_alvo: Option<String>,
    ultima_falha: Option<(String, Instant)>,
    agendada: Option<String>,
}

/// Serializa downloads e evita laço apertado de tentativas em falhas.
pub(crate) struct CoordenadorDeDownload {
    trava: AsyncMutex<()>,
    tentativas: Mutex<EstadoTentativas>,
}

impl Default for CoordenadorDeDownload {
    fn default() -> Self {
        Self {
            trava: AsyncMutex::new(()),
            tentativas: Mutex::new(EstadoTentativas::default()),
        }
    }
}

enum DecisaoExclusiva {
    JaPronto,
    EmEspera,
    Executado,
}

impl CoordenadorDeDownload {
    fn registrar_alvo(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            g.versao_alvo = Some(versao.to_string());
        }
    }

    fn em_espera_de_falha(&self, versao: &str) -> bool {
        let Ok(g) = self.tentativas.lock() else {
            return false;
        };
        match &g.ultima_falha {
            Some((v, instante)) if v == versao => instante.elapsed() < INTERVALO_NOVA_TENTATIVA,
            _ => false,
        }
    }

    fn registrar_falha_e_agendar(&self, versao: &str) -> bool {
        let Ok(mut g) = self.tentativas.lock() else {
            return false;
        };
        g.ultima_falha = Some((versao.to_string(), Instant::now()));
        if g.agendada.as_deref() == Some(versao) {
            return false;
        }
        g.agendada = Some(versao.to_string());
        true
    }

    fn limpar_falha(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            if g.ultima_falha.as_ref().is_some_and(|(v, _)| v == versao) {
                g.ultima_falha = None;
            }
        }
    }

    fn limpar_agendamento_se(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            if g.agendada.as_deref() == Some(versao) {
                g.agendada = None;
            }
        }
    }

    fn eh_versao_alvo(&self, versao: &str) -> bool {
        self.tentativas
            .lock()
            .map(|g| g.versao_alvo.as_deref() == Some(versao))
            .unwrap_or(false)
    }

    /// Executa `acao` sob trava exclusiva, pulando se já pronto ou em espera de falha.
    async fn executar_exclusivo<F, Fut>(
        &self,
        versao: &str,
        ja_pronto: impl Fn() -> bool,
        acao: F,
    ) -> DecisaoExclusiva
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        self.registrar_alvo(versao);
        let _guarda = self.trava.lock().await;
        if ja_pronto() {
            self.limpar_falha(versao);
            return DecisaoExclusiva::JaPronto;
        }
        if self.em_espera_de_falha(versao) {
            return DecisaoExclusiva::EmEspera;
        }
        acao().await;
        DecisaoExclusiva::Executado
    }
}

fn binario_padrao() -> String {
    NOME_BINARIO.to_string()
}

fn pasta_da_versao(pastas: &Pastas, versao: &str) -> Result<PathBuf, String> {
    if versao.contains(['/', '\\']) {
        return Err(format!("versão do Claude inválida: '{versao}'"));
    }
    pastas::juntar_seguro(&pastas.claude, versao)
}

/// Caminho de `claude/<versao>/claude.exe` dentro da árvore isolada do motor.
pub fn caminho_do_claude(pastas: &Pastas, versao: &str) -> PathBuf {
    pastas.claude.join(versao).join(NOME_BINARIO)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentidadeArquivo {
    tamanho: u64,
    mtime: u64,
    volume_serial: u32,
    indice_arquivo: u64,
}

#[derive(Debug, Clone)]
struct EntradaCacheExe {
    identidade: IdentidadeArquivo,
    sha256: String,
}

/// Executável `claude.exe` aberto com trava somente-leitura e integridade SHA-256 conferida.
///
/// Mantém o handle aberto (`_guarda`) para impedir substituição, escrita ou exclusão do
/// executável até depois do `CreateProcess`.
#[derive(Debug)]
pub struct ExeConferido {
    pub caminho: PathBuf,
    _guarda: File,
}

impl ExeConferido {
    /// Caminho do executável verificado.
    pub fn caminho(&self) -> &Path {
        &self.caminho
    }
}

static VERSAO_ANUNCIADA: Mutex<Option<String>> = Mutex::new(None);
static CACHE_EXE: OnceLock<Mutex<HashMap<PathBuf, EntradaCacheExe>>> = OnceLock::new();

#[cfg(test)]
static RECALCULOS_TESTE: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();

#[cfg(test)]
fn registrar_recalculo_teste(caminho: &Path) {
    let mapa = RECALCULOS_TESTE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guarda = mapa.lock().unwrap_or_else(|e| e.into_inner());
    *guarda.entry(caminho.to_path_buf()).or_insert(0) += 1;
}

#[cfg(test)]
fn contagem_recalculos_para_teste(caminho: &Path) -> usize {
    let Some(mapa) = RECALCULOS_TESTE.get() else {
        return 0;
    };
    let guarda = mapa.lock().unwrap_or_else(|e| e.into_inner());
    guarda.get(caminho).copied().unwrap_or(0)
}

/// Registra a versão do Claude anunciada pelo servidor no `bemvindo` (ou `None` para limpar).
pub fn definir_versao_anunciada(versao: Option<&str>) {
    let normalizada = versao
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let mut guarda = VERSAO_ANUNCIADA.lock().unwrap_or_else(|e| e.into_inner());
    *guarda = normalizada;
}

/// Retorna a versão do Claude atualmente anunciada pelo servidor, se houver.
pub fn versao_anunciada() -> Option<String> {
    VERSAO_ANUNCIADA
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn cache_exe() -> &'static Mutex<HashMap<PathBuf, EntradaCacheExe>> {
    CACHE_EXE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn sha256_valido(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn ler_verificado_conferido(dir: &Path) -> Result<Verificado, String> {
    let caminho = dir.join(ARQUIVO_VERIFICADO);
    let (mut arquivo, _) = os_impl::abrir_arquivo_com_guarda(&caminho, true)?;
    let mut texto = String::new();
    arquivo
        .read_to_string(&mut texto)
        .map_err(|e| format!("falha ao ler '{}': {e}", caminho.display()))?;
    serde_json::from_str::<Verificado>(&texto)
        .map_err(|e| format!("verificado.json inválido em '{}': {e}", caminho.display()))
}

fn calcular_sha256_pelo_handle(
    arquivo: &mut File,
    caminho: &Path,
) -> Result<(String, u64), String> {
    #[cfg(test)]
    registrar_recalculo_teste(caminho);

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;

    loop {
        match arquivo.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(format!(
                    "falha ao ler '{}' pelo handle: {e}",
                    caminho.display()
                ));
            }
        }
    }

    Ok((para_hex(&hasher.finalize()), total))
}

/// Abre `claude.exe` com share somente-leitura, recusa reparse points, confere versão
/// anunciada e valida o SHA-256 pelo handle contra `verificado.json` (com cache em memória).
pub fn abrir_conferido(pastas: &Pastas, versao: &str) -> Result<ExeConferido, String> {
    if versao.is_empty() || versao != versao.trim() {
        return Err(format!("versão do Claude inválida: '{versao}'"));
    }
    let dir = pasta_da_versao(pastas, versao)?;

    if let Some(anunciada) = versao_anunciada() {
        if anunciada != versao {
            return Err(format!(
                "versão do Claude '{versao}' difere da versão anunciada pelo servidor ('{anunciada}')"
            ));
        }
    }

    os_impl::verificar_diretorio_sem_reparse(&pastas.claude)?;
    os_impl::verificar_diretorio_sem_reparse(&dir)?;

    let exe = dir.join(NOME_BINARIO);
    let (mut guarda, identidade) = os_impl::abrir_arquivo_com_guarda(&exe, false)?;
    if identidade.tamanho == 0 {
        return Err(format!("executável '{}' está vazio", exe.display()));
    }

    let verificado = ler_verificado_conferido(&dir)?;
    let sha256_esperado = verificado.sha256.trim();
    if !sha256_valido(sha256_esperado) {
        return Err(format!(
            "formato de SHA-256 inválido em '{}'",
            dir.join(ARQUIVO_VERIFICADO).display()
        ));
    }
    if verificado.size == 0 || verificado.size != identidade.tamanho {
        return Err(format!(
            "tamanho de '{}' ({} bytes) difere de verificado.json ({} bytes)",
            exe.display(),
            identidade.tamanho,
            verificado.size
        ));
    }

    let hash_em_cache = {
        let cache = cache_exe().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(&exe)
            .filter(|entrada| entrada.identidade == identidade)
            .map(|entrada| entrada.sha256.clone())
    };

    if let Some(hash_cache) = hash_em_cache {
        if !hash_cache.eq_ignore_ascii_case(sha256_esperado) {
            return Err(format!(
                "checksum SHA-256 em cache de '{}' não confere com verificado.json",
                exe.display()
            ));
        }
        return Ok(ExeConferido {
            caminho: exe,
            _guarda: guarda,
        });
    }

    let (sha256_calculado, bytes_lidos) = calcular_sha256_pelo_handle(&mut guarda, &exe)?;
    if bytes_lidos != identidade.tamanho {
        return Err(format!(
            "leitura de '{}' divergiu do tamanho esperado ({bytes_lidos} != {})",
            exe.display(),
            identidade.tamanho
        ));
    }

    if !sha256_calculado.eq_ignore_ascii_case(sha256_esperado) {
        let mut cache = cache_exe().lock().unwrap_or_else(|e| e.into_inner());
        cache.remove(&exe);
        return Err(format!(
            "checksum SHA-256 de '{}' não confere com verificado.json (esperado {sha256_esperado}, obtido {sha256_calculado})",
            exe.display()
        ));
    }

    {
        let mut cache = cache_exe().lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(
            exe.clone(),
            EntradaCacheExe {
                identidade,
                sha256: sha256_calculado,
            },
        );
    }

    Ok(ExeConferido {
        caminho: exe,
        _guarda: guarda,
    })
}

#[cfg(windows)]
mod os_impl {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK,
    };

    use super::IdentidadeArquivo;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;

    pub fn verificar_diretorio_sem_reparse(caminho: &Path) -> Result<(), String> {
        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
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
                "reparse point recusado no diretório '{}'",
                caminho.display()
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || !meta.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        let handle = HANDLE(dir.as_raw_handle());
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|e| {
            format!(
                "falha ao consultar informações do diretório '{}': {e}",
                caminho.display()
            )
        })?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado no diretório '{}'",
                caminho.display()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        Ok(())
    }

    pub fn abrir_arquivo_com_guarda(
        caminho: &Path,
        permitir_escrita_concorrente: bool,
    ) -> Result<(File, IdentidadeArquivo), String> {
        let share = if permitir_escrita_concorrente {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ
        };

        let arquivo = OpenOptions::new()
            .read(true)
            .share_mode(share)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(caminho)
            .map_err(|e| format!("falha ao abrir arquivo '{}': {e}", caminho.display()))?;

        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        let attrs_meta = meta.file_attributes();

        if (attrs_meta & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado em '{}'",
                caminho.display()
            ));
        }
        if (attrs_meta & FILE_ATTRIBUTE_DIRECTORY) != 0 || !meta.is_file() {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
                caminho.display()
            ));
        }

        let handle = HANDLE(arquivo.as_raw_handle());
        let tipo = unsafe { GetFileType(handle) };
        if tipo != FILE_TYPE_DISK {
            return Err(format!(
                "arquivo '{}' não é arquivo em disco",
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
            return Err(format!(
                "reparse point recusado em '{}'",
                caminho.display()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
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

        let tamanho = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        let mtime = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64);
        let indice_arquivo = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);

        Ok((
            arquivo,
            IdentidadeArquivo {
                tamanho,
                mtime,
                volume_serial: info.dwVolumeSerialNumber,
                indice_arquivo,
            },
        ))
    }
}

#[cfg(not(windows))]
mod os_impl {
    use std::fs::File;
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use super::IdentidadeArquivo;

    pub fn verificar_diretorio_sem_reparse(caminho: &Path) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "symlink recusado no diretório '{}'",
                caminho.display()
            ));
        }
        if !meta.file_type().is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }
        Ok(())
    }

    pub fn abrir_arquivo_com_guarda(
        caminho: &Path,
        _permitir_escrita_concorrente: bool,
    ) -> Result<(File, IdentidadeArquivo), String> {
        let lmeta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar arquivo '{}': {e}", caminho.display()))?;
        if lmeta.file_type().is_symlink() {
            return Err(format!("symlink recusado em '{}'", caminho.display()));
        }
        if !lmeta.file_type().is_file() {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
                caminho.display()
            ));
        }

        let arquivo = OpenOptions::new()
            .read(true)
            .open(caminho)
            .map_err(|e| format!("falha ao abrir arquivo '{}': {e}", caminho.display()))?;
        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
                caminho.display()
            ));
        }

        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);

        #[cfg(unix)]
        let (volume_serial, indice_arquivo) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev() as u32, meta.ino())
        };
        #[cfg(not(unix))]
        let (volume_serial, indice_arquivo) = (0u32, 0u64);

        Ok((
            arquivo,
            IdentidadeArquivo {
                tamanho: meta.len(),
                mtime,
                volume_serial,
                indice_arquivo,
            },
        ))
    }
}

/// Verifica sem refazer hash se `claude.exe` e `verificado.json` existem com mesmo tamanho.
pub fn pronto(pastas: &Pastas, versao: &str) -> bool {
    let Ok(dir) = pasta_da_versao(pastas, versao) else {
        return false;
    };
    let exe = dir.join(NOME_BINARIO);
    let Ok(meta) = std::fs::metadata(&exe) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(texto) = std::fs::read_to_string(dir.join(ARQUIVO_VERIFICADO)) else {
        return false;
    };
    let Ok(verificado) = serde_json::from_str::<Verificado>(&texto) else {
        return false;
    };
    !verificado.sha256.trim().is_empty() && verificado.size > 0 && verificado.size == meta.len()
}

/// Lê `platforms["win32-x64"]` do JSON do manifesto oficial do Claude.
pub fn ler_manifesto_win32(json: &str) -> Result<PlataformaDoManifesto, String> {
    let manifesto: Manifesto =
        serde_json::from_str(json).map_err(|e| format!("manifesto do Claude inválido: {e}"))?;
    let plat = manifesto
        .platforms
        .get(PLATAFORMA_WINDOWS)
        .cloned()
        .ok_or_else(|| format!("manifesto do Claude sem plataforma {PLATAFORMA_WINDOWS}"))?;

    if plat.checksum.trim().is_empty() {
        return Err(format!(
            "manifesto do Claude sem checksum para {PLATAFORMA_WINDOWS}"
        ));
    }
    if plat.size == 0 {
        return Err(format!(
            "manifesto do Claude com tamanho zero para {PLATAFORMA_WINDOWS}"
        ));
    }
    if plat.binary.is_empty()
        || plat.binary.contains(['/', '\\', '\0'])
        || plat.binary == "."
        || plat.binary == ".."
    {
        return Err(format!(
            "nome de binário inválido no manifesto do Claude: '{}'",
            plat.binary
        ));
    }
    Ok(plat)
}

/// Garante que a versão pedida do Claude está baixada, conferida e pronta para uso.
pub fn garantir_versao<'a>(
    motor: &'a Motor,
    versao: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
    let versao_limpa = versao.trim();
    if let Err(motivo) = pasta_da_versao(motor.pastas(), versao_limpa) {
        crate::log_warn!("motor/claude: {motivo}");
        motor
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: None,
                    pronto: false,
                    baixando: false,
                    progresso: None,
                },
                Some(Some(motivo)),
            )
            .await;
        return;
    }

    let coord = motor.claude_coordenador();
    let decisao = coord
        .executar_exclusivo(
            versao_limpa,
            || pronto(motor.pastas(), versao_limpa),
            || async {
                motor
                    .atualizar_claude_e_erro(
                        EstadoDoClaude {
                            versao: Some(versao_limpa.to_string()),
                            pronto: false,
                            baixando: true,
                            progresso: Some(0.0),
                        },
                        Some(None),
                    )
                    .await;

                match baixar_e_verificar(motor, versao_limpa).await {
                    Ok(()) => {
                        coord.limpar_falha(versao_limpa);
                        motor
                            .atualizar_claude_e_erro(
                                EstadoDoClaude {
                                    versao: Some(versao_limpa.to_string()),
                                    pronto: true,
                                    baixando: false,
                                    progresso: None,
                                },
                                Some(None),
                            )
                            .await;
                        limpar_versoes_antigas(motor.pastas(), versao_limpa);
                        crate::log_info!("motor/claude: versão {versao_limpa} pronta");
                    }
                    Err(motivo) => {
                        if let Ok(dir) = pasta_da_versao(motor.pastas(), versao_limpa) {
                            let _ = tokio::fs::remove_file(dir.join(NOME_PARCIAL)).await;
                        }
                        crate::log_warn!(
                            "motor/claude: falha na versão {versao_limpa}: {motivo}"
                        );
                        motor
                            .atualizar_claude_e_erro(
                                EstadoDoClaude {
                                    versao: Some(versao_limpa.to_string()),
                                    pronto: false,
                                    baixando: false,
                                    progresso: None,
                                },
                                Some(Some(motivo)),
                            )
                            .await;

                        if coord.registrar_falha_e_agendar(versao_limpa) {
                            let motor_clone = motor.clone();
                            let versao_clone = versao_limpa.to_string();
                            tokio::spawn(async move {
                                tokio::time::sleep(INTERVALO_NOVA_TENTATIVA).await;
                                let c = motor_clone.claude_coordenador();
                                c.limpar_agendamento_se(&versao_clone);
                                c.limpar_falha(&versao_clone);
                                if c.eh_versao_alvo(&versao_clone)
                                    && !pronto(motor_clone.pastas(), &versao_clone)
                                {
                                    garantir_versao(&motor_clone, &versao_clone).await;
                                }
                            });
                        }
                    }
                }
            },
        )
        .await;

    if matches!(decisao, DecisaoExclusiva::JaPronto) {
        motor
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: Some(versao_limpa.to_string()),
                    pronto: true,
                    baixando: false,
                    progresso: None,
                },
                None,
            )
            .await;
    }
    })
}

async fn baixar_e_verificar(motor: &Motor, versao: &str) -> Result<(), String> {
    let dir = pasta_da_versao(motor.pastas(), versao)?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("falha ao criar pasta da versão {versao}: {e}"))?;

    let parcial = dir.join(NOME_PARCIAL);
    let _ = tokio::fs::remove_file(&parcial).await;

    let resultado = async {
        let cliente = reqwest::Client::builder()
            .connect_timeout(TIMEOUT_CONEXAO)
            .build()
            .map_err(|e| format!("falha ao preparar cliente HTTP: {e}"))?;

        let url_manifesto = format!("{BASE}/{versao}/manifest.json");
        let resp_manifesto = cliente
            .get(&url_manifesto)
            .timeout(TIMEOUT_MANIFESTO)
            .send()
            .await
            .map_err(|e| format!("falha ao baixar manifesto do Claude: {e}"))?;
        if !resp_manifesto.status().is_success() {
            return Err(format!(
                "manifesto do Claude {versao} indisponível (HTTP {})",
                resp_manifesto.status().as_u16()
            ));
        }
        let texto_manifesto = resp_manifesto
            .text()
            .await
            .map_err(|e| format!("falha ao ler manifesto do Claude: {e}"))?;
        let plataforma = ler_manifesto_win32(&texto_manifesto)?;

        let url_binario = format!("{BASE}/{versao}/{PLATAFORMA_WINDOWS}/{}", plataforma.binary);
        let sha256_calculado =
            baixar_streaming_com_hash(&cliente, &url_binario, &parcial, plataforma.size, motor, versao)
                .await?;

        if !sha256_calculado.eq_ignore_ascii_case(plataforma.checksum.trim()) {
            return Err(format!(
                "checksum SHA-256 do Claude não confere (esperado {}, obtido {sha256_calculado})",
                plataforma.checksum.trim()
            ));
        }

        conferir_authenticode(&parcial).await?;

        let exe = dir.join(NOME_BINARIO);
        tokio::fs::rename(&parcial, &exe)
            .await
            .map_err(|e| format!("falha ao mover claude.exe final: {e}"))?;

        let verificado = Verificado {
            sha256: sha256_calculado,
            size: plataforma.size,
        };
        let json_verificado = serde_json::to_string_pretty(&verificado)
            .map_err(|e| format!("falha ao serializar verificado.json: {e}"))?;
        tokio::fs::write(dir.join(ARQUIVO_VERIFICADO), json_verificado)
            .await
            .map_err(|e| format!("falha ao gravar verificado.json: {e}"))?;

        Ok(())
    }
    .await;

    if resultado.is_err() {
        let _ = tokio::fs::remove_file(&parcial).await;
    }
    resultado
}

async fn baixar_streaming_com_hash(
    cliente: &reqwest::Client,
    url: &str,
    destino: &Path,
    tamanho_esperado: u64,
    motor: &Motor,
    versao: &str,
) -> Result<String, String> {
    let resp = cliente
        .get(url)
        .send()
        .await
        .map_err(|e| format!("falha ao iniciar download do Claude: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "download do Claude falhou (HTTP {})",
            resp.status().as_u16()
        ));
    }

    let total_para_progresso = resp.content_length().unwrap_or(tamanho_esperado).max(1);
    let stream = resp.bytes_stream();
    tokio::pin!(stream);
    let mut hasher = Sha256::new();
    let mut baixados: u64 = 0;
    let mut ultimo_progresso = 0.0_f64;
    let mut ultimo_aviso = Instant::now();

    {
        let arquivo = tokio::fs::File::create(destino)
            .await
            .map_err(|e| format!("falha ao criar arquivo parcial do Claude: {e}"))?;
        let mut escritor = BufWriter::with_capacity(256 * 1024, arquivo);

        loop {
            let proximo = tokio::time::timeout(TIMEOUT_PEDACO, stream.next())
                .await
                .map_err(|_| "tempo esgotado durante o download do Claude".to_string())?;
            let Some(item) = proximo else {
                break;
            };
            let pedaco = item.map_err(|e| format!("falha ao ler stream do Claude: {e}"))?;
            hasher.update(&pedaco);
            escritor
                .write_all(&pedaco)
                .await
                .map_err(|e| format!("falha ao gravar arquivo parcial do Claude: {e}"))?;
            baixados += pedaco.len() as u64;

            let progresso = (baixados as f64 / total_para_progresso as f64).clamp(0.0, 1.0);
            if progresso - ultimo_progresso >= 0.01
                || ultimo_aviso.elapsed() >= Duration::from_millis(200)
            {
                ultimo_progresso = progresso;
                ultimo_aviso = Instant::now();
                motor
                    .atualizar_claude_e_erro(
                        EstadoDoClaude {
                            versao: Some(versao.to_string()),
                            pronto: false,
                            baixando: true,
                            progresso: Some(progresso),
                        },
                        None,
                    )
                    .await;
            }
        }

        escritor
            .flush()
            .await
            .map_err(|e| format!("falha ao descarregar arquivo parcial do Claude: {e}"))?;
        escritor
            .shutdown()
            .await
            .map_err(|e| format!("falha ao fechar arquivo parcial do Claude: {e}"))?;
    }

    if baixados != tamanho_esperado {
        return Err(format!(
            "tamanho do Claude baixado ({baixados} bytes) difere do manifesto ({tamanho_esperado} bytes)"
        ));
    }

    let digest = hasher.finalize();
    Ok(para_hex(&digest))
}

fn para_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn escapar_aspas_simples_ps(valor: &str) -> String {
    valor.replace('\'', "''")
}

async fn conferir_authenticode(caminho: &Path) -> Result<(), String> {
    let escapado = escapar_aspas_simples_ps(&caminho.to_string_lossy());
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         $sig = Get-AuthenticodeSignature -LiteralPath '{escapado}'; \
         [pscustomobject]@{{ \
             Status = [string]$sig.Status; \
             Subject = if ($sig.SignerCertificate) {{ [string]$sig.SignerCertificate.Subject }} else {{ $null }} \
         }} | ConvertTo-Json -Compress"
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let saida = tokio::time::timeout(TIMEOUT_AUTHENTICODE, cmd.output())
        .await
        .map_err(|_| "tempo esgotado ao conferir assinatura Authenticode".to_string())?
        .map_err(|e| format!("falha ao executar powershell para conferir assinatura: {e}"))?;

    if !saida.status.success() {
        let stderr = String::from_utf8_lossy(&saida.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "falha ao conferir assinatura Authenticode (código {:?})",
                saida.status.code()
            )
        } else {
            format!("falha ao conferir assinatura Authenticode: {stderr}")
        });
    }

    let stdout = String::from_utf8_lossy(&saida.stdout);
    validar_assinatura_json(&stdout)
}

fn validar_assinatura_json(json: &str) -> Result<(), String> {
    let limpo = json.trim().trim_start_matches('\u{feff}');
    let resp: RespostaAuthenticode = serde_json::from_str(limpo)
        .map_err(|e| format!("saída inválida ao conferir assinatura Authenticode: {e}"))?;

    if resp.status != "Valid" {
        return Err(format!(
            "assinatura Authenticode do Claude inválida: {}",
            resp.status
        ));
    }

    let subject = resp.subject.unwrap_or_default();
    if !subject.contains(ASSINANTE_ESPERADO) {
        return Err(format!(
            "assinatura Authenticode não pertence à {ASSINANTE_ESPERADO} ({subject})"
        ));
    }

    Ok(())
}

fn limpar_versoes_antigas(pastas: &Pastas, versao_atual: &str) {
    let Ok(leitura) = std::fs::read_dir(&pastas.claude) else {
        return;
    };

    let mut prontas: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    let mut outras: Vec<PathBuf> = Vec::new();

    for entrada in leitura.flatten() {
        let caminho = entrada.path();
        if !caminho.is_dir() {
            continue;
        }
        let nome = entrada.file_name().to_string_lossy().into_owned();
        if nome == versao_atual {
            continue;
        }
        if pronto(pastas, &nome) {
            let mtime = std::fs::metadata(caminho.join(ARQUIVO_VERIFICADO))
                .and_then(|m| m.modified())
                .or_else(|_| std::fs::metadata(&caminho).and_then(|m| m.modified()))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            prontas.push((mtime, nome, caminho));
        } else {
            outras.push(caminho);
        }
    }

    // Mantém apenas a versão atual e a anterior mais recente; apaga o restante.
    prontas.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, caminho) in prontas.into_iter().skip(1) {
        outras.push(caminho);
    }

    for caminho in outras {
        if let Err(e) = std::fs::remove_dir_all(&caminho) {
            crate::log_warn!(
                "motor/claude: falha ao remover versão antiga '{}': {e}",
                caminho.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    const MANIFESTO_OFICIAL_EXEMPLO: &str = r#"{
        "version": "2.1.332",
        "platforms": {
            "linux-x64": {
                "binary": "claude",
                "checksum": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "size": 123456
            },
            "win32-x64": {
                "binary": "claude.exe",
                "checksum": "e6652f9170a07df45f1db3e0520f1df0f7b385181ff74f70f49398a67b5fd320",
                "size": 403083424
            }
        }
    }"#;

    fn pastas_de_teste(nome: &str) -> Pastas {
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_claude_teste_{nome}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&raiz);
        let pastas = Pastas::de_base(raiz);
        pastas.criar_todas().expect("criar_todas deve funcionar");
        pastas
    }

    #[test]
    fn ler_manifesto_extrai_checksum_e_size_win32() {
        let plat = ler_manifesto_win32(MANIFESTO_OFICIAL_EXEMPLO)
            .expect("manifesto válido deve ser lido");
        assert_eq!(plat.binary, "claude.exe");
        assert_eq!(
            plat.checksum,
            "e6652f9170a07df45f1db3e0520f1df0f7b385181ff74f70f49398a67b5fd320"
        );
        assert_eq!(plat.size, 403_083_424);
    }

    #[test]
    fn ler_manifesto_sem_win32_x64_retorna_erro() {
        let json = r#"{
            "version": "2.1.332",
            "platforms": {
                "linux-x64": {
                    "binary": "claude",
                    "checksum": "1111",
                    "size": 100
                }
            }
        }"#;
        let erro = ler_manifesto_win32(json).expect_err("esperava erro sem win32-x64");
        assert!(erro.contains("win32-x64"));
    }

    #[test]
    fn pronto_falso_sem_verificado_json_e_verdadeiro_quando_coerente() {
        let pastas = pastas_de_teste("pronto");
        let exe = caminho_do_claude(&pastas, "2.1.332");
        assert_eq!(
            exe,
            pastas.claude.join("2.1.332").join("claude.exe")
        );
        assert!(!pronto(&pastas, "2.1.332"));

        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"binario-teste").unwrap();
        assert!(
            !pronto(&pastas, "2.1.332"),
            "sem verificado.json, pronto() precisa ser false"
        );

        let verificado_errado = Verificado {
            sha256: "abc".into(),
            size: 999,
        };
        std::fs::write(
            exe.parent().unwrap().join("verificado.json"),
            serde_json::to_string(&verificado_errado).unwrap(),
        )
        .unwrap();
        assert!(
            !pronto(&pastas, "2.1.332"),
            "com size divergente, pronto() precisa ser false"
        );

        let verificado_certo = Verificado {
            sha256: "abc".into(),
            size: b"binario-teste".len() as u64,
        };
        std::fs::write(
            exe.parent().unwrap().join("verificado.json"),
            serde_json::to_string(&verificado_certo).unwrap(),
        )
        .unwrap();
        assert!(pronto(&pastas, "2.1.332"));

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn escapar_aspas_simples_dobra_cada_aspa() {
        assert_eq!(
            escapar_aspas_simples_ps(r"C:\Users\O'Connor\claude.exe.parcial"),
            r"C:\Users\O''Connor\claude.exe.parcial"
        );
    }

    #[test]
    fn validar_assinatura_exige_status_valid_e_anthropic() {
        assert!(validar_assinatura_json(
            r#"{"Status":"Valid","Subject":"CN=Anthropic, PBC, O=Anthropic, PBC, L=San Francisco, S=California, C=US"}"#
        )
        .is_ok());

        assert!(validar_assinatura_json(
            r#"{"Status":"NotSigned","Subject":null}"#
        )
        .is_err());

        assert!(validar_assinatura_json(
            r#"{"Status":"Valid","Subject":"CN=Outro Fabricante"}"#
        )
        .is_err());
    }

    #[test]
    fn limpar_versoes_antigas_mantem_atual_e_anterior() {
        let pastas = pastas_de_teste("limpeza");
        for versao in ["2.1.330", "2.1.331", "2.1.332"] {
            let dir = pastas.claude.join(versao);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("claude.exe"), b"ok").unwrap();
            std::fs::write(
                dir.join("verificado.json"),
                r#"{"sha256":"abc","size":2}"#,
            )
            .unwrap();
        }
        std::fs::create_dir_all(pastas.claude.join("2.1.329-quebrada")).unwrap();

        limpar_versoes_antigas(&pastas, "2.1.332");

        assert!(pastas.claude.join("2.1.332").is_dir());
        assert!(pastas.claude.join("2.1.331").is_dir());
        assert!(!pastas.claude.join("2.1.330").exists());
        assert!(!pastas.claude.join("2.1.329-quebrada").exists());

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn duas_chamadas_concorrentes_mesma_versao_nao_baixam_duas_vezes() {
        let pastas = Arc::new(pastas_de_teste("concorrente"));
        let coord = Arc::new(CoordenadorDeDownload::default());
        let downloads = Arc::new(AtomicUsize::new(0));

        let c1 = coord.clone();
        let p1 = pastas.clone();
        let d1 = downloads.clone();

        let c2 = coord.clone();
        let p2 = pastas.clone();
        let d2 = downloads.clone();

        let t1 = tokio::spawn(async move {
            c1.executar_exclusivo(
                "2.1.332",
                || pronto(&p1, "2.1.332"),
                || async {
                    d1.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let dir = p1.claude.join("2.1.332");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("claude.exe"), b"ok").unwrap();
                    std::fs::write(dir.join("verificado.json"), r#"{"sha256":"abc","size":2}"#)
                        .unwrap();
                },
            )
            .await
        });

        let t2 = tokio::spawn(async move {
            c2.executar_exclusivo(
                "2.1.332",
                || pronto(&p2, "2.1.332"),
                || async {
                    d2.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
        });

        let (r1, r2) = tokio::join!(t1, t2);
        let executou_1 = matches!(r1.unwrap(), DecisaoExclusiva::Executado);
        let executou_2 = matches!(r2.unwrap(), DecisaoExclusiva::Executado);
        assert!(executou_1 ^ executou_2, "apenas uma chamada deve baixar");
        assert_eq!(downloads.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    static TRAVA_VERSAO_TESTE: Mutex<()> = Mutex::new(());

    struct GuardaVersaoAnunciada {
        _trava: std::sync::MutexGuard<'static, ()>,
    }

    impl GuardaVersaoAnunciada {
        fn nova() -> Self {
            let trava = TRAVA_VERSAO_TESTE
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            definir_versao_anunciada(None);
            Self { _trava: trava }
        }
    }

    impl Drop for GuardaVersaoAnunciada {
        fn drop(&mut self) {
            definir_versao_anunciada(None);
        }
    }

    fn gravar_claude_conferivel(pastas: &Pastas, versao: &str, conteudo: &[u8]) -> PathBuf {
        let dir = pastas.claude.join(versao);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(NOME_BINARIO);
        std::fs::write(&exe, conteudo).unwrap();

        let digest = Sha256::digest(conteudo);
        let verificado = Verificado {
            sha256: para_hex(&digest),
            size: conteudo.len() as u64,
        };
        std::fs::write(
            dir.join(ARQUIVO_VERIFICADO),
            serde_json::to_string(&verificado).unwrap(),
        )
        .unwrap();
        exe
    }

    #[test]
    fn abrir_conferido_recusa_arquivo_trocado_com_mesmo_tamanho() {
        let _v = GuardaVersaoAnunciada::nova();
        let pastas = pastas_de_teste("trocado_mesmo_tamanho");
        let exe = gravar_claude_conferivel(&pastas, "2.1.332", b"binario-original-001");

        // 1) Troca antes de existir cache, mantendo o mesmo tamanho.
        std::fs::write(&exe, b"binario-adulterado-1").unwrap();
        assert_eq!(b"binario-original-001".len(), b"binario-adulterado-1".len());
        let erro = abrir_conferido(&pastas, "2.1.332")
            .expect_err("arquivo adulterado do mesmo tamanho deve ser recusado");
        assert!(erro.contains("SHA-256"));

        // 2) Regrava conteúdo válido, popula o cache, e depois troca mantendo tamanho.
        let exe = gravar_claude_conferivel(&pastas, "2.1.332", b"binario-original-002");
        let guarda = abrir_conferido(&pastas, "2.1.332")
            .expect("abertura válida após restauração deve funcionar");
        drop(guarda);

        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(&exe, b"binario-adulterado-2").unwrap();
        assert_eq!(b"binario-original-002".len(), b"binario-adulterado-2".len());
        let erro_apos_cache = abrir_conferido(&pastas, "2.1.332")
            .expect_err("arquivo trocado após cache deve ser recalculado e recusado");
        assert!(erro_apos_cache.contains("SHA-256"));

        // 3) Formato inválido de SHA-256 em verificado.json também é recusado.
        std::fs::write(
            exe.parent().unwrap().join(ARQUIVO_VERIFICADO),
            serde_json::to_string(&Verificado {
                sha256: "abc".into(),
                size: b"binario-adulterado-2".len() as u64,
            })
            .unwrap(),
        )
        .unwrap();
        let erro_formato = abrir_conferido(&pastas, "2.1.332")
            .expect_err("verificado.json com sha256 fora do formato esperado deve ser recusado");
        assert!(erro_formato.contains("formato"));

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn abrir_conferido_recusa_versao_nao_anunciada() {
        let _v = GuardaVersaoAnunciada::nova();
        let pastas = pastas_de_teste("versao_anunciada");
        gravar_claude_conferivel(&pastas, "2.1.331", b"versao-antiga");
        gravar_claude_conferivel(&pastas, "2.1.332", b"versao-atual");

        definir_versao_anunciada(Some("2.1.332"));
        assert_eq!(versao_anunciada().as_deref(), Some("2.1.332"));

        let erro = abrir_conferido(&pastas, "2.1.331")
            .expect_err("versão diferente da anunciada deve ser recusada");
        assert!(erro.contains("2.1.331") && erro.contains("2.1.332"));

        let ok = abrir_conferido(&pastas, "2.1.332")
            .expect("versão igual à anunciada deve ser aceita");
        drop(ok);

        definir_versao_anunciada(None);
        assert_eq!(versao_anunciada(), None);
        abrir_conferido(&pastas, "2.1.331")
            .expect("sem versão anunciada, versão válida em disco é aceita");

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn abrir_conferido_segunda_abertura_usa_cache() {
        let _v = GuardaVersaoAnunciada::nova();
        let pastas = pastas_de_teste("cache_abertura");
        let exe = gravar_claude_conferivel(&pastas, "2.1.332", b"conteudo-cache-v1");

        let primeira = abrir_conferido(&pastas, "2.1.332").expect("primeira abertura");
        assert_eq!(contagem_recalculos_para_teste(&exe), 1);

        let segunda = abrir_conferido(&pastas, "2.1.332")
            .expect("segunda abertura concorrente deve usar cache");
        assert_eq!(
            contagem_recalculos_para_teste(&exe),
            1,
            "segunda abertura não deve recalcular SHA-256"
        );

        drop(segunda);
        drop(primeira);

        std::thread::sleep(Duration::from_millis(30));
        gravar_claude_conferivel(&pastas, "2.1.332", b"conteudo-cache-v2-novo");
        let terceira = abrir_conferido(&pastas, "2.1.332")
            .expect("abertura após atualização legítima deve recalcular e aceitar");
        assert_eq!(contagem_recalculos_para_teste(&exe), 2);
        drop(terceira);

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn abrir_conferido_bloqueia_escrita_e_exclusao_enquanto_guarda_vive() {
        let _v = GuardaVersaoAnunciada::nova();
        let pastas = pastas_de_teste("guarda_bloqueio");
        let exe = gravar_claude_conferivel(&pastas, "2.1.332", b"executavel-protegido");

        let guarda = abrir_conferido(&pastas, "2.1.332").expect("abertura com guarda");
        assert_eq!(guarda.caminho(), exe.as_path());
        assert_eq!(guarda.caminho, exe);

        #[cfg(windows)]
        {
            assert!(
                OpenOptions::new().write(true).open(&exe).is_err(),
                "escrita deve falhar enquanto a guarda vive"
            );
            assert!(
                std::fs::remove_file(&exe).is_err(),
                "exclusão deve falhar enquanto a guarda vive"
            );
            assert!(
                std::fs::rename(&exe, exe.with_extension("old")).is_err(),
                "renomeação deve falhar enquanto a guarda vive"
            );
            assert!(
                OpenOptions::new().read(true).open(&exe).is_ok(),
                "leitura concorrente deve permanecer permitida"
            );
        }

        drop(guarda);

        assert!(
            OpenOptions::new().write(true).open(&exe).is_ok(),
            "escrita deve voltar a funcionar após soltar a guarda"
        );
        assert!(
            std::fs::remove_file(&exe).is_ok(),
            "exclusão deve voltar a funcionar após soltar a guarda"
        );

        let _ = std::fs::remove_dir_all(&pastas.base);
    }
}
