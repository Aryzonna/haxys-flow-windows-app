//! Download e verificação criptográfica/Authenticode do binário oficial do Claude.
//!
//! Mantém sob `<motor>/claude/<versao>/` o `claude.exe` na mesma versão do runner na nuvem e
//! registra `verificado.json` para não recalcular o SHA-256 a cada arranque.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::future::Future;
use std::io::{ErrorKind, Read};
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

const ESPACO_MINIMO_LIVRE_BYTES: u64 = 1536 * 1024 * 1024;
const INTERVALOS_NOVA_TENTATIVA_SEG: [u64; 4] = [60, 5 * 60, 15 * 60, 30 * 60];
const TIMEOUT_MANIFESTO: Duration = Duration::from_secs(30);
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_PEDACO: Duration = Duration::from_secs(60);
const TIMEOUT_AUTHENTICODE: Duration = Duration::from_secs(30);

const WIN32_ERROR_ACCESS_DENIED: i32 = 5;
const WIN32_ERROR_HANDLE_DISK_FULL: i32 = 39;
const WIN32_ERROR_DISK_FULL: i32 = 112;
const WIN32_ERROR_VIRUS_INFECTED: i32 = 225;
const WIN32_ERROR_VIRUS_DELETED: i32 = 226;

static CONTADOR_JITTER: AtomicU64 = AtomicU64::new(1);
static ESTADO_GLOBAL_CLAUDE: OnceLock<EstadoGlobalClaude> = OnceLock::new();

#[cfg(test)]
static TRAVA_GLOBAL_TESTE: Mutex<()> = Mutex::new(());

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

struct EstadoGlobalClaude {
    pronto_tx: watch::Sender<bool>,
    ultimo_erro: Mutex<Option<String>>,
    cancelar_tx: watch::Sender<u64>,
    cancelar_seq: AtomicU64,
}

impl EstadoGlobalClaude {
    fn novo() -> Self {
        let (pronto_tx, _) = watch::channel(false);
        let (cancelar_tx, _) = watch::channel(0u64);
        Self {
            pronto_tx,
            ultimo_erro: Mutex::new(None),
            cancelar_tx,
            cancelar_seq: AtomicU64::new(0),
        }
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

    fn definir_erro(&self, erro: Option<String>) {
        if let Ok(mut g) = self.ultimo_erro.lock() {
            *g = erro;
        }
    }

    fn cancelar(&self) {
        let seq = self.cancelar_seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let _ = self.cancelar_tx.send(seq);
    }

    fn geracao_cancelamento(&self) -> u64 {
        self.cancelar_seq.load(Ordering::SeqCst)
    }

    fn cancelar_rx(&self) -> watch::Receiver<u64> {
        self.cancelar_tx.subscribe()
    }
}

fn estado_global() -> &'static EstadoGlobalClaude {
    ESTADO_GLOBAL_CLAUDE.get_or_init(EstadoGlobalClaude::novo)
}

/// Canal reativo que sinaliza `true` quando a versão alvo do Claude passa a pronta.
pub fn ficou_pronto() -> watch::Receiver<bool> {
    estado_global().pronto_tx.subscribe()
}

/// Último erro legível ocorrido durante o download ou verificação do Claude, se houver.
pub fn ultimo_erro() -> Option<String> {
    estado_global()
        .ultimo_erro
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

/// Cancela tentativas em andamento ou agendadas de download do Claude.
pub fn cancelar() {
    estado_global().cancelar();
}

#[derive(Default)]
struct EstadoTentativas {
    versao_alvo: Option<String>,
    falhas_consecutivas: u32,
    proxima_tentativa_em: Option<Instant>,
    ultimo_erro: Option<String>,
    retentativa_ativa: bool,
    geracao: u64,
    cancelar_tx: Option<watch::Sender<bool>>,
}

struct CoordenadorInterno {
    trava: AsyncMutex<()>,
    tentativas: Mutex<EstadoTentativas>,
    pronto_tx: watch::Sender<bool>,
    intervalos_base: Vec<Duration>,
    usar_jitter: bool,
    vincular_global: bool,
}

/// Serializa downloads e evita laço apertado de tentativas em falhas.
pub(crate) struct CoordenadorDeDownload {
    inner: Arc<CoordenadorInterno>,
}

impl Default for CoordenadorDeDownload {
    fn default() -> Self {
        Self::new_interno(intervalos_padrao(), true, true)
    }
}

struct GuardaFimRetentativa {
    inner: Arc<CoordenadorInterno>,
    geracao: u64,
}

impl Drop for GuardaFimRetentativa {
    fn drop(&mut self) {
        if let Ok(mut g) = self.inner.tentativas.lock() {
            if g.geracao == self.geracao {
                g.retentativa_ativa = false;
                g.cancelar_tx = None;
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
    let seq = CONTADOR_JITTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ seq.wrapping_mul(0x517c_c1b7_2722_0a95) ^ (std::process::id() as u64)
}

async fn esperar_cancelamento_local_ou_global(
    local_rx: &mut watch::Receiver<bool>,
    global_rx: Option<(&mut watch::Receiver<u64>, u64)>,
) {
    if *local_rx.borrow() {
        return;
    }
    match global_rx {
        Some((g_rx, g_inicial)) => {
            if *g_rx.borrow() != g_inicial {
                return;
            }
            loop {
                tokio::select! {
                    res = local_rx.changed() => {
                        match res {
                            Ok(()) if *local_rx.borrow() => return,
                            Ok(()) => {}
                            Err(_) => return,
                        }
                    }
                    res = g_rx.changed() => {
                        match res {
                            Ok(()) if *g_rx.borrow() != g_inicial => return,
                            Ok(()) => {}
                            Err(_) => return,
                        }
                    }
                }
            }
        }
        None => {
            while local_rx.changed().await.is_ok() {
                if *local_rx.borrow() {
                    return;
                }
            }
        }
    }
}

enum DecisaoExclusiva {
    JaPronto,
    EmEspera,
    Cancelado,
    Executado,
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

    fn marcar_pronto(&self, pronto: bool) {
        self.pronto_tx.send_if_modified(|atual| {
            if *atual == pronto {
                false
            } else {
                *atual = pronto;
                true
            }
        });
        if self.vincular_global {
            estado_global().marcar_pronto(pronto);
        }
    }

    fn definir_ultimo_erro(&self, erro: Option<String>) {
        if let Ok(mut g) = self.tentativas.lock() {
            g.ultimo_erro = erro.clone();
        }
        if self.vincular_global {
            estado_global().definir_erro(erro);
        }
    }

    fn eh_versao_alvo_e_geracao(&self, versao: &str, geracao: u64) -> bool {
        self.tentativas
            .lock()
            .map(|g| g.versao_alvo.as_deref() == Some(versao) && g.geracao == geracao)
            .unwrap_or(false)
    }

    fn cancelado(&self, versao: &str, geracao: u64, global_inicial: u64) -> bool {
        if self.vincular_global && estado_global().geracao_cancelamento() != global_inicial {
            return true;
        }
        !self.eh_versao_alvo_e_geracao(versao, geracao)
    }

    fn registrar_sucesso(&self, versao: &str, geracao: u64) -> bool {
        let mut g = self.tentativas.lock().unwrap_or_else(|e| e.into_inner());
        if g.versao_alvo.as_deref() != Some(versao) || g.geracao != geracao {
            return false;
        }
        g.falhas_consecutivas = 0;
        g.proxima_tentativa_em = None;
        g.ultimo_erro = None;
        g.retentativa_ativa = false;
        if let Some(tx) = g.cancelar_tx.take() {
            let _ = tx.send(true);
        }
        drop(g);
        if self.vincular_global {
            estado_global().definir_erro(None);
        }
        self.marcar_pronto(true);
        true
    }
}

impl CoordenadorDeDownload {
    fn new_interno(intervalos_base: Vec<Duration>, usar_jitter: bool, vincular_global: bool) -> Self {
        let (pronto_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(CoordenadorInterno {
                trava: AsyncMutex::new(()),
                tentativas: Mutex::new(EstadoTentativas::default()),
                pronto_tx,
                intervalos_base,
                usar_jitter,
                vincular_global,
            }),
        }
    }

    #[cfg(test)]
    fn novo_para_teste(intervalos_base: Vec<Duration>, usar_jitter: bool) -> Self {
        Self::new_interno(intervalos_base, usar_jitter, false)
    }

    pub(crate) fn ficou_pronto(&self) -> watch::Receiver<bool> {
        self.inner.pronto_tx.subscribe()
    }

    pub(crate) fn ultimo_erro(&self) -> Option<String> {
        self.inner
            .tentativas
            .lock()
            .ok()
            .and_then(|g| g.ultimo_erro.clone())
    }

    pub(crate) fn cancelar(&self) {
        let mut g = self.inner.tentativas.lock().unwrap_or_else(|e| e.into_inner());
        g.geracao = g.geracao.wrapping_add(1);
        g.retentativa_ativa = false;
        g.proxima_tentativa_em = None;
        g.falhas_consecutivas = 0;
        if let Some(tx) = g.cancelar_tx.take() {
            let _ = tx.send(true);
        }
    }

    fn registrar_erro_invalido(&self, motivo: String) {
        self.inner.marcar_pronto(false);
        self.inner.definir_ultimo_erro(Some(motivo));
    }

    fn preparar_alvo(&self, versao: &str) -> u64 {
        let mut g = self.inner.tentativas.lock().unwrap_or_else(|e| e.into_inner());
        if g.versao_alvo.as_deref() != Some(versao) {
            g.versao_alvo = Some(versao.to_string());
            g.falhas_consecutivas = 0;
            g.proxima_tentativa_em = None;
            g.ultimo_erro = None;
            g.retentativa_ativa = false;
            g.geracao = g.geracao.wrapping_add(1);
            if let Some(tx) = g.cancelar_tx.take() {
                let _ = tx.send(true);
            }
            let ger = g.geracao;
            drop(g);
            if self.inner.vincular_global {
                estado_global().definir_erro(None);
            }
            self.inner.marcar_pronto(false);
            ger
        } else {
            g.geracao
        }
    }

    fn em_espera_de_falha(&self, versao: &str) -> bool {
        let Ok(g) = self.inner.tentativas.lock() else {
            return false;
        };
        if g.versao_alvo.as_deref() != Some(versao) {
            return false;
        }
        g.retentativa_ativa
            || matches!(g.proxima_tentativa_em, Some(instante) if instante > Instant::now())
    }

    async fn garantir_com<P, A, Fut, I, IFut, S, SFut, E, EFut>(
        &self,
        versao: &str,
        ja_pronto: P,
        acao: A,
        ao_iniciar: I,
        ao_sucesso: S,
        ao_falha: E,
    ) -> DecisaoExclusiva
    where
        P: Fn() -> bool + Send + Sync + 'static,
        A: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
        I: Fn() -> IFut + Send + Sync + 'static,
        IFut: Future<Output = ()> + Send + 'static,
        S: Fn() -> SFut + Send + Sync + 'static,
        SFut: Future<Output = ()> + Send + 'static,
        E: Fn(String) -> EFut + Send + Sync + 'static,
        EFut: Future<Output = ()> + Send + 'static,
    {
        let ja_pronto = Arc::new(ja_pronto);
        let acao = Arc::new(acao);
        let ao_iniciar = Arc::new(ao_iniciar);
        let ao_sucesso = Arc::new(ao_sucesso);
        let ao_falha = Arc::new(ao_falha);

        let geracao_inicial = self.preparar_alvo(versao);
        let global_inicial = if self.inner.vincular_global {
            estado_global().geracao_cancelamento()
        } else {
            0
        };

        let _guarda = self.inner.trava.lock().await;
        if self.inner.cancelado(versao, geracao_inicial, global_inicial) {
            return DecisaoExclusiva::Cancelado;
        }
        if ja_pronto() {
            self.inner.registrar_sucesso(versao, geracao_inicial);
            return DecisaoExclusiva::JaPronto;
        }
        self.inner.marcar_pronto(false);

        if self.em_espera_de_falha(versao) {
            return DecisaoExclusiva::EmEspera;
        }

        let mut cancelar_rx = {
            let mut g = self.inner.tentativas.lock().unwrap_or_else(|e| e.into_inner());
            if g.versao_alvo.as_deref() != Some(versao) || g.geracao != geracao_inicial {
                return DecisaoExclusiva::Cancelado;
            }
            let (tx, rx) = watch::channel(false);
            if let Some(anterior) = g.cancelar_tx.replace(tx) {
                let _ = anterior.send(true);
            }
            rx
        };

        let mut global_rx = if self.inner.vincular_global {
            Some(estado_global().cancelar_rx())
        } else {
            None
        };

        ao_iniciar().await;

        let resultado = tokio::select! {
            biased;
            _ = esperar_cancelamento_local_ou_global(
                &mut cancelar_rx,
                global_rx.as_mut().map(|r| (r, global_inicial)),
            ) => {
                return DecisaoExclusiva::Cancelado;
            }
            res = acao() => res,
        };

        match resultado {
            Ok(()) => {
                if self.inner.cancelado(versao, geracao_inicial, global_inicial) {
                    return DecisaoExclusiva::Cancelado;
                }
                if self.inner.registrar_sucesso(versao, geracao_inicial) {
                    ao_sucesso().await;
                }
                DecisaoExclusiva::Executado
            }
            Err(motivo) => {
                if self.inner.cancelado(versao, geracao_inicial, global_inicial)
                    || *cancelar_rx.borrow()
                {
                    return DecisaoExclusiva::Cancelado;
                }

                ao_falha(motivo.clone()).await;

                let spawn_info = {
                    let mut g = self.inner.tentativas.lock().unwrap_or_else(|e| e.into_inner());
                    if g.versao_alvo.as_deref() != Some(versao)
                        || g.geracao != geracao_inicial
                        || *cancelar_rx.borrow()
                    {
                        return DecisaoExclusiva::Cancelado;
                    }
                    g.falhas_consecutivas = g.falhas_consecutivas.saturating_add(1);
                    g.ultimo_erro = Some(motivo.clone());
                    let espera = self.inner.calcular_espera(g.falhas_consecutivas);
                    g.proxima_tentativa_em = Some(Instant::now() + espera);
                    if !g.retentativa_ativa {
                        g.retentativa_ativa = true;
                        let (retry_tx, retry_rx) = watch::channel(false);
                        g.cancelar_tx = Some(retry_tx);
                        Some((g.geracao, retry_rx))
                    } else {
                        None
                    }
                };
                if self.inner.vincular_global {
                    estado_global().definir_erro(Some(motivo));
                }

                if let Some((geracao_loop, mut retry_rx)) = spawn_info {
                    let inner_clone = self.inner.clone();
                    let versao_clone = versao.to_string();
                    let ja_pronto_c = ja_pronto.clone();
                    let acao_c = acao.clone();
                    let ao_iniciar_c = ao_iniciar.clone();
                    let ao_sucesso_c = ao_sucesso.clone();
                    let ao_falha_c = ao_falha.clone();
                    let mut global_rx_loop = if self.inner.vincular_global {
                        Some(estado_global().cancelar_rx())
                    } else {
                        None
                    };

                    tokio::spawn(async move {
                        let _guarda_fim = GuardaFimRetentativa {
                            inner: inner_clone.clone(),
                            geracao: geracao_loop,
                        };

                        loop {
                            let espera = {
                                let g = inner_clone
                                    .tentativas
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if !g.retentativa_ativa
                                    || g.versao_alvo.as_deref() != Some(versao_clone.as_str())
                                    || g.geracao != geracao_loop
                                {
                                    break;
                                }
                                match g.proxima_tentativa_em {
                                    Some(alvo) => alvo.saturating_duration_since(Instant::now()),
                                    None => inner_clone
                                        .calcular_espera(g.falhas_consecutivas.max(1)),
                                }
                            };

                            tokio::select! {
                                biased;
                                _ = esperar_cancelamento_local_ou_global(
                                    &mut retry_rx,
                                    global_rx_loop.as_mut().map(|r| (r, global_inicial)),
                                ) => break,
                                _ = tokio::time::sleep(espera) => {}
                            }

                            if *retry_rx.borrow()
                                || inner_clone.cancelado(
                                    &versao_clone,
                                    geracao_loop,
                                    global_inicial,
                                )
                            {
                                break;
                            }

                            let _trava = inner_clone.trava.lock().await;
                            if *retry_rx.borrow()
                                || inner_clone.cancelado(
                                    &versao_clone,
                                    geracao_loop,
                                    global_inicial,
                                )
                            {
                                break;
                            }
                            if ja_pronto_c() {
                                if inner_clone.registrar_sucesso(&versao_clone, geracao_loop) {
                                    ao_sucesso_c().await;
                                }
                                break;
                            }

                            ao_iniciar_c().await;

                            let res = tokio::select! {
                                biased;
                                _ = esperar_cancelamento_local_ou_global(
                                    &mut retry_rx,
                                    global_rx_loop.as_mut().map(|r| (r, global_inicial)),
                                ) => break,
                                r = acao_c() => r,
                            };

                            match res {
                                Ok(()) => {
                                    if inner_clone.cancelado(
                                        &versao_clone,
                                        geracao_loop,
                                        global_inicial,
                                    ) {
                                        break;
                                    }
                                    if inner_clone.registrar_sucesso(&versao_clone, geracao_loop) {
                                        ao_sucesso_c().await;
                                    }
                                    break;
                                }
                                Err(novo_motivo) => {
                                    if *retry_rx.borrow()
                                        || inner_clone.cancelado(
                                            &versao_clone,
                                            geracao_loop,
                                            global_inicial,
                                        )
                                    {
                                        break;
                                    }
                                    ao_falha_c(novo_motivo.clone()).await;

                                    let mut g = inner_clone
                                        .tentativas
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if g.versao_alvo.as_deref() != Some(versao_clone.as_str())
                                        || g.geracao != geracao_loop
                                        || !g.retentativa_ativa
                                    {
                                        break;
                                    }
                                    g.falhas_consecutivas = g.falhas_consecutivas.saturating_add(1);
                                    g.ultimo_erro = Some(novo_motivo.clone());
                                    let prox =
                                        inner_clone.calcular_espera(g.falhas_consecutivas);
                                    g.proxima_tentativa_em = Some(Instant::now() + prox);
                                    drop(g);
                                    if inner_clone.vincular_global {
                                        estado_global().definir_erro(Some(novo_motivo));
                                    }
                                }
                            }
                        }
                    });
                }

                DecisaoExclusiva::Executado
            }
        }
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
    use std::fs::{File, OpenOptions};
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use super::IdentidadeArquivo;

    pub fn espaco_livre_na_unidade(_caminho: &Path) -> Result<u64, String> {
        Ok(u64::MAX)
    }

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
        format!("Sem internet para baixar o Claude: {erro}")
    } else {
        format!("Falha ao baixar o Claude: {erro}")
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
            "Disco cheio: são necessários pelo menos 1,5 GB livres na unidade para baixar o Claude (disponível: {disp_mb:.1} MB)"
        ));
    }
    Ok(())
}

fn exigir_espaco_livre(caminho: &Path) -> Result<(), String> {
    exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || {
        os_impl::espaco_livre_na_unidade(caminho)
    })
}

/// Garante que a versão pedida do Claude está baixada, conferida e pronta para uso.
pub fn garantir_versao<'a>(
    motor: &'a Motor,
    versao: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let versao_limpa = versao.trim();
        let coord = motor.claude_coordenador();
        if let Err(motivo) = pasta_da_versao(motor.pastas(), versao_limpa) {
            crate::log_warn!("motor/claude: {motivo}");
            coord.registrar_erro_invalido(motivo.clone());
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

        let versao_str = versao_limpa.to_string();
        let motor_pronto = motor.clone();
        let v_pronto = versao_str.clone();
        let motor_acao = motor.clone();
        let v_acao = versao_str.clone();
        let motor_ini = motor.clone();
        let v_ini = versao_str.clone();
        let motor_ok = motor.clone();
        let v_ok = versao_str.clone();
        let motor_err = motor.clone();
        let v_err = versao_str.clone();

        let decisao = coord
            .garantir_com(
                versao_limpa,
                move || pronto(motor_pronto.pastas(), &v_pronto),
                move || {
                    let m = motor_acao.clone();
                    let v = v_acao.clone();
                    async move { baixar_e_verificar(&m, &v).await }
                },
                move || {
                    let m = motor_ini.clone();
                    let v = v_ini.clone();
                    async move {
                        m.atualizar_claude_e_erro(
                            EstadoDoClaude {
                                versao: Some(v),
                                pronto: false,
                                baixando: true,
                                progresso: Some(0.0),
                            },
                            Some(None),
                        )
                        .await;
                    }
                },
                move || {
                    let m = motor_ok.clone();
                    let v = v_ok.clone();
                    async move {
                        m.atualizar_claude_e_erro(
                            EstadoDoClaude {
                                versao: Some(v.clone()),
                                pronto: true,
                                baixando: false,
                                progresso: None,
                            },
                            Some(None),
                        )
                        .await;
                        limpar_versoes_antigas(m.pastas(), &v);
                        crate::log_info!("motor/claude: versão {v} pronta");
                    }
                },
                move |motivo| {
                    let m = motor_err.clone();
                    let v = v_err.clone();
                    async move {
                        if let Ok(dir) = pasta_da_versao(m.pastas(), &v) {
                            let _ = tokio::fs::remove_file(dir.join(NOME_PARCIAL)).await;
                        }
                        crate::log_warn!("motor/claude: falha na versão {v}: {motivo}");
                        m.atualizar_claude_e_erro(
                            EstadoDoClaude {
                                versao: Some(v),
                                pronto: false,
                                baixando: false,
                                progresso: None,
                            },
                            Some(Some(motivo)),
                        )
                        .await;
                    }
                },
            )
            .await;

        match decisao {
            DecisaoExclusiva::JaPronto => {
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
            DecisaoExclusiva::Cancelado => {
                if let Ok(dir) = pasta_da_versao(motor.pastas(), versao_limpa) {
                    let _ = tokio::fs::remove_file(dir.join(NOME_PARCIAL)).await;
                }
            }
            DecisaoExclusiva::EmEspera | DecisaoExclusiva::Executado => {}
        }
    })
}

async fn baixar_e_verificar(motor: &Motor, versao: &str) -> Result<(), String> {
    let dir = pasta_da_versao(motor.pastas(), versao)?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| classificar_erro_io(&format!("criar pasta da versão {versao}"), &e, false))?;

    exigir_espaco_livre(&dir)?;

    let parcial = dir.join(NOME_PARCIAL);
    let _ = tokio::fs::remove_file(&parcial).await;

    let resultado = async {
        super::garantir_criptografia();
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
            .map_err(|e| classificar_erro_reqwest(&e))?;
        if !resp_manifesto.status().is_success() {
            return Err(format!(
                "manifesto do Claude {versao} indisponível (HTTP {})",
                resp_manifesto.status().as_u16()
            ));
        }
        let texto_manifesto = resp_manifesto
            .text()
            .await
            .map_err(|e| classificar_erro_reqwest(&e))?;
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
            .map_err(|e| classificar_erro_io("renomear claude.exe final", &e, true))?;

        let verificado = Verificado {
            sha256: sha256_calculado,
            size: plataforma.size,
        };
        let json_verificado = serde_json::to_string_pretty(&verificado)
            .map_err(|e| format!("falha ao serializar verificado.json: {e}"))?;
        tokio::fs::write(dir.join(ARQUIVO_VERIFICADO), json_verificado)
            .await
            .map_err(|e| classificar_erro_io("gravar verificado.json", &e, true))?;

        let mut cache = cache_exe().lock().unwrap_or_else(|e| e.into_inner());
        cache.remove(&exe);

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
        .map_err(|e| classificar_erro_reqwest(&e))?;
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
            .map_err(|e| classificar_erro_io("criar arquivo parcial do Claude", &e, true))?;
        let mut escritor = BufWriter::with_capacity(256 * 1024, arquivo);

        loop {
            let proximo = tokio::time::timeout(TIMEOUT_PEDACO, stream.next())
                .await
                .map_err(|_| "Sem internet para baixar o Claude: tempo esgotado".to_string())?;
            let Some(item) = proximo else {
                break;
            };
            let pedaco = item.map_err(|e| classificar_erro_reqwest(&e))?;
            hasher.update(&pedaco);
            escritor
                .write_all(&pedaco)
                .await
                .map_err(|e| classificar_erro_io("gravar arquivo parcial do Claude", &e, true))?;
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
            .map_err(|e| classificar_erro_io("descarregar arquivo parcial do Claude", &e, true))?;
        escritor
            .shutdown()
            .await
            .map_err(|e| classificar_erro_io("fechar arquivo parcial do Claude", &e, true))?;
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
        let coord = Arc::new(CoordenadorDeDownload::novo_para_teste(
            vec![Duration::from_secs(60)],
            false,
        ));
        let downloads = Arc::new(AtomicUsize::new(0));

        let c1 = coord.clone();
        let p1 = pastas.clone();
        let d1 = downloads.clone();

        let c2 = coord.clone();
        let p2 = pastas.clone();
        let d2 = downloads.clone();

        let t1 = tokio::spawn(async move {
            let p_pronto = p1.clone();
            let p_acao = p1.clone();
            c1.garantir_com(
                "2.1.332",
                move || pronto(&p_pronto, "2.1.332"),
                move || {
                    let p = p_acao.clone();
                    let d = d1.clone();
                    async move {
                        d.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        let dir = p.claude.join("2.1.332");
                        std::fs::create_dir_all(&dir).unwrap();
                        std::fs::write(dir.join("claude.exe"), b"ok").unwrap();
                        std::fs::write(dir.join("verificado.json"), r#"{"sha256":"abc","size":2}"#)
                            .unwrap();
                        Ok(())
                    }
                },
                || async {},
                || async {},
                |_| async {},
            )
            .await
        });

        let t2 = tokio::spawn(async move {
            let p_pronto = p2.clone();
            c2.garantir_com(
                "2.1.332",
                move || pronto(&p_pronto, "2.1.332"),
                move || {
                    let d = d2.clone();
                    async move {
                        d.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
                || async {},
                || async {},
                |_| async {},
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

    #[tokio::test]
    async fn sequencia_de_espera_backoff_jitter_e_ficou_pronto() {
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

        let base = Duration::from_secs(300);
        let mut amostras = Vec::new();
        for semente in 1..=10 {
            let ajustado = aplicar_jitter(base, semente);
            assert!(ajustado >= Duration::from_secs(270));
            assert!(ajustado <= Duration::from_secs(330));
            amostras.push(ajustado);
        }
        assert!(amostras.iter().any(|v| *v != amostras[0]));

        let coord = CoordenadorDeDownload::novo_para_teste(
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

        let decisao = coord
            .garantir_com(
                "2.1.332",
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
                            Err("Sem internet para baixar o Claude: simulado".into())
                        } else {
                            f.store(true, Ordering::SeqCst);
                            Ok(())
                        }
                    }
                },
                || async {},
                || async {},
                |_| async {},
            )
            .await;
        assert!(matches!(decisao, DecisaoExclusiva::Executado));
        assert_eq!(
            coord.ultimo_erro().as_deref(),
            Some("Sem internet para baixar o Claude: simulado")
        );

        // Chamada repetida durante espera não inicia outro laço de retentativa.
        let decisao_espera = coord
            .garantir_com(
                "2.1.332",
                || false,
                || async { Ok(()) },
                || async {},
                || async {},
                |_| async {},
            )
            .await;
        assert!(matches!(decisao_espera, DecisaoExclusiva::EmEspera));

        tokio::time::timeout(Duration::from_secs(2), pronto_rx.changed())
            .await
            .expect("ficou_pronto() deve disparar após retentativa bem-sucedida")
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
    async fn cancelamento_e_troca_de_versao_alvo_interrompem_retentativa() {
        let coord = CoordenadorDeDownload::novo_para_teste(vec![Duration::from_millis(40)], false);
        let chamadas = Arc::new(AtomicUsize::new(0));
        let c1 = chamadas.clone();

        let _ = coord
            .garantir_com(
                "2.1.331",
                || false,
                move || {
                    let c = c1.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Err("Sem internet para baixar o Claude: offline".into())
                    }
                },
                || async {},
                || async {},
                |_| async {},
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

        // Mudar a versão alvo cancela a retentativa da versão anterior e dispara ficou_pronto() só para a nova.
        let coord2 = CoordenadorDeDownload::novo_para_teste(vec![Duration::from_millis(40)], false);
        let mut pronto_rx = coord2.ficou_pronto();
        let chamadas_v1 = Arc::new(AtomicUsize::new(0));
        let cv1 = chamadas_v1.clone();
        let _ = coord2
            .garantir_com(
                "2.1.331",
                || false,
                move || {
                    let c = cv1.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Err("erro v1".into())
                    }
                },
                || async {},
                || async {},
                |_| async {},
            )
            .await;
        assert_eq!(chamadas_v1.load(Ordering::SeqCst), 1);

        let decisao_v2 = coord2
            .garantir_com(
                "2.1.332",
                || true,
                || async { Ok(()) },
                || async {},
                || async {},
                |_| async {},
            )
            .await;
        assert!(matches!(decisao_v2, DecisaoExclusiva::JaPronto));
        assert!(*pronto_rx.borrow_and_update());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            chamadas_v1.load(Ordering::SeqCst),
            1,
            "retentativa da versão antiga não deve rodar após trocar alvo"
        );

        // API global de claude::{ficou_pronto, ultimo_erro, cancelar} via Motor::de_teste.
        let _trava = TRAVA_GLOBAL_TESTE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cancelar();
        let pastas = pastas_de_teste("global_pronto");
        gravar_claude_conferivel(&pastas, "2.1.332", b"claude-ok");
        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        let mut global_rx = ficou_pronto();
        garantir_versao(&motor, "2.1.332").await;
        assert!(*global_rx.borrow_and_update());
        assert_eq!(ultimo_erro(), None);

        garantir_versao(&motor, "../invalida").await;
        assert!(ultimo_erro().is_some());

        let _ = std::fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn classificacao_de_erros_e_espaco_livre_no_claude() {
        let err_virus = std::io::Error::from_raw_os_error(WIN32_ERROR_VIRUS_INFECTED);
        let msg_virus = classificar_erro_io("renomear claude.exe final", &err_virus, true);
        assert!(msg_virus.starts_with("O antivírus bloqueou"), "{msg_virus}");

        let err_acesso = std::io::Error::from_raw_os_error(WIN32_ERROR_ACCESS_DENIED);
        let msg_acesso = classificar_erro_io("renomear claude.exe final", &err_acesso, true);
        assert!(msg_acesso.starts_with("O antivírus bloqueou"), "{msg_acesso}");

        let err_disco = std::io::Error::from_raw_os_error(WIN32_ERROR_DISK_FULL);
        let msg_disco = classificar_erro_io("gravar arquivo parcial", &err_disco, true);
        assert!(msg_disco.starts_with("Disco cheio"), "{msg_disco}");

        let msg_minimo = exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || Ok(256 * 1024 * 1024))
            .expect_err("abaixo de 1,5 GB precisa falhar");
        assert!(msg_minimo.starts_with("Disco cheio"), "{msg_minimo}");
        assert!(
            exigir_espaco_livre_com(ESPACO_MINIMO_LIVRE_BYTES, || Ok(ESPACO_MINIMO_LIVRE_BYTES))
                .is_ok()
        );

        let pastas = pastas_de_teste("espaco_claude");
        let livre = os_impl::espaco_livre_na_unidade(&pastas.claude)
            .expect("consulta de espaço livre real deve funcionar");
        assert!(livre > 0);
        let _ = std::fs::remove_dir_all(&pastas.base);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let porta = listener.local_addr().unwrap().port();
        drop(listener);
        crate::motor::garantir_criptografia();
        let cliente = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let req_err = cliente
            .get(format!("http://127.0.0.1:{porta}/manifest.json"))
            .send()
            .await
            .unwrap_err();
        let msg_net = classificar_erro_reqwest(&req_err);
        assert!(
            msg_net.starts_with("Sem internet para baixar"),
            "mensagem inesperada: {msg_net}"
        );
    }
}
