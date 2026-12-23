//! Download, verificação criptográfica/Authenticode e extração segura do PowerShell 7 portátil.
//!
//! Mantém sob `<base>/terminal/<VERSAO>/` o `pwsh.exe` oficial na versão fixa compatível com
//! o `gancho.dll` (`DOTNET_STARTUP_HOOKS`) e registra `verificado.json` com versão, hash e tamanho
//! de ambos os arquivos.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::future::Future;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::time::Instant;
use zip::ZipArchive;

use super::pastas::{self, Pastas};

/// Versão fixa do PowerShell 7 portátil compatível com o `gancho.dll`.
pub const VERSAO: &str = "7.6.11";

/// URL oficial do pacote zip portátil do PowerShell 7.6.11 (Windows x64).
pub const URL: &str =
    "https://github.com/PowerShell/PowerShell/releases/download/v7.6.11/PowerShell-7.6.11-win-x64.zip";

/// SHA-256 esperado do pacote zip oficial `PowerShell-7.6.11-win-x64.zip`.
pub const SHA256: &str =
    "6be9b24d7675e053209e4c7a388f01524d95c8eb083523b45ee40523d91a463a";

const NOME_PASTA_TERMINAL: &str = "terminal";
const NOME_BINARIO: &str = "pwsh.exe";
const NOME_PWSH_DLL: &str = "pwsh.dll";
const NOME_SMA_DLL: &str = "System.Management.Automation.dll";
const NOME_GANCHO: &str = "gancho.dll";
const ARQUIVOS_HASH_OBRIGATORIO: [&str; 4] =
    [NOME_BINARIO, NOME_PWSH_DLL, NOME_SMA_DLL, NOME_GANCHO];
const NOME_PARCIAL: &str = "PowerShell-7.6.11-win-x64.zip.parcial";
const ARQUIVO_VERIFICADO: &str = "verificado.json";
const ASSINANTE_ESPERADO: &str = "Microsoft Corporation";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const TETO_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
const TETO_EXTRAIDO_BYTES: u64 = 600 * 1024 * 1024;
const ESPACO_MINIMO_LIVRE_BYTES: u64 = 1536 * 1024 * 1024;
const TAMANHO_BUFFER_LEITURA: usize = 64 * 1024;

const INTERVALOS_NOVA_TENTATIVA_SEG: [u64; 4] = [60, 5 * 60, 15 * 60, 30 * 60];
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_PEDACO: Duration = Duration::from_secs(60);
const TIMEOUT_AUTHENTICODE: Duration = Duration::from_secs(30);

const WIN32_ERROR_ACCESS_DENIED: i32 = 5;
const WIN32_ERROR_HANDLE_DISK_FULL: i32 = 39;
const WIN32_ERROR_DISK_FULL: i32 = 112;
const WIN32_ERROR_VIRUS_INFECTED: i32 = 225;
const WIN32_ERROR_VIRUS_DELETED: i32 = 226;

const GANCHO_EMBUTIDO: &[u8] = include_bytes!("../../recursos/gancho/gancho.dll");

static CONTADOR_TEMP: AtomicU64 = AtomicU64::new(1);
static COORDENADOR_GLOBAL: OnceLock<Coordenador> = OnceLock::new();
static CACHE_ARQUIVOS: OnceLock<Mutex<HashMap<PathBuf, EntradaCacheArquivo>>> = OnceLock::new();

#[cfg(test)]
static RECALCULOS_TESTE: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();

#[cfg(test)]
static TRAVA_GLOBAL_TESTE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ArquivoVerificado {
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Verificado {
    versao: String,
    pwsh: ArquivoVerificado,
    gancho: ArquivoVerificado,
    #[serde(default)]
    arquivos: BTreeMap<String, ArquivoVerificado>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentidadeArquivo {
    tamanho: u64,
    mtime: u64,
    volume_serial: u32,
    indice_arquivo: u64,
}

#[derive(Debug, Clone)]
struct EntradaCacheArquivo {
    identidade: IdentidadeArquivo,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RespostaAuthenticode {
    status: String,
    subject: Option<String>,
}

#[derive(Default)]
struct EstadoCoordenador {
    falhas_consecutivas: u32,
    proxima_tentativa_em: Option<Instant>,
    ultimo_erro: Option<String>,
    retentativa_ativa: bool,
    geracao: u64,
    cancelar_tx: Option<watch::Sender<bool>>,
}

struct CoordenadorInterno {
    trava: AsyncMutex<()>,
    estado: Mutex<EstadoCoordenador>,
    pronto_tx: watch::Sender<bool>,
    intervalos_base: Vec<Duration>,
    usar_jitter: bool,
}

/// Serializa instalações do terminal, espaça novas tentativas com backoff e expõe sinalização de pronto.
#[derive(Clone)]
struct Coordenador {
    inner: Arc<CoordenadorInterno>,
}

struct GuardaFimRetentativa {
    inner: Arc<CoordenadorInterno>,
    geracao: u64,
}

impl Drop for GuardaFimRetentativa {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.estado.lock() {
            if st.geracao == self.geracao {
                st.retentativa_ativa = false;
                st.cancelar_tx = None;
            }
        }
    }
}

fn intervalos_padrao() -> Vec<Duration> {
    INTERVALOS_NOVA_TENTATIVA_SEG
        .iter()
        .copied()
        .map(Duration::from_secs)
        .collect()
}

fn intervalo_base_para_falha(intervalos: &[Duration], falhas_consecutivas: u32) -> Duration {
    if intervalos.is_empty() {
        return Duration::from_secs(INTERVALOS_NOVA_TENTATIVA_SEG[0]);
    }
    let indice = (falhas_consecutivas.saturating_sub(1) as usize).min(intervalos.len() - 1);
    intervalos[indice]
}

fn misturar_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn aplicar_jitter(base: Duration, semente: u64) -> Duration {
    let ms = base.as_millis();
    if ms == 0 {
        return base;
    }
    let fator = 900_u128 + (misturar_u64(semente) % 201) as u128;
    let ajustado_ms = ((ms * fator) / 1000).max(1);
    Duration::from_millis(u64::try_from(ajustado_ms).unwrap_or(u64::MAX))
}

fn nova_semente_jitter() -> u64 {
    let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ seq.wrapping_mul(0x517c_c1b7_2722_0a95) ^ (std::process::id() as u64)
}

async fn esperar_cancelamento(cancelar_rx: &mut watch::Receiver<bool>) {
    if *cancelar_rx.borrow() {
        return;
    }
    while cancelar_rx.changed().await.is_ok() {
        if *cancelar_rx.borrow() {
            return;
        }
    }
}

impl CoordenadorInterno {
    fn calcular_espera(&self, falhas_consecutivas: u32) -> Duration {
        let base = intervalo_base_para_falha(&self.intervalos_base, falhas_consecutivas);
        if self.usar_jitter {
            aplicar_jitter(base, nova_semente_jitter())
        } else {
            base
        }
    }

    fn geracao_atual(&self) -> u64 {
        self.estado
            .lock()
            .map(|st| st.geracao)
            .unwrap_or(u64::MAX)
    }

    fn marcar_pronto(&self, pronto: bool) {
        self.pronto_tx.send_if_modified(|atual| {
            if *atual == pronto {
                false
            } else {
                *atual = pronto;
                true
            }
        });
    }

    fn registrar_sucesso(&self, geracao_esperada: u64) -> bool {
        let mut st = self.estado.lock().unwrap_or_else(|e| e.into_inner());
        if st.geracao != geracao_esperada {
            return false;
        }
        st.falhas_consecutivas = 0;
        st.proxima_tentativa_em = None;
        st.ultimo_erro = None;
        st.retentativa_ativa = false;
        if let Some(tx) = st.cancelar_tx.take() {
            let _ = tx.send(true);
        }
        drop(st);
        self.marcar_pronto(true);
        true
    }
}

impl Coordenador {
    fn new_com_politica(intervalos_base: Vec<Duration>, usar_jitter: bool) -> Self {
        let (pronto_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(CoordenadorInterno {
                trava: AsyncMutex::new(()),
                estado: Mutex::new(EstadoCoordenador::default()),
                pronto_tx,
                intervalos_base,
                usar_jitter,
            }),
        }
    }

    fn ficou_pronto(&self) -> watch::Receiver<bool> {
        self.inner.pronto_tx.subscribe()
    }

    fn ultimo_erro(&self) -> Option<String> {
        self.inner
            .estado
            .lock()
            .ok()
            .and_then(|st| st.ultimo_erro.clone())
    }

    fn cancelar(&self) {
        let mut st = self.inner.estado.lock().unwrap_or_else(|e| e.into_inner());
        st.geracao = st.geracao.wrapping_add(1);
        st.retentativa_ativa = false;
        st.proxima_tentativa_em = None;
        st.falhas_consecutivas = 0;
        if let Some(tx) = st.cancelar_tx.take() {
            let _ = tx.send(true);
        }
    }

    fn em_espera_de_falha(&self) -> Option<String> {
        let Ok(st) = self.inner.estado.lock() else {
            return None;
        };
        if st.retentativa_ativa {
            let motivo = st
                .ultimo_erro
                .as_deref()
                .unwrap_or("tentativa em andamento");
            return Some(format!(
                "aguardando intervalo para nova tentativa do terminal: {motivo}"
            ));
        }
        match (st.proxima_tentativa_em, &st.ultimo_erro) {
            (Some(instante), Some(motivo)) if instante > Instant::now() => Some(format!(
                "aguardando intervalo para nova tentativa do terminal: {motivo}"
            )),
            _ => None,
        }
    }

    async fn garantir_com<P, A, Fut>(&self, ja_pronto: P, acao: A) -> Result<(), String>
    where
        P: Fn() -> bool + Send + Sync + 'static,
        A: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let ja_pronto = Arc::new(ja_pronto);
        let acao = Arc::new(acao);

        let _guarda = self.inner.trava.lock().await;
        let geracao_inicial = self.inner.geracao_atual();

        if ja_pronto() {
            self.inner.registrar_sucesso(geracao_inicial);
            return Ok(());
        }

        self.inner.marcar_pronto(false);

        if let Some(motivo) = self.em_espera_de_falha() {
            return Err(motivo);
        }

        let mut cancelar_rx = {
            let mut st = self.inner.estado.lock().unwrap_or_else(|e| e.into_inner());
            if st.geracao != geracao_inicial {
                return Err("instalação do terminal cancelada".into());
            }
            let (tx, rx) = watch::channel(false);
            if let Some(anterior) = st.cancelar_tx.replace(tx) {
                let _ = anterior.send(true);
            }
            rx
        };

        let resultado = tokio::select! {
            biased;
            _ = esperar_cancelamento(&mut cancelar_rx) => {
                return Err("instalação do terminal cancelada".into());
            }
            res = acao() => res,
        };

        match resultado {
            Ok(()) => {
                if !self.inner.registrar_sucesso(geracao_inicial) {
                    return Err("instalação do terminal cancelada".into());
                }
                Ok(())
            }
            Err(motivo) => {
                let spawn_info = {
                    let mut st = self.inner.estado.lock().unwrap_or_else(|e| e.into_inner());
                    if st.geracao != geracao_inicial || *cancelar_rx.borrow() {
                        return Err("instalação do terminal cancelada".into());
                    }
                    st.falhas_consecutivas = st.falhas_consecutivas.saturating_add(1);
                    st.ultimo_erro = Some(motivo.clone());
                    let espera = self.inner.calcular_espera(st.falhas_consecutivas);
                    st.proxima_tentativa_em = Some(Instant::now() + espera);
                    if !st.retentativa_ativa {
                        st.retentativa_ativa = true;
                        let (retry_tx, retry_rx) = watch::channel(false);
                        st.cancelar_tx = Some(retry_tx);
                        Some((st.geracao, retry_rx))
                    } else {
                        None
                    }
                };

                if let Some((geracao_loop, mut retry_rx)) = spawn_info {
                    let inner_clone = self.inner.clone();
                    let ja_pronto_clone = ja_pronto.clone();
                    let acao_clone = acao.clone();
                    tokio::spawn(async move {
                        let _guarda_fim = GuardaFimRetentativa {
                            inner: inner_clone.clone(),
                            geracao: geracao_loop,
                        };

                        loop {
                            let espera = {
                                let st = inner_clone
                                    .estado
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if !st.retentativa_ativa || st.geracao != geracao_loop {
                                    break;
                                }
                                match st.proxima_tentativa_em {
                                    Some(alvo) => alvo.saturating_duration_since(Instant::now()),
                                    None => inner_clone
                                        .calcular_espera(st.falhas_consecutivas.max(1)),
                                }
                            };

                            tokio::select! {
                                biased;
                                _ = esperar_cancelamento(&mut retry_rx) => break,
                                _ = tokio::time::sleep(espera) => {}
                            }

                            if *retry_rx.borrow() || inner_clone.geracao_atual() != geracao_loop {
                                break;
                            }

                            let _trava = inner_clone.trava.lock().await;
                            if *retry_rx.borrow() || inner_clone.geracao_atual() != geracao_loop {
                                break;
                            }
                            if ja_pronto_clone() {
                                inner_clone.registrar_sucesso(geracao_loop);
                                break;
                            }

                            let res = tokio::select! {
                                biased;
                                _ = esperar_cancelamento(&mut retry_rx) => break,
                                r = acao_clone() => r,
                            };

                            match res {
                                Ok(()) => {
                                    inner_clone.registrar_sucesso(geracao_loop);
                                    break;
                                }
                                Err(novo_motivo) => {
                                    if *retry_rx.borrow()
                                        || inner_clone.geracao_atual() != geracao_loop
                                    {
                                        break;
                                    }
                                    let mut st = inner_clone
                                        .estado
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if st.geracao != geracao_loop || !st.retentativa_ativa {
                                        break;
                                    }
                                    st.falhas_consecutivas =
                                        st.falhas_consecutivas.saturating_add(1);
                                    st.ultimo_erro = Some(novo_motivo);
                                    let prox =
                                        inner_clone.calcular_espera(st.falhas_consecutivas);
                                    st.proxima_tentativa_em = Some(Instant::now() + prox);
                                }
                            }
                        }
                    });
                }

                Err(motivo)
            }
        }
    }
}

impl Default for Coordenador {
    fn default() -> Self {
        Self::new_com_politica(intervalos_padrao(), true)
    }
}

fn coordenador() -> &'static Coordenador {
    COORDENADOR_GLOBAL.get_or_init(Coordenador::default)
}

fn cache_arquivos() -> &'static Mutex<HashMap<PathBuf, EntradaCacheArquivo>> {
    CACHE_ARQUIVOS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn invalidar_cache_sob(pasta: &Path) {
    let mut guarda = cache_arquivos().lock().unwrap_or_else(|e| e.into_inner());
    guarda.retain(|caminho, _| !caminho.starts_with(pasta));
}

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

/// Canal reativo que sinaliza `true` quando o terminal PowerShell passa a pronto.
pub fn ficou_pronto() -> watch::Receiver<bool> {
    coordenador().ficou_pronto()
}

/// Último erro legível ocorrido durante o download ou instalação do PowerShell, se houver.
pub fn ultimo_erro() -> Option<String> {
    coordenador().ultimo_erro()
}

/// Cancela tentativas em andamento ou agendadas de instalação do PowerShell.
pub fn cancelar() {
    coordenador().cancelar();
}

fn pasta_raiz(pastas: &Pastas) -> PathBuf {
    pastas.base.join(NOME_PASTA_TERMINAL)
}

/// Pasta da versão fixa do PowerShell 7 (`<base>/terminal/<VERSAO>`).
pub fn pasta(pastas: &Pastas) -> PathBuf {
    pasta_raiz(pastas).join(VERSAO)
}

/// Caminho de `terminal/<VERSAO>/pwsh.exe`.
pub fn caminho_do_pwsh(pastas: &Pastas) -> PathBuf {
    pasta(pastas).join(NOME_BINARIO)
}

/// Caminho de `terminal/<VERSAO>/gancho.dll`.
pub fn caminho_do_gancho(pastas: &Pastas) -> PathBuf {
    pasta(pastas).join(NOME_GANCHO)
}

fn sha256_valido(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn calcular_sha256_pelo_handle(
    arquivo: &mut File,
    caminho: &Path,
) -> Result<(String, u64), String> {
    #[cfg(test)]
    registrar_recalculo_teste(caminho);

    let mut hasher = Sha256::new();
    let mut buf = [0u8; TAMANHO_BUFFER_LEITURA];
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
                return Err(classificar_erro_io(
                    &format!("ler '{}'", caminho.display()),
                    &e,
                    true,
                ));
            }
        }
    }

    Ok((para_hex(&hasher.finalize()), total))
}

fn conferir_hash_com_cache(caminho: &Path, sha256_esperado: &str, size_esperado: u64) -> bool {
    if size_esperado == 0 || !sha256_valido(sha256_esperado) {
        return false;
    }

    let Ok((mut arquivo, identidade)) = os_impl::abrir_arquivo_com_identidade(caminho) else {
        return false;
    };
    if identidade.tamanho != size_esperado {
        return false;
    }

    let hash_em_cache = {
        let cache = cache_arquivos().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(caminho)
            .filter(|entrada| entrada.identidade == identidade)
            .map(|entrada| entrada.sha256.clone())
    };
    if let Some(hash_cache) = hash_em_cache {
        return hash_cache.eq_ignore_ascii_case(sha256_esperado);
    }

    let Ok((sha_calculado, bytes_lidos)) = calcular_sha256_pelo_handle(&mut arquivo, caminho) else {
        return false;
    };
    if bytes_lidos != identidade.tamanho {
        return false;
    }

    if !sha_calculado.eq_ignore_ascii_case(sha256_esperado) {
        let mut cache = cache_arquivos().lock().unwrap_or_else(|e| e.into_inner());
        cache.remove(caminho);
        return false;
    }

    let mut cache = cache_arquivos().lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        caminho.to_path_buf(),
        EntradaCacheArquivo {
            identidade,
            sha256: sha_calculado,
        },
    );
    true
}

/// Confere `verificado.json`, os tamanhos de todos os `.exe`/`.dll` extraídos e o SHA-256
/// (com cache por identidade) de `pwsh.exe`, `pwsh.dll`, `System.Management.Automation.dll` e `gancho.dll`.
pub fn pronto(pastas: &Pastas) -> bool {
    let raiz = pasta_raiz(pastas);
    let dir = pasta(pastas);
    if os_impl::verificar_diretorio_sem_reparse(&raiz).is_err()
        || os_impl::verificar_diretorio_sem_reparse(&dir).is_err()
    {
        return false;
    }

    let Ok((mut arq_verificado, _)) =
        os_impl::abrir_arquivo_com_identidade(&dir.join(ARQUIVO_VERIFICADO))
    else {
        return false;
    };
    let mut texto = String::new();
    if arq_verificado.read_to_string(&mut texto).is_err() {
        return false;
    }
    let Ok(verificado) = serde_json::from_str::<Verificado>(&texto) else {
        return false;
    };
    if verificado.versao != VERSAO || verificado.arquivos.is_empty() {
        return false;
    }

    for obrigatorio in ARQUIVOS_HASH_OBRIGATORIO {
        if !verificado.arquivos.contains_key(obrigatorio) {
            return false;
        }
    }

    if verificado.arquivos.get(NOME_BINARIO) != Some(&verificado.pwsh)
        || verificado.arquivos.get(NOME_GANCHO) != Some(&verificado.gancho)
    {
        return false;
    }

    let sha_gancho_embutido = sha256_bytes(GANCHO_EMBUTIDO);
    let tamanho_gancho_embutido = GANCHO_EMBUTIDO.len() as u64;
    if verificado.gancho.size != tamanho_gancho_embutido
        || !verificado
            .gancho
            .sha256
            .eq_ignore_ascii_case(&sha_gancho_embutido)
    {
        return false;
    }

    for (rel, esperado) in &verificado.arquivos {
        if esperado.size == 0 || !sha256_valido(&esperado.sha256) {
            return false;
        }
        let Ok(caminho) = pastas::juntar_seguro(&dir, rel) else {
            return false;
        };
        let Ok(tamanho_disco) = os_impl::verificar_arquivo_regular_sem_reparse(&caminho) else {
            return false;
        };
        if tamanho_disco != esperado.size {
            return false;
        }
    }

    for obrigatorio in ARQUIVOS_HASH_OBRIGATORIO {
        let Some(esperado) = verificado.arquivos.get(obrigatorio) else {
            return false;
        };
        let caminho = dir.join(obrigatorio);
        if !conferir_hash_com_cache(&caminho, &esperado.sha256, esperado.size) {
            return false;
        }
    }

    true
}

/// Garante que o PowerShell 7.6.11 portátil e o `gancho.dll` estão baixados, conferidos e prontos.
pub async fn garantir(pastas: &Pastas) -> Result<(), String> {
    let pastas_pronto = pastas.clone();
    let pastas_acao = pastas.clone();
    coordenador()
        .garantir_com(
            move || pronto(&pastas_pronto),
            move || {
                let p = pastas_acao.clone();
                async move { baixar_e_instalar(&p).await }
            },
        )
        .await
}

fn erro_reqwest_eh_sem_internet(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() {
        return true;
    }
    let mut atual: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = atual {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::TimedOut
                    | ErrorKind::AddrNotAvailable
            ) {
                return true;
            }
            if let Some(code) = io_err.raw_os_error() {
                if matches!(
                    code,
                    10050 | 10051 | 10054 | 10060 | 10061 | 10064 | 10065 | 11001 | 11002
                ) {
                    return true;
                }
            }
        }
        atual = e.source();
    }
    if err.status().is_none() && err.is_request() {
        let msg = err.to_string().to_ascii_lowercase();
        if msg.contains("dns")
            || msg.contains("resolve")
            || msg.contains("network")
            || msg.contains("unreachable")
            || msg.contains("no such host")
        {
            return true;
        }
    }
    false
}

fn classificar_erro_reqwest(erro: &reqwest::Error) -> String {
    if erro_reqwest_eh_sem_internet(erro) {
        format!("Sem internet para baixar o PowerShell: {erro}")
    } else {
        format!("Falha ao baixar o PowerShell: {erro}")
    }
}

fn erro_io_eh_disco_cheio(erro: &std::io::Error) -> bool {
    #[cfg(unix)]
    if matches!(erro.raw_os_error(), Some(28 | 122)) {
        return true;
    }
    matches!(
        erro.raw_os_error(),
        Some(WIN32_ERROR_DISK_FULL | WIN32_ERROR_HANDLE_DISK_FULL)
    )
}

fn erro_io_eh_antivirus(erro: &std::io::Error, contexto_antivirus: bool) -> bool {
    if matches!(
        erro.raw_os_error(),
        Some(WIN32_ERROR_VIRUS_INFECTED | WIN32_ERROR_VIRUS_DELETED)
    ) {
        return true;
    }
    contexto_antivirus
        && (erro.raw_os_error() == Some(WIN32_ERROR_ACCESS_DENIED)
            || erro.kind() == ErrorKind::PermissionDenied)
}

fn classificar_erro_io(acao: &str, erro: &std::io::Error, contexto_antivirus: bool) -> String {
    if erro_io_eh_antivirus(erro, contexto_antivirus) {
        format!("O antivírus bloqueou ao {acao}: {erro}")
    } else if erro_io_eh_disco_cheio(erro) {
        format!("Disco cheio ao {acao}: {erro}")
    } else {
        format!("Falha ao {acao}: {erro}")
    }
}

fn exigir_espaco_livre_com<F>(minimo: u64, obter_disponivel: F) -> Result<(), String>
where
    F: FnOnce() -> Result<u64, String>,
{
    let disponivel = obter_disponivel()?;
    if disponivel < minimo {
        let disp_mb = disponivel as f64 / (1024.0 * 1024.0);
        return Err(format!(
            "Disco cheio: são necessários pelo menos 1,5 GB livres na unidade para baixar o PowerShell (disponível: {disp_mb:.1} MB)"
        ));
    }
    Ok(())
}

fn exigir_espaco_livre(caminho: &Path) -> Result<(), String> {
    exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || {
        os_impl::espaco_livre_na_unidade(caminho)
    })
}

async fn baixar_e_instalar(pastas: &Pastas) -> Result<(), String> {
    let raiz = pasta_raiz(pastas);
    tokio::fs::create_dir_all(&raiz)
        .await
        .map_err(|e| classificar_erro_io("criar pasta do terminal", &e, false))?;

    exigir_espaco_livre(&raiz)?;

    let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
    let parcial = raiz.join(format!(".{NOME_PARCIAL}.{}.{seq}", std::process::id()));
    let _ = tokio::fs::remove_file(&parcial).await;

    let resultado = async {
        super::garantir_criptografia();
        let cliente = reqwest::Client::builder()
            .connect_timeout(TIMEOUT_CONEXAO)
            .build()
            .map_err(|e| format!("falha ao preparar cliente HTTP do terminal: {e}"))?;

        let sha_zip = baixar_streaming_com_hash(&cliente, URL, &parcial, TETO_DOWNLOAD_BYTES).await?;
        if !sha_zip.eq_ignore_ascii_case(SHA256) {
            return Err(format!(
                "SHA-256 do PowerShell {VERSAO} não confere (esperado {SHA256}, obtido {sha_zip})"
            ));
        }

        instalar_de_arquivo_zip(pastas, &parcial, Some(&sha_zip)).await
    }
    .await;

    let _ = tokio::fs::remove_file(&parcial).await;
    if let Err(ref motivo) = resultado {
        crate::log_warn!("motor/terminal: falha na instalação do PowerShell {VERSAO}: {motivo}");
    } else {
        crate::log_info!("motor/terminal: PowerShell {VERSAO} pronto");
    }
    resultado
}

async fn baixar_streaming_com_hash(
    cliente: &reqwest::Client,
    url: &str,
    destino: &Path,
    teto_bytes: u64,
) -> Result<String, String> {
    let resp = cliente
        .get(url)
        .send()
        .await
        .map_err(|e| classificar_erro_reqwest(&e))?;
    if !resp.status().is_success() {
        return Err(format!(
            "download do PowerShell falhou (HTTP {})",
            resp.status().as_u16()
        ));
    }

    if let Some(content_length) = resp.content_length() {
        if content_length > teto_bytes {
            return Err(format!(
                "tamanho anunciado do PowerShell ({content_length} bytes) excede o teto de {teto_bytes} bytes"
            ));
        }
    }

    let stream = resp.bytes_stream();
    tokio::pin!(stream);
    let mut hasher = Sha256::new();
    let mut baixados: u64 = 0;

    {
        let arquivo = tokio::fs::File::create(destino)
            .await
            .map_err(|e| classificar_erro_io("criar arquivo parcial do PowerShell", &e, true))?;
        let mut escritor = BufWriter::with_capacity(256 * 1024, arquivo);

        loop {
            let proximo = tokio::time::timeout(TIMEOUT_PEDACO, stream.next())
                .await
                .map_err(|_| "Sem internet para baixar o PowerShell: tempo esgotado".to_string())?;
            let Some(item) = proximo else {
                break;
            };
            let pedaco = item.map_err(|e| classificar_erro_reqwest(&e))?;
            baixados = baixados
                .checked_add(pedaco.len() as u64)
                .ok_or_else(|| "estouro ao somar bytes baixados do PowerShell".to_string())?;
            if baixados > teto_bytes {
                return Err(format!(
                    "download do PowerShell excedeu o teto de {teto_bytes} bytes"
                ));
            }
            hasher.update(&pedaco);
            escritor
                .write_all(&pedaco)
                .await
                .map_err(|e| classificar_erro_io("gravar arquivo parcial do PowerShell", &e, true))?;
        }

        escritor
            .flush()
            .await
            .map_err(|e| classificar_erro_io("descarregar arquivo parcial do PowerShell", &e, true))?;
        escritor
            .shutdown()
            .await
            .map_err(|e| classificar_erro_io("fechar arquivo parcial do PowerShell", &e, true))?;
    }

    if baixados == 0 {
        return Err("download do PowerShell retornou arquivo vazio".into());
    }

    Ok(para_hex(&hasher.finalize()))
}

async fn instalar_de_arquivo_zip(
    pastas: &Pastas,
    caminho_zip: &Path,
    sha_ja_calculado: Option<&str>,
) -> Result<(), String> {
    instalar_de_arquivo_zip_com(
        pastas,
        caminho_zip,
        SHA256,
        sha_ja_calculado,
        TETO_EXTRAIDO_BYTES,
        |pwsh| async move { conferir_authenticode(&pwsh).await },
    )
    .await
}

async fn instalar_de_arquivo_zip_com<F, Fut>(
    pastas: &Pastas,
    caminho_zip: &Path,
    sha256_esperado: &str,
    sha_ja_calculado: Option<&str>,
    teto_extraido: u64,
    conferir_assinatura: F,
) -> Result<(), String>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let sha_zip = match sha_ja_calculado {
        Some(sha) => sha.to_string(),
        None => {
            let zip_path = caminho_zip.to_path_buf();
            tokio::task::spawn_blocking(move || sha256_arquivo(&zip_path).map(|(h, _)| h))
                .await
                .map_err(|e| format!("falha ao aguardar hash do zip: {e}"))??
        }
    };
    if !sha_zip.eq_ignore_ascii_case(sha256_esperado.trim()) {
        return Err(format!(
            "SHA-256 do pacote do PowerShell não confere (esperado {}, obtido {sha_zip})",
            sha256_esperado.trim()
        ));
    }

    let raiz = pasta_raiz(pastas);
    tokio::fs::create_dir_all(&raiz)
        .await
        .map_err(|e| classificar_erro_io("criar pasta raiz do terminal", &e, false))?;

    let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
    let pasta_temp = raiz.join(format!(".{VERSAO}.tmp-{}-{seq}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&pasta_temp).await;

    let resultado = async {
        tokio::fs::create_dir_all(&pasta_temp)
            .await
            .map_err(|e| classificar_erro_io("criar pasta temporária de extração", &e, false))?;

        let zip_origem = caminho_zip.to_path_buf();
        let destino_extracao = pasta_temp.clone();
        tokio::task::spawn_blocking(move || {
            extrair_zip_seguro(&zip_origem, &destino_extracao, teto_extraido)
        })
        .await
        .map_err(|e| format!("falha ao aguardar extração do zip: {e}"))??;

        for obrigatorio in [NOME_BINARIO, NOME_PWSH_DLL, NOME_SMA_DLL] {
            let arq_temp = pasta_temp.join(obrigatorio);
            let meta = tokio::fs::symlink_metadata(&arq_temp)
                .await
                .map_err(|_| format!("pacote do PowerShell não contém {obrigatorio}"))?;
            if !meta.is_file() {
                return Err(format!("{obrigatorio} extraído não é um arquivo regular"));
            }
        }

        let pwsh_temp = pasta_temp.join(NOME_BINARIO);
        conferir_assinatura(pwsh_temp.clone()).await?;

        let gancho_temp = pasta_temp.join(NOME_GANCHO);
        tokio::fs::write(&gancho_temp, GANCHO_EMBUTIDO)
            .await
            .map_err(|e| classificar_erro_io(&format!("gravar {NOME_GANCHO}"), &e, true))?;

        let pasta_para_hash = pasta_temp.clone();
        let arquivos = tokio::task::spawn_blocking(move || {
            coletar_e_hashear_executaveis_e_dlls(&pasta_para_hash)
        })
        .await
        .map_err(|e| format!("falha ao aguardar hash dos binários do PowerShell: {e}"))??;

        let pwsh = arquivos
            .get(NOME_BINARIO)
            .cloned()
            .ok_or_else(|| format!("pacote do PowerShell não contém {NOME_BINARIO}"))?;
        let gancho = arquivos
            .get(NOME_GANCHO)
            .cloned()
            .ok_or_else(|| format!("falha ao registrar {NOME_GANCHO} em {ARQUIVO_VERIFICADO}"))?;

        let verificado = Verificado {
            versao: VERSAO.to_string(),
            pwsh,
            gancho,
            arquivos,
        };
        let json_verificado = serde_json::to_string_pretty(&verificado)
            .map_err(|e| format!("falha ao serializar {ARQUIVO_VERIFICADO}: {e}"))?;
        tokio::fs::write(pasta_temp.join(ARQUIVO_VERIFICADO), json_verificado)
            .await
            .map_err(|e| classificar_erro_io(&format!("gravar {ARQUIVO_VERIFICADO}"), &e, true))?;

        let pasta_final = pasta(pastas);
        let pasta_final_cache = pasta_final.clone();
        let pasta_temp_swap = pasta_temp.clone();
        let raiz_swap = raiz.clone();
        tokio::task::spawn_blocking(move || {
            renomear_pasta_atomicamente(&pasta_temp_swap, &pasta_final, &raiz_swap, seq)
        })
        .await
        .map_err(|e| format!("falha ao aguardar troca atômica da pasta do terminal: {e}"))??;

        invalidar_cache_sob(&pasta_final_cache);
        limpar_versoes_antigas(pastas);
        Ok(())
    }
    .await;

    if resultado.is_err() {
        let _ = tokio::fs::remove_dir_all(&pasta_temp).await;
    }
    resultado
}

fn eh_exe_ou_dll(caminho: &Path) -> bool {
    caminho
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"))
}

fn caminho_relativo_normalizado(raiz: &Path, caminho: &Path) -> Result<String, String> {
    let rel = caminho.strip_prefix(raiz).map_err(|e| {
        format!(
            "falha ao calcular caminho relativo de '{}': {e}",
            caminho.display()
        )
    })?;
    let mut partes = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(p) => {
                partes.push(p.to_string_lossy().into_owned());
            }
            _ => {
                return Err(format!(
                    "componente inválido no caminho relativo '{}'",
                    rel.display()
                ));
            }
        }
    }
    if partes.is_empty() {
        return Err(format!("caminho relativo vazio para '{}'", caminho.display()));
    }
    Ok(partes.join("/"))
}

fn coletar_e_hashear_executaveis_e_dlls(
    raiz: &Path,
) -> Result<BTreeMap<String, ArquivoVerificado>, String> {
    let mut mapa = BTreeMap::new();
    let mut pilha = vec![raiz.to_path_buf()];

    while let Some(dir) = pilha.pop() {
        let leitura = fs::read_dir(&dir)
            .map_err(|e| classificar_erro_io(&format!("ler pasta '{}'", dir.display()), &e, true))?;
        for entrada in leitura {
            let entrada = entrada
                .map_err(|e| classificar_erro_io("listar arquivos extraídos", &e, true))?;
            let caminho = entrada.path();
            let meta = fs::symlink_metadata(&caminho).map_err(|e| {
                classificar_erro_io(&format!("inspecionar '{}'", caminho.display()), &e, true)
            })?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "symlink inesperado após extração: '{}'",
                    caminho.display()
                ));
            }
            if meta.is_dir() {
                pilha.push(caminho);
            } else if meta.is_file() && eh_exe_ou_dll(&caminho) {
                let (sha256, size) = sha256_arquivo(&caminho)?;
                if size == 0 {
                    return Err(format!(
                        "binário extraído vazio recusado: '{}'",
                        caminho.display()
                    ));
                }
                let rel = caminho_relativo_normalizado(raiz, &caminho)?;
                mapa.insert(rel, ArquivoVerificado { sha256, size });
            }
        }
    }

    Ok(mapa)
}

fn renomear_pasta_atomicamente(
    origem: &Path,
    destino: &Path,
    raiz: &Path,
    seq: u64,
) -> Result<(), String> {
    if !destino.exists() {
        return fs::rename(origem, destino)
            .map_err(|e| classificar_erro_io("mover pasta final do terminal", &e, true));
    }

    let backup = raiz.join(format!(".{VERSAO}.antiga-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&backup);
    fs::rename(destino, &backup)
        .map_err(|e| classificar_erro_io("afastar instalação anterior do terminal", &e, true))?;

    if let Err(erro) = fs::rename(origem, destino) {
        let _ = fs::rename(&backup, destino);
        return Err(classificar_erro_io(
            "mover pasta final do terminal",
            &erro,
            true,
        ));
    }

    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

fn validar_caminho_entrada_zip<'a>(
    nome: &'a str,
    eh_dir: bool,
    eh_symlink: bool,
    unix_mode: Option<u32>,
) -> Result<&'a str, String> {
    if eh_symlink {
        return Err(format!("link simbólico recusado no zip: '{nome}'"));
    }
    if let Some(mode) = unix_mode {
        let tipo = mode & 0o170000;
        if tipo != 0 && tipo != 0o100000 && tipo != 0o040000 {
            return Err(format!(
                "entrada zip com tipo especial recusado ({tipo:#o}): '{nome}'"
            ));
        }
    }
    if nome.is_empty() {
        return Err("entrada zip com nome vazio recusada".into());
    }
    if nome.contains('\0') {
        return Err(format!("entrada zip com byte nulo recusada: '{nome}'"));
    }
    if nome.starts_with('/') || nome.starts_with('\\') {
        return Err(format!("caminho absoluto recusado no zip: '{nome}'"));
    }
    if nome.contains(':') {
        return Err(format!("caractere ':' recusado no zip: '{nome}'"));
    }

    let relativo = if eh_dir {
        nome.trim_end_matches(['/', '\\'])
    } else {
        nome
    };
    if relativo.is_empty() {
        return Err(format!("caminho relativo vazio recusado no zip: '{nome}'"));
    }
    for segmento in relativo.split(['/', '\\']) {
        if segmento.is_empty() {
            return Err(format!("segmento vazio recusado no zip: '{nome}'"));
        }
        if segmento == "." || segmento == ".." {
            return Err(format!("segmento '{segmento}' recusado no zip: '{nome}'"));
        }
    }

    Ok(relativo)
}

fn extrair_zip_seguro(
    caminho_zip: &Path,
    destino: &Path,
    teto_extraido: u64,
) -> Result<(), String> {
    let arquivo_zip = File::open(caminho_zip)
        .map_err(|e| classificar_erro_io("abrir zip do terminal", &e, true))?;
    let mut arquivo = ZipArchive::new(BufReader::new(arquivo_zip))
        .map_err(|e| format!("arquivo zip do terminal inválido: {e}"))?;

    let mut total_extraido: u64 = 0;
    let mut buffer = vec![0u8; TAMANHO_BUFFER_LEITURA];

    for indice in 0..arquivo.len() {
        let mut entrada = arquivo
            .by_index(indice)
            .map_err(|e| format!("falha ao ler entrada {indice} do zip: {e}"))?;

        let eh_dir = entrada.is_dir();
        let eh_symlink = entrada.is_symlink();
        let unix_mode = entrada.unix_mode();
        let tamanho_declarado = entrada.size();
        let nome = entrada.name().to_string();

        let relativo = validar_caminho_entrada_zip(&nome, eh_dir, eh_symlink, unix_mode)?;
        let caminho_saida = pastas::juntar_seguro(destino, relativo)?;

        if eh_dir {
            fs::create_dir_all(&caminho_saida).map_err(|e| {
                classificar_erro_io(
                    &format!("criar diretório '{}' do zip", caminho_saida.display()),
                    &e,
                    false,
                )
            })?;
            continue;
        }

        let soma_prevista = total_extraido
            .checked_add(tamanho_declarado)
            .ok_or_else(|| "estouro ao somar tamanho declarado do zip".to_string())?;
        if soma_prevista > teto_extraido {
            return Err(format!(
                "conteúdo extraído do zip excede o teto de {teto_extraido} bytes"
            ));
        }

        if let Some(pai) = caminho_saida.parent() {
            fs::create_dir_all(pai).map_err(|e| {
                classificar_erro_io(&format!("criar pasta pai '{}'", pai.display()), &e, false)
            })?;
        }

        let mut saida = File::create(&caminho_saida).map_err(|e| {
            classificar_erro_io(
                &format!("criar arquivo '{}' do zip", caminho_saida.display()),
                &e,
                true,
            )
        })?;

        loop {
            let lidos = entrada
                .read(&mut buffer)
                .map_err(|e| format!("falha ao descompactar '{nome}': {e}"))?;
            if lidos == 0 {
                break;
            }
            total_extraido = total_extraido
                .checked_add(lidos as u64)
                .ok_or_else(|| "estouro ao somar bytes extraídos do zip".to_string())?;
            if total_extraido > teto_extraido {
                return Err(format!(
                    "conteúdo extraído do zip excedeu o teto de {teto_extraido} bytes"
                ));
            }
            saida.write_all(&buffer[..lidos]).map_err(|e| {
                classificar_erro_io(
                    &format!("gravar arquivo '{}' do zip", caminho_saida.display()),
                    &e,
                    true,
                )
            })?;
        }

        saida.flush().map_err(|e| {
            classificar_erro_io(
                &format!("descarregar arquivo '{}' do zip", caminho_saida.display()),
                &e,
                true,
            )
        })?;
    }

    Ok(())
}

fn sha256_bytes(dados: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(dados);
    para_hex(&hasher.finalize())
}

fn sha256_arquivo(caminho: &Path) -> Result<(String, u64), String> {
    let arquivo = File::open(caminho).map_err(|e| {
        classificar_erro_io(&format!("abrir '{}' para SHA-256", caminho.display()), &e, true)
    })?;
    let mut leitor = BufReader::new(arquivo);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; TAMANHO_BUFFER_LEITURA];
    let mut total: u64 = 0;

    loop {
        let lidos = leitor.read(&mut buffer).map_err(|e| {
            classificar_erro_io(&format!("ler '{}' para SHA-256", caminho.display()), &e, true)
        })?;
        if lidos == 0 {
            break;
        }
        hasher.update(&buffer[..lidos]);
        total += lidos as u64;
    }

    Ok((para_hex(&hasher.finalize()), total))
}

#[cfg(windows)]
mod os_impl {
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION,
        FILE_TYPE_DISK,
    };

    use super::IdentidadeArquivo;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;

    pub fn espaco_livre_na_unidade(caminho: &Path) -> Result<u64, String> {
        let mut alvo = caminho.to_path_buf();
        while !alvo.exists() {
            let Some(pai) = alvo.parent() else {
                break;
            };
            alvo = pai.to_path_buf();
        }
        let utf16: Vec<u16> = alvo
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut disponivel: u64 = 0;
        unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(utf16.as_ptr()),
                Some(&mut disponivel),
                None,
                None,
            )
        }
        .map_err(|e| format!("falha ao consultar espaço livre em '{}': {e}", alvo.display()))?;
        Ok(disponivel)
    }

    pub fn verificar_diretorio_sem_reparse(caminho: &Path) -> Result<(), String> {
        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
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

    pub fn verificar_arquivo_regular_sem_reparse(caminho: &Path) -> Result<u64, String> {
        let meta = fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar '{}': {e}", caminho.display()))?;
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("reparse point recusado em '{}'", caminho.display()));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 || !meta.is_file() {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
                caminho.display()
            ));
        }
        Ok(meta.len())
    }

    pub fn abrir_arquivo_com_identidade(
        caminho: &Path,
    ) -> Result<(File, IdentidadeArquivo), String> {
        let arquivo = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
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
    use std::fs::{self, File, OpenOptions};
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use super::IdentidadeArquivo;

    pub fn espaco_livre_na_unidade(_caminho: &Path) -> Result<u64, String> {
        Ok(u64::MAX)
    }

    pub fn verificar_diretorio_sem_reparse(caminho: &Path) -> Result<(), String> {
        let meta = fs::symlink_metadata(caminho)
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

    pub fn verificar_arquivo_regular_sem_reparse(caminho: &Path) -> Result<u64, String> {
        let meta = fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar '{}': {e}", caminho.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink recusado em '{}'", caminho.display()));
        }
        if !meta.file_type().is_file() {
            return Err(format!(
                "caminho '{}' não é um arquivo regular",
                caminho.display()
            ));
        }
        Ok(meta.len())
    }

    pub fn abrir_arquivo_com_identidade(
        caminho: &Path,
    ) -> Result<(File, IdentidadeArquivo), String> {
        let lmeta = fs::symlink_metadata(caminho)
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
        .map_err(|_| "tempo esgotado ao conferir assinatura Authenticode do pwsh".to_string())?
        .map_err(|e| format!("falha ao executar powershell para conferir assinatura: {e}"))?;

    if !saida.status.success() {
        let stderr = String::from_utf8_lossy(&saida.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "falha ao conferir assinatura Authenticode do pwsh (código {:?})",
                saida.status.code()
            )
        } else {
            format!("falha ao conferir assinatura Authenticode do pwsh: {stderr}")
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
            "assinatura Authenticode do pwsh inválida: {}",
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

/// Remove versões antigas e sobras temporárias sob `<base>/terminal`, preservando apenas `VERSAO`.
fn limpar_versoes_antigas(pastas: &Pastas) {
    let raiz = pasta_raiz(pastas);
    let Ok(leitura) = fs::read_dir(&raiz) else {
        return;
    };

    for entrada in leitura.flatten() {
        let nome = entrada.file_name().to_string_lossy().into_owned();
        if nome == VERSAO {
            continue;
        }
        let caminho = entrada.path();
        let resultado = if caminho.is_dir() {
            fs::remove_dir_all(&caminho)
        } else {
            fs::remove_file(&caminho)
        };
        if let Err(e) = resultado {
            crate::log_warn!(
                "motor/terminal: falha ao remover versão antiga '{}': {e}",
                caminho.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn pastas_de_teste(nome: &str) -> Pastas {
        let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_terminal_teste_{nome}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&raiz);
        let pastas = Pastas::de_base(raiz);
        pastas.criar_todas().expect("criar_todas deve funcionar");
        pastas
    }

    fn criar_zip_em_arquivo(caminho: &Path, entradas: &[(&str, &[u8])]) {
        let arquivo = File::create(caminho).unwrap();
        let mut writer = ZipWriter::new(arquivo);
        let opcoes = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (nome, dados) in entradas {
            writer.start_file(*nome, opcoes).unwrap();
            writer.write_all(dados).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn constantes_de_versao_url_sha_e_caminhos_estao_fixas() {
        assert_eq!(VERSAO, "7.6.11");
        assert_eq!(
            URL,
            "https://github.com/PowerShell/PowerShell/releases/download/v7.6.11/PowerShell-7.6.11-win-x64.zip"
        );
        assert_eq!(
            SHA256,
            "6be9b24d7675e053209e4c7a388f01524d95c8eb083523b45ee40523d91a463a"
        );
        assert!(!GANCHO_EMBUTIDO.is_empty());

        let pastas = pastas_de_teste("constantes");
        assert_eq!(pasta(&pastas), pastas.base.join("terminal").join("7.6.11"));
        assert_eq!(
            caminho_do_gancho(&pastas),
            pastas
                .base
                .join("terminal")
                .join("7.6.11")
                .join("gancho.dll")
        );
        assert_eq!(
            caminho_do_pwsh(&pastas),
            pastas
                .base
                .join("terminal")
                .join("7.6.11")
                .join("pwsh.exe")
        );

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn zip_com_entrada_ponto_ponto_e_absoluta_sao_recusados() {
        let pastas = pastas_de_teste("zip_traversal");
        let destino = pastas.base.join("extracao");

        for nome_malicioso in [
            "../fora.txt",
            "sub/../../fora.txt",
            "/absoluto.txt",
            "\\absoluto.txt",
            "C:\\absoluto.txt",
            "C:relativo.txt",
            "sub/arq:ads.txt",
        ] {
            let _ = fs::remove_dir_all(&destino);
            fs::create_dir_all(&destino).unwrap();

            let zip_path = pastas.base.join("malicioso.zip");
            criar_zip_em_arquivo(&zip_path, &[(nome_malicioso, b"conteudo")]);

            let erro = extrair_zip_seguro(&zip_path, &destino, TETO_EXTRAIDO_BYTES)
                .expect_err(&format!("entrada '{nome_malicioso}' deveria ser recusada"));
            assert!(!erro.is_empty());
            assert!(!pastas.base.join("fora.txt").exists());
        }

        let _ = fs::remove_dir_all(&destino);
        fs::create_dir_all(&destino).unwrap();
        let zip_symlink = pastas.base.join("symlink.zip");
        {
            let arquivo = File::create(&zip_symlink).unwrap();
            let mut writer = ZipWriter::new(arquivo);
            writer
                .add_symlink("atalho", "pwsh.exe", SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }
        assert!(extrair_zip_seguro(&zip_symlink, &destino, TETO_EXTRAIDO_BYTES).is_err());

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn extrair_zip_recusa_teto_de_tamanho() {
        let pastas = pastas_de_teste("zip_teto");
        let destino = pastas.base.join("extracao");
        fs::create_dir_all(&destino).unwrap();

        let zip_path = pastas.base.join("grande.zip");
        criar_zip_em_arquivo(&zip_path, &[("pwsh.exe", b"0123456789abcdef")]);

        let erro = extrair_zip_seguro(&zip_path, &destino, 8)
            .expect_err("zip acima do teto deveria falhar");
        assert!(erro.contains("teto"));

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn hash_errado_nao_instala_e_nao_deixa_rastro() {
        let pastas = pastas_de_teste("hash_errado");
        let zip_path = pastas.base.join("pwsh.zip");
        criar_zip_em_arquivo(&zip_path, &[("pwsh.exe", b"pwsh-teste")]);

        let erro = instalar_de_arquivo_zip_com(
            &pastas,
            &zip_path,
            "0000000000000000000000000000000000000000000000000000000000000000",
            None,
            TETO_EXTRAIDO_BYTES,
            |_| async { Ok(()) },
        )
        .await
        .expect_err("hash errado precisa falhar");

        assert!(erro.contains("SHA-256"));
        assert!(!pasta(&pastas).exists());
        assert!(!caminho_do_gancho(&pastas).exists());
        assert!(!pronto(&pastas));

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn instalacao_valida_grava_gancho_verificado_e_pronto_rejeita_dll_ou_gancho_adulterado() {
        let pastas = pastas_de_teste("gancho_adulterado");
        let zip_path = pastas.base.join("pwsh_valido.zip");
        criar_zip_em_arquivo(
            &zip_path,
            &[
                ("pwsh.exe", b"pwsh-simulado"),
                ("pwsh.dll", b"pwsh-dll-simulado"),
                ("System.Management.Automation.dll", b"sma-dll-simulado"),
                ("Modules/Extra/helper.dll", b"helper-dll-extra"),
            ],
        );
        let (sha_zip, _) = sha256_arquivo(&zip_path).unwrap();

        let dir_antiga = pasta_raiz(&pastas).join("7.6.10");
        fs::create_dir_all(&dir_antiga).unwrap();
        fs::write(dir_antiga.join("pwsh.exe"), b"antigo").unwrap();

        instalar_de_arquivo_zip_com(
            &pastas,
            &zip_path,
            &sha_zip,
            Some(&sha_zip),
            TETO_EXTRAIDO_BYTES,
            |_| async { Ok(()) },
        )
        .await
        .expect("instalação válida local deve concluir");

        assert!(pronto(&pastas));
        assert!(!dir_antiga.exists(), "versão antiga precisa ser removida");
        assert_eq!(
            fs::read(caminho_do_gancho(&pastas)).unwrap(),
            GANCHO_EMBUTIDO
        );

        let bruto_verificado = fs::read_to_string(pasta(&pastas).join(ARQUIVO_VERIFICADO)).unwrap();
        let v: Verificado = serde_json::from_str(&bruto_verificado).unwrap();
        assert_eq!(v.versao, VERSAO);
        assert_eq!(v.pwsh.size, b"pwsh-simulado".len() as u64);
        assert_eq!(v.gancho.size, GANCHO_EMBUTIDO.len() as u64);
        assert!(v.arquivos.contains_key("pwsh.exe"));
        assert!(v.arquivos.contains_key("pwsh.dll"));
        assert!(v.arquivos.contains_key("System.Management.Automation.dll"));
        assert!(v.arquivos.contains_key("gancho.dll"));
        assert!(v.arquivos.contains_key("Modules/Extra/helper.dll"));

        // Segunda chamada a pronto() usa cache por identidade sem recalcular SHA-256.
        let pwsh_dll = pasta(&pastas).join(NOME_PWSH_DLL);
        let sma_dll = pasta(&pastas).join(NOME_SMA_DLL);
        let rec_antes = contagem_recalculos_para_teste(&pwsh_dll);
        assert!(pronto(&pastas));
        assert_eq!(contagem_recalculos_para_teste(&pwsh_dll), rec_antes);

        // Adulteração do gancho mantendo exatamente o mesmo tamanho precisa invalidar pronto().
        let mut adulterado = fs::read(caminho_do_gancho(&pastas)).unwrap();
        adulterado[0] ^= 0xff;
        std::thread::sleep(Duration::from_millis(30));
        fs::write(caminho_do_gancho(&pastas), &adulterado).unwrap();
        assert!(
            !pronto(&pastas),
            "pronto() deve ser falso quando gancho.dll for adulterado com mesmo tamanho"
        );

        // Restaurando o gancho original, pronto() volta a ser verdadeiro.
        std::thread::sleep(Duration::from_millis(30));
        fs::write(caminho_do_gancho(&pastas), GANCHO_EMBUTIDO).unwrap();
        assert!(pronto(&pastas));

        // Troca de pwsh.dll mantendo o mesmo tamanho derruba pronto().
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&pwsh_dll, b"pwsh-dll-trocada!").unwrap();
        assert_eq!(
            b"pwsh-dll-simulado".len(),
            b"pwsh-dll-trocada!".len()
        );
        assert!(
            !pronto(&pastas),
            "pronto() deve ser falso quando pwsh.dll for trocada com mesmo tamanho"
        );
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&pwsh_dll, b"pwsh-dll-simulado").unwrap();
        assert!(pronto(&pastas));

        // Troca de System.Management.Automation.dll mantendo o mesmo tamanho derruba pronto().
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&sma_dll, b"sma-dll-trocada!").unwrap();
        assert_eq!(b"sma-dll-simulado".len(), b"sma-dll-trocada!".len());
        assert!(
            !pronto(&pastas),
            "pronto() deve ser falso quando System.Management.Automation.dll for trocada"
        );
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&sma_dll, b"sma-dll-simulado").unwrap();
        assert!(pronto(&pastas));

        // DLL auxiliar removida ou com tamanho alterado também derruba pronto().
        let extra_dll = pasta(&pastas).join("Modules").join("Extra").join("helper.dll");
        fs::write(&extra_dll, b"curta").unwrap();
        assert!(!pronto(&pastas));
        fs::remove_file(&extra_dll).unwrap();
        assert!(!pronto(&pastas));

        // Com pronto() == false, garantir_com reinstala e restaura pronto() == true.
        let coord_reinstala = Coordenador::new_com_politica(vec![Duration::from_secs(60)], false);
        let pastas_re = pastas_de_teste("reinstala_dll");
        let zip_re = pastas_re.base.join("pwsh_re.zip");
        criar_zip_em_arquivo(
            &zip_re,
            &[
                ("pwsh.exe", b"pwsh-simulado"),
                ("pwsh.dll", b"pwsh-dll-simulado"),
                ("System.Management.Automation.dll", b"sma-dll-simulado"),
            ],
        );
        let (sha_re, _) = sha256_arquivo(&zip_re).unwrap();
        let pastas_arc = Arc::new(pastas_re);
        let p_check = pastas_arc.clone();
        let p_inst = pastas_arc.clone();
        let z_inst = zip_re.clone();
        let s_inst = sha_re.clone();
        coord_reinstala
            .garantir_com(
                move || pronto(&p_check),
                move || {
                    let p = p_inst.clone();
                    let z = z_inst.clone();
                    let s = s_inst.clone();
                    async move {
                        instalar_de_arquivo_zip_com(
                            &p,
                            &z,
                            &s,
                            Some(&s),
                            TETO_EXTRAIDO_BYTES,
                            |_| async { Ok(()) },
                        )
                        .await
                    }
                },
            )
            .await
            .expect("reinstalação deve restaurar terminal");
        assert!(pronto(&pastas_arc));
        std::thread::sleep(Duration::from_millis(30));
        fs::write(pasta(&pastas_arc).join(NOME_PWSH_DLL), b"pwsh-dll-corromp!").unwrap();
        assert!(!pronto(&pastas_arc));
        let p_check2 = pastas_arc.clone();
        let p_inst2 = pastas_arc.clone();
        coord_reinstala
            .garantir_com(
                move || pronto(&p_check2),
                move || {
                    let p = p_inst2.clone();
                    let z = zip_re.clone();
                    let s = sha_re.clone();
                    async move {
                        instalar_de_arquivo_zip_com(
                            &p,
                            &z,
                            &s,
                            Some(&s),
                            TETO_EXTRAIDO_BYTES,
                            |_| async { Ok(()) },
                        )
                        .await
                    }
                },
            )
            .await
            .expect("garantir_com deve reinstalar quando DLL estiver trocada");
        assert!(pronto(&pastas_arc));

        let _ = fs::remove_dir_all(&pastas_arc.base);
        let _ = fs::remove_dir_all(&pastas.base);
    }

    fn gravar_terminal_valido_em_disco(pastas: &Pastas) {
        let dir = pasta(pastas);
        fs::create_dir_all(&dir).unwrap();
        let pwsh = b"pwsh-idempotente";
        let pwsh_dll = b"pwsh-dll-idempotente";
        let sma_dll = b"sma-dll-idempotente";
        fs::write(dir.join(NOME_BINARIO), pwsh).unwrap();
        fs::write(dir.join(NOME_PWSH_DLL), pwsh_dll).unwrap();
        fs::write(dir.join(NOME_SMA_DLL), sma_dll).unwrap();
        fs::write(dir.join(NOME_GANCHO), GANCHO_EMBUTIDO).unwrap();

        let arquivos = coletar_e_hashear_executaveis_e_dlls(&dir).unwrap();
        let v = Verificado {
            versao: VERSAO.to_string(),
            pwsh: arquivos.get(NOME_BINARIO).unwrap().clone(),
            gancho: arquivos.get(NOME_GANCHO).unwrap().clone(),
            arquivos,
        };
        fs::write(
            dir.join(ARQUIVO_VERIFICADO),
            serde_json::to_string(&v).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn garantir_eh_idempotente_e_coordenador_serializa_com_nova_tentativa_espacada() {
        let _trava_global = TRAVA_GLOBAL_TESTE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cancelar();

        let pastas = Arc::new(pastas_de_teste("idempotencia"));
        gravar_terminal_valido_em_disco(&pastas);
        assert!(pronto(&pastas));

        let mut pronto_rx = ficou_pronto();
        // Como já está pronto, garantir() retorna Ok sem tentar rede e dispara ficou_pronto().
        garantir(&pastas)
            .await
            .expect("garantir deve ser idempotente quando já pronto");
        assert!(*pronto_rx.borrow_and_update());
        assert_eq!(ultimo_erro(), None);

        garantir(&pastas)
            .await
            .expect("segunda chamada a garantir deve continuar idempotente");

        // Coordenador executa uma vez quando duas chamadas concorrem.
        let coord = Coordenador::new_com_politica(vec![Duration::from_secs(60)], false);
        let pastas_ok = Arc::new(pastas_de_teste("concorrente"));
        let execucoes = Arc::new(AtomicUsize::new(0));

        let p1 = pastas_ok.clone();
        let e1 = execucoes.clone();
        let p2 = pastas_ok.clone();
        let e2 = execucoes.clone();

        let (r1, r2) = tokio::join!(
            coord.garantir_com(
                {
                    let p = p1.clone();
                    move || pronto(&p)
                },
                move || {
                    let p = p1.clone();
                    let c = e1.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        gravar_terminal_valido_em_disco(&p);
                        Ok(())
                    }
                },
            ),
            coord.garantir_com(
                {
                    let p = p2.clone();
                    move || pronto(&p)
                },
                move || {
                    let p = p2.clone();
                    let c = e2.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        gravar_terminal_valido_em_disco(&p);
                        Ok(())
                    }
                },
            ),
        );
        assert!(r1.is_ok() && r2.is_ok());
        assert_eq!(execucoes.load(Ordering::SeqCst), 1);

        // Após falha, nova tentativa imediata é bloqueada pela espera espaçada.
        let coord_falha = Coordenador::new_com_politica(vec![Duration::from_secs(300)], false);
        let tentativas = Arc::new(AtomicUsize::new(0));
        let t1 = tentativas.clone();
        let err1 = coord_falha
            .garantir_com(
                || false,
                move || {
                    let t = t1.clone();
                    async move {
                        t.fetch_add(1, Ordering::SeqCst);
                        Err("erro simulado".to_string())
                    }
                },
            )
            .await
            .unwrap_err();
        assert!(err1.contains("erro simulado"));

        let t2 = tentativas.clone();
        let err2 = coord_falha
            .garantir_com(
                || false,
                move || {
                    let t = t2.clone();
                    async move {
                        t.fetch_add(1, Ordering::SeqCst);
                        Err("nao deveria rodar".to_string())
                    }
                },
            )
            .await
            .unwrap_err();
        assert!(err2.contains("aguardando intervalo"));
        assert_eq!(tentativas.load(Ordering::SeqCst), 1);

        coord_falha.cancelar();
        let _ = fs::remove_dir_all(&pastas.base);
        let _ = fs::remove_dir_all(&pastas_ok.base);
    }

    #[tokio::test]
    async fn sequencia_de_espera_backoff_jitter_sinal_e_reinstalacao() {
        let padrao = intervalos_padrao();
        assert_eq!(
            padrao,
            vec![
                Duration::from_secs(60),
                Duration::from_secs(5 * 60),
                Duration::from_secs(15 * 60),
                Duration::from_secs(30 * 60),
            ]
        );
        assert_eq!(intervalo_base_para_falha(&padrao, 1), Duration::from_secs(60));
        assert_eq!(intervalo_base_para_falha(&padrao, 2), Duration::from_secs(300));
        assert_eq!(intervalo_base_para_falha(&padrao, 3), Duration::from_secs(900));
        assert_eq!(intervalo_base_para_falha(&padrao, 4), Duration::from_secs(1800));
        assert_eq!(intervalo_base_para_falha(&padrao, 5), Duration::from_secs(1800));

        let base = Duration::from_secs(60);
        let mut valores = Vec::new();
        for semente in 1..=10 {
            let com_jitter = aplicar_jitter(base, semente);
            assert!(com_jitter >= Duration::from_secs(54));
            assert!(com_jitter <= Duration::from_secs(66));
            valores.push(com_jitter);
        }
        assert!(valores.iter().any(|v| *v != valores[0]));

        // Testa laço real de retentativas (falha 3 vezes, acerta na 4a) e disparo de ficou_pronto().
        let coord = Coordenador::new_com_politica(
            vec![
                Duration::from_millis(20),
                Duration::from_millis(40),
                Duration::from_millis(60),
                Duration::from_millis(80),
            ],
            false,
        );
        let mut pronto_rx = coord.ficou_pronto();
        assert!(!*pronto_rx.borrow());

        let instantes = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let pronto_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inst_c = instantes.clone();
        let flag_c = pronto_flag.clone();
        let flag_p = pronto_flag.clone();

        let res = coord
            .garantir_com(
                move || flag_p.load(Ordering::SeqCst),
                move || {
                    let inst = inst_c.clone();
                    let f = flag_c.clone();
                    async move {
                        let n = {
                            let mut g = inst.lock().unwrap();
                            g.push(Instant::now());
                            g.len()
                        };
                        if n < 4 {
                            Err("Sem internet para baixar o PowerShell: simulado".into())
                        } else {
                            f.store(true, Ordering::SeqCst);
                            Ok(())
                        }
                    }
                },
            )
            .await;
        assert!(res.is_err());
        assert_eq!(
            coord.ultimo_erro().as_deref(),
            Some("Sem internet para baixar o PowerShell: simulado")
        );

        tokio::time::timeout(Duration::from_secs(2), pronto_rx.changed())
            .await
            .expect("ficou_pronto() deve disparar quando retentativa concluir")
            .unwrap();
        assert!(*pronto_rx.borrow());
        assert_eq!(coord.ultimo_erro(), None);

        let marcas = instantes.lock().unwrap().clone();
        assert_eq!(marcas.len(), 4);
        let d1 = marcas[1].duration_since(marcas[0]);
        let d2 = marcas[2].duration_since(marcas[1]);
        let d3 = marcas[3].duration_since(marcas[2]);
        assert!(d1 >= Duration::from_millis(12), "d1={d1:?}");
        assert!(d2 >= Duration::from_millis(28), "d2={d2:?}");
        assert!(d3 >= Duration::from_millis(45), "d3={d3:?}");
    }

    #[tokio::test]
    async fn cancelamento_interrompe_retentativa_pendente_e_mantem_uma_por_vez() {
        let coord = Coordenador::new_com_politica(vec![Duration::from_millis(40)], false);
        let chamadas = Arc::new(AtomicUsize::new(0));
        let c1 = chamadas.clone();

        let _ = coord
            .garantir_com(
                || false,
                move || {
                    let c = c1.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Err("Sem internet para baixar o PowerShell: offline".into())
                    }
                },
            )
            .await;
        assert_eq!(chamadas.load(Ordering::SeqCst), 1);

        coord.cancelar();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            chamadas.load(Ordering::SeqCst),
            1,
            "após cancelar(), nenhuma nova tentativa pode executar"
        );
    }

    #[tokio::test]
    async fn classificacao_de_erros_e_verificacao_de_espaco_livre() {
        let err_virus = std::io::Error::from_raw_os_error(WIN32_ERROR_VIRUS_INFECTED);
        let msg_virus = classificar_erro_io("renomear pasta", &err_virus, true);
        assert!(msg_virus.starts_with("O antivírus bloqueou"), "{msg_virus}");

        let err_acesso = std::io::Error::from_raw_os_error(WIN32_ERROR_ACCESS_DENIED);
        let msg_acesso = classificar_erro_io("abrir arquivo", &err_acesso, true);
        assert!(msg_acesso.starts_with("O antivírus bloqueou"), "{msg_acesso}");

        let err_disco = std::io::Error::from_raw_os_error(WIN32_ERROR_DISK_FULL);
        let msg_disco = classificar_erro_io("gravar arquivo parcial", &err_disco, true);
        assert!(msg_disco.starts_with("Disco cheio"), "{msg_disco}");

        let msg_minimo = exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || Ok(500 * 1024 * 1024))
            .expect_err("abaixo de 1,5 GB precisa falhar");
        assert!(msg_minimo.starts_with("Disco cheio"), "{msg_minimo}");
        assert!(
            exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || Ok(ESPACO_MINIMO_LIVRE_BYTES))
                .is_ok()
        );

        let pastas = pastas_de_teste("espaco_real");
        let livre = os_impl::espaco_livre_na_unidade(&pastas.base)
            .expect("consulta de espaço livre real na unidade deve funcionar");
        assert!(livre > 0);
        let _ = fs::remove_dir_all(&pastas.base);

        // Testa erro de conexão recusada local (sem rede externa) -> "Sem internet para baixar...".
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta = listener.local_addr().unwrap().port();
        drop(listener);
        crate::motor::garantir_criptografia();
        let cliente = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let req_err = cliente
            .get(format!("http://127.0.0.1:{porta}/pwsh.zip"))
            .send()
            .await
            .unwrap_err();
        let msg_net = classificar_erro_reqwest(&req_err);
        assert!(
            msg_net.starts_with("Sem internet para baixar"),
            "mensagem inesperada: {msg_net}"
        );
    }

    #[test]
    fn validar_assinatura_exige_status_valid_e_microsoft_corporation() {
        assert!(validar_assinatura_json(
            r#"{"Status":"Valid","Subject":"CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US"}"#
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
}
