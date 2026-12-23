//! Gerenciamento do ciclo de vida dos processos `claude.exe` no computador.
//!
//! Recebe mensagens de processo vindas do túnel (`MensagemParaOComputador`), materializa
//! arquivos de sessão e plugins em `<motor>/processos/<id>/config` e `<motor>/plugins`, aplica a
//! política de isolamento (`politica` e `isolamento`) e encaminha `stdout`/`stderr`/`aberto`/`saiu`/`falha` pelo canal.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex, OwnedSemaphorePermit, Semaphore};

#[path = "sids_do_agente.rs"]
mod sids_do_agente;
#[path = "firewall.rs"]
pub(crate) mod firewall;

use super::claude;
use super::isolamento::{Isolamento, ProcessoIsolado, Vaga};
use super::pastas::{self, CwdSeguro, Pastas, PastasDoProcesso};
use super::politica::{self, Marcadores};
use super::protocolo::{
    self, ItemDoCwd, MensagemDoComputador, MensagemParaOComputador, ModoArquivoDoCwd,
    MotivoDaFalhaNoComputador, SinalDeMorte,
};
use super::terminal;

/// Limite máximo simultâneo de processos `claude.exe` abertos pelo túnel.
pub const MAX_PROCESSOS: u32 = 3;

const PRAZO_SIGTERM: Duration = Duration::from_secs(3);
const PRAZO_LEITORES_SAIDA: Duration = Duration::from_secs(5);
const PRAZO_MATAR_TODOS: Duration = Duration::from_secs(10);
const LIMITE_FILA_PENDENTE: usize = 1024;
const MAX_IDS_FILA_PENDENTE: usize = 8;
const MAX_BYTES_FILA_PENDENTE: usize = 32 * 1024 * 1024;
const MAX_UPLOADS_POR_PROCESSO: usize = 4;
const MAX_LEITURAS_POR_PROCESSO: usize = 4;
const MAX_LISTAGENS_POR_PROCESSO: usize = 4;
const TETO_LINHA_STDOUT_BYTES: usize = 15 * 1024 * 1024;
const TETO_LINHA_STDERR_BYTES: usize = 64 * 1024;
const TETO_ARQUIVO_PROCESSO_BYTES: u64 = 256 * 1024 * 1024;
const TETO_ARQUIVO_GLOBAL_BYTES: u64 = 512 * 1024 * 1024;
const TETO_PLUGIN_HASH_BYTES: u64 = 64 * 1024 * 1024;
const TETO_PLUGINS_DISCO_BYTES: u64 = 1024 * 1024 * 1024;
const TETO_STDIN_PROCESSO_BYTES: usize = 64 * 1024 * 1024;
/// Orçamento global de bytes em trânsito no canal de saída para o túnel (64 MiB).
pub const ORCAMENTO_SAIDA_BYTES: usize = 64 * 1024 * 1024;
const MAX_PLUGINS_EM_MONTAGEM: usize = 20;
const MAX_LEN_PROCESSO_ID: usize = 64;
const LIMITE_HISTORICO_ENCERRADOS: usize = 128;

enum ItemDeStdin {
    Dados(String),
    Fechar,
}

enum ComandoMorte {
    Term,
    Kill,
    MatarComMotivo(String),
}

struct PedidoArquivoCwd {
    caminho: String,
    modo: ModoArquivoDoCwd,
    bytes: u64,
    sha256: String,
    sha256_anterior: Option<String>,
    parte: u32,
    partes: u32,
    base64: String,
}

struct EstadoTransferenciasProcesso {
    cancelado: watch::Sender<bool>,
    uploads: Mutex<HashMap<String, mpsc::UnboundedSender<PedidoArquivoCwd>>>,
    leituras_semaforo: Arc<Semaphore>,
    listagens_semaforo: Arc<Semaphore>,
    tarefas: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl EstadoTransferenciasProcesso {
    fn novo() -> Arc<Self> {
        let (cancelado, _) = watch::channel(false);
        Arc::new(Self {
            cancelado,
            uploads: Mutex::new(HashMap::new()),
            leituras_semaforo: Arc::new(Semaphore::new(MAX_LEITURAS_POR_PROCESSO)),
            listagens_semaforo: Arc::new(Semaphore::new(MAX_LISTAGENS_POR_PROCESSO)),
            tarefas: Mutex::new(Vec::new()),
        })
    }

    async fn registrar_tarefa(&self, handle: tokio::task::JoinHandle<()>) {
        let mut guarda = self.tarefas.lock().await;
        guarda.retain(|h| !h.is_finished());
        guarda.push(handle);
    }

    async fn cancelar_e_aguardar(&self) {
        let _ = self.cancelado.send(true);
        {
            let mut uploads = self.uploads.lock().await;
            uploads.clear();
        }
        let handles = {
            let mut tarefas = self.tarefas.lock().await;
            std::mem::take(&mut *tarefas)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

struct CanalStdin {
    tx: mpsc::UnboundedSender<ItemDeStdin>,
    bytes_na_fila: Arc<AtomicUsize>,
    limite_bytes: usize,
    estourado: AtomicBool,
}

impl CanalStdin {
    fn novo(
        limite_bytes: usize,
    ) -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<ItemDeStdin>,
        Arc<AtomicUsize>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let bytes_na_fila = Arc::new(AtomicUsize::new(0));
        let canal = Arc::new(Self {
            tx,
            bytes_na_fila: Arc::clone(&bytes_na_fila),
            limite_bytes,
            estourado: AtomicBool::new(false),
        });
        (canal, rx, bytes_na_fila)
    }

    fn enviar_item(
        &self,
        item: ItemDeStdin,
        morte_tx: &mpsc::UnboundedSender<ComandoMorte>,
        processo_id: &str,
    ) -> bool {
        match item {
            ItemDeStdin::Dados(dados) => {
                if self.estourado.load(Ordering::Acquire) {
                    return false;
                }
                let len = dados.len();
                let reservado = self.bytes_na_fila.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |atual| {
                        let novo = atual.checked_add(len)?;
                        if novo > self.limite_bytes {
                            None
                        } else {
                            Some(novo)
                        }
                    },
                );
                if reservado.is_err() {
                    if !self.estourado.swap(true, Ordering::AcqRel) {
                        crate::log_warn!(
                            "motor/processos: fila de stdin de '{processo_id}' excedeu {} bytes; encerrando processo",
                            self.limite_bytes
                        );
                        let _ = self.tx.send(ItemDeStdin::Fechar);
                        let _ = morte_tx.send(ComandoMorte::MatarComMotivo(
                            "fila de stdin excedeu o limite de 64 MiB".into(),
                        ));
                    }
                    return false;
                }
                if self.tx.send(ItemDeStdin::Dados(dados)).is_err() {
                    self.bytes_na_fila.fetch_sub(len, Ordering::AcqRel);
                    return false;
                }
                true
            }
            ItemDeStdin::Fechar => {
                let _ = self.tx.send(ItemDeStdin::Fechar);
                true
            }
        }
    }

    fn fechar(&self) {
        let _ = self.tx.send(ItemDeStdin::Fechar);
    }
}

struct ProcessoAtivo {
    stdin: Arc<CanalStdin>,
    morte_tx: mpsc::UnboundedSender<ComandoMorte>,
    encerrado: watch::Receiver<bool>,
    cwd_seguro: Arc<CwdSeguro>,
    transferencias: Arc<EstadoTransferenciasProcesso>,
}

#[derive(Default)]
struct FilasPendentes {
    por_id: HashMap<String, (Vec<ItemDeStdin>, usize)>,
    total_bytes: usize,
}

impl FilasPendentes {
    fn enfileirar(&mut self, processo_id: &str, item: ItemDeStdin) -> Result<(), &'static str> {
        if !self.por_id.contains_key(processo_id) && self.por_id.len() >= MAX_IDS_FILA_PENDENTE {
            return Err("limite de 8 ids na fila pendente de stdin excedido");
        }
        let item_bytes = match &item {
            ItemDeStdin::Dados(s) => s.len(),
            ItemDeStdin::Fechar => 0,
        };
        if self.total_bytes.saturating_add(item_bytes) > MAX_BYTES_FILA_PENDENTE {
            return Err("limite de 32 MiB na fila pendente de stdin excedido");
        }
        let (fila, bytes_id) = self.por_id.entry(processo_id.to_string()).or_default();
        if fila.len() >= LIMITE_FILA_PENDENTE {
            return Err("fila pendente de stdin cheia para o processo");
        }
        fila.push(item);
        *bytes_id = bytes_id.saturating_add(item_bytes);
        self.total_bytes = self.total_bytes.saturating_add(item_bytes);
        Ok(())
    }

    fn remover(&mut self, processo_id: &str) -> Option<Vec<ItemDeStdin>> {
        let (fila, bytes_id) = self.por_id.remove(processo_id)?;
        self.total_bytes = self.total_bytes.saturating_sub(bytes_id);
        Some(fila)
    }

    fn limpar(&mut self) {
        self.por_id.clear();
        self.total_bytes = 0;
    }
}

struct MontagemArquivo {
    proxima_parte: u32,
    partes: u32,
    dados: Vec<u8>,
}

#[derive(Default)]
struct MontagemPlugin {
    total_bytes: u64,
    parciais: HashMap<String, MontagemArquivo>,
}

/// Mensagem destinada ao túnel acompanhada da permissão de bytes no orçamento de saída.
///
/// O orçamento só é devolvido quando este item é descartado após a escrita no WebSocket.
#[derive(Debug)]
pub struct MensagemComOrcamento {
    pub mensagem: MensagemDoComputador,
    _permissao: OwnedSemaphorePermit,
}

impl MensagemComOrcamento {
    /// Devolve a mensagem interna consumindo o envelope e liberando a permissão do orçamento.
    pub fn into_mensagem(self) -> MensagemDoComputador {
        self.mensagem
    }
}

#[derive(Clone)]
enum CanalSaidaInterno {
    ComOrcamento {
        tx: mpsc::Sender<MensagemComOrcamento>,
        semaforo: Arc<Semaphore>,
        orcamento_total: usize,
    },
    MpscLegado(mpsc::Sender<MensagemDoComputador>),
}

/// Canal de saída para o túnel com orçamento global de bytes em trânsito.
#[derive(Clone)]
pub struct SaidaComOrcamento {
    interno: CanalSaidaInterno,
}

impl SaidaComOrcamento {
    /// Cria um canal de saída com capacidade de mensagens e orçamento máximo de bytes em trânsito.
    pub fn canal(
        capacidade_mensagens: usize,
        orcamento_bytes: usize,
    ) -> (Self, mpsc::Receiver<MensagemComOrcamento>) {
        let orcamento = orcamento_bytes.max(1);
        let (tx, rx) = mpsc::channel(capacidade_mensagens.max(1));
        let saida = Self {
            interno: CanalSaidaInterno::ComOrcamento {
                tx,
                semaforo: Arc::new(Semaphore::new(orcamento)),
                orcamento_total: orcamento,
            },
        };
        (saida, rx)
    }

    /// Cria um canal de saída usando o orçamento padrão de 64 MiB (`ORCAMENTO_SAIDA_BYTES`).
    pub fn padrao(capacidade_mensagens: usize) -> (Self, mpsc::Receiver<MensagemComOrcamento>) {
        Self::canal(capacidade_mensagens, ORCAMENTO_SAIDA_BYTES)
    }

    /// Encapsula um `mpsc::Sender<MensagemDoComputador>` legado mantendo compatibilidade com o receptor atual.
    pub fn de_mpsc(tx: mpsc::Sender<MensagemDoComputador>) -> Self {
        Self {
            interno: CanalSaidaInterno::MpscLegado(tx),
        }
    }

    /// Quantidade de bytes ainda disponíveis no orçamento (ou `None` no modo mpsc legado).
    pub fn orcamento_disponivel(&self) -> Option<usize> {
        match &self.interno {
            CanalSaidaInterno::ComOrcamento { semaforo, .. } => {
                Some(semaforo.available_permits())
            }
            CanalSaidaInterno::MpscLegado(_) => None,
        }
    }

    /// Adquire permissões equivalentes ao tamanho estimado da mensagem antes de enfileirá-la.
    pub async fn send(&self, msg: MensagemDoComputador) -> Result<(), ()> {
        match &self.interno {
            CanalSaidaInterno::ComOrcamento {
                tx,
                semaforo,
                orcamento_total,
            } => {
                let bytes = estimar_bytes_mensagem_saida(&msg);
                let permits = bytes.clamp(1, *orcamento_total).min(u32::MAX as usize) as u32;
                let permissao = tokio::select! {
                    biased;
                    _ = tx.closed() => return Err(()),
                    res = Arc::clone(semaforo).acquire_many_owned(permits) => {
                        res.map_err(|_| ())?
                    }
                };
                tx.send(MensagemComOrcamento {
                    mensagem: msg,
                    _permissao: permissao,
                })
                .await
                .map_err(|_| ())
            }
            CanalSaidaInterno::MpscLegado(tx) => tx.send(msg).await.map_err(|_| ()),
        }
    }
}

impl From<mpsc::Sender<MensagemDoComputador>> for SaidaComOrcamento {
    fn from(tx: mpsc::Sender<MensagemDoComputador>) -> Self {
        Self::de_mpsc(tx)
    }
}

fn estimar_bytes_mensagem_saida(msg: &MensagemDoComputador) -> usize {
    match msg {
        MensagemDoComputador::Ola {
            versao_do_app,
            nome_do_computador,
            claude,
            plugins,
            capacidades,
            ..
        } => {
            128 + versao_do_app.len()
                + nome_do_computador.len()
                + claude.versao.as_ref().map_or(0, String::len)
                + plugins.iter().map(|p| p.len() + 4).sum::<usize>()
                + capacidades.iter().map(|c| c.len() + 4).sum::<usize>()
        }
        MensagemDoComputador::Batida => 32,
        MensagemDoComputador::Aberto {
            processo_id,
            config_dir,
            ..
        } => 64 + processo_id.len() + config_dir.len(),
        MensagemDoComputador::Stdout { processo_id, linha }
        | MensagemDoComputador::Stderr { processo_id, linha } => {
            64 + processo_id.len() + linha.len()
        }
        MensagemDoComputador::Saiu {
            processo_id,
            sinal,
            motivo,
            ..
        } => {
            64 + processo_id.len()
                + sinal.as_ref().map_or(0, String::len)
                + motivo.as_ref().map_or(0, String::len)
        }
        MensagemDoComputador::Falha {
            processo_id,
            detalhe,
            ..
        } => 64 + processo_id.len() + detalhe.as_ref().map_or(0, String::len),
        MensagemDoComputador::ArquivoDoCwdAck {
            processo_id,
            pedido_id,
            ..
        } => 64 + processo_id.len() + pedido_id.len(),
        MensagemDoComputador::ListaCwd {
            processo_id,
            pedido_id,
            itens,
        } => {
            64 + processo_id.len()
                + pedido_id.len()
                + itens
                    .iter()
                    .map(|i| 96 + i.caminho.len() + i.sha256.len())
                    .sum::<usize>()
        }
        MensagemDoComputador::PedacoDoCwd {
            processo_id,
            pedido_id,
            base64,
            ..
        } => 64 + processo_id.len() + pedido_id.len() + base64.len(),
        MensagemDoComputador::ErroCwd {
            processo_id,
            pedido_id,
            erro,
        } => 64 + processo_id.len() + pedido_id.len() + erro.len(),
    }
}

#[cfg(test)]
type VerificadorRedeFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

struct EstadoInterno {
    ativos: HashMap<String, ProcessoAtivo>,
    reservados: HashSet<String>,
    filas_pendentes: FilasPendentes,
    encerrados_recentes: VecDeque<String>,
    bytes_arquivo_processo: HashMap<String, u64>,
    arquivos_parciais: HashMap<(String, String), MontagemArquivo>,
    plugins_em_montagem: HashMap<String, MontagemPlugin>,
    plugins_em_uso_por_processo: HashMap<String, HashSet<String>>,
    uso_plugins: HashMap<String, u64>,
    seq_uso_plugin: u64,
}

/// Gerencia os processos `claude.exe`, seus arquivos temporários e o cache de plugins.
#[derive(Clone)]
pub struct GerenciadorDeProcessos {
    pastas: Pastas,
    isolamento: Arc<Result<Isolamento, String>>,
    saida: SaidaComOrcamento,
    url_ws: String,
    prazo_cwd: Duration,
    teto_arquivo_global_bytes: u64,
    teto_plugins_disco_bytes: u64,
    teto_stdin_bytes: usize,
    estado: Arc<Mutex<EstadoInterno>>,
    plugins: Arc<std::sync::Mutex<HashMap<String, PathBuf>>>,
    trava_cota_plugins: Arc<Mutex<()>>,
    contagem_tx: watch::Sender<u32>,
    cache_firewall: Arc<firewall::CacheEstadoFirewall>,
    #[cfg(test)]
    verificador_rede_teste: Option<VerificadorRedeFn>,
}

impl GerenciadorDeProcessos {
    /// Cria o gerenciador carregando os hashes de plugins já prontos em disco.
    pub fn novo(
        pastas: Pastas,
        isolamento: Arc<Result<Isolamento, String>>,
        saida: mpsc::Sender<MensagemDoComputador>,
        url_ws: String,
    ) -> Self {
        Self::novo_com_orcamento(
            pastas,
            isolamento,
            SaidaComOrcamento::de_mpsc(saida),
            url_ws,
        )
    }

    /// Cria o gerenciador usando um canal [`SaidaComOrcamento`] explícito.
    pub fn novo_com_orcamento(
        pastas: Pastas,
        isolamento: Arc<Result<Isolamento, String>>,
        saida: SaidaComOrcamento,
        url_ws: String,
    ) -> Self {
        let (plugins_iniciais, uso_plugins, seq_uso_plugin) =
            escanear_plugins_prontos_com_uso(&pastas.plugins);
        let (contagem_tx, _) = watch::channel(0);

        Self {
            pastas,
            isolamento,
            saida,
            url_ws,
            prazo_cwd: Duration::from_millis(protocolo::PRAZO_CWD_MS),
            teto_arquivo_global_bytes: TETO_ARQUIVO_GLOBAL_BYTES,
            teto_plugins_disco_bytes: TETO_PLUGINS_DISCO_BYTES,
            teto_stdin_bytes: TETO_STDIN_PROCESSO_BYTES,
            estado: Arc::new(Mutex::new(EstadoInterno {
                ativos: HashMap::new(),
                reservados: HashSet::new(),
                filas_pendentes: FilasPendentes::default(),
                encerrados_recentes: VecDeque::new(),
                bytes_arquivo_processo: HashMap::new(),
                arquivos_parciais: HashMap::new(),
                plugins_em_montagem: HashMap::new(),
                plugins_em_uso_por_processo: HashMap::new(),
                uso_plugins,
                seq_uso_plugin,
            })),
            plugins: Arc::new(std::sync::Mutex::new(plugins_iniciais)),
            trava_cota_plugins: Arc::new(Mutex::new(())),
            contagem_tx,
            cache_firewall: Arc::new(firewall::CacheEstadoFirewall::novo(
                firewall::TTL_CACHE_FIREWALL,
            )),
            #[cfg(test)]
            verificador_rede_teste: None,
        }
    }

    /// Quantidade atual de processos ativos.
    pub fn contagem(&self) -> u32 {
        *self.contagem_tx.borrow()
    }

    /// Canal de observação para acompanhar mudanças na contagem de processos ativos.
    pub fn observar_contagem(&self) -> watch::Receiver<u32> {
        self.contagem_tx.subscribe()
    }

    /// Hashes de plugins já materializados e prontos para serem anunciados no próximo `ola`.
    pub fn plugins_prontos(&self) -> Vec<String> {
        let Ok(mapa) = self.plugins.lock() else {
            return Vec::new();
        };
        let mut hashes: Vec<String> = mapa.keys().cloned().collect();
        hashes.sort();
        hashes
    }

    /// Processa uma mensagem recebida do túnel destinada ao gerenciador de processos.
    pub async fn tratar(&self, msg: MensagemParaOComputador) {
        match msg {
            MensagemParaOComputador::Arquivo {
                processo_id,
                caminho,
                parte,
                partes,
                base64,
            } => {
                if let Err(e) = self
                    .tratar_arquivo(&processo_id, &caminho, parte, partes, &base64)
                    .await
                {
                    crate::log_warn!(
                        "motor/processos: falha ao gravar arquivo '{caminho}' de '{processo_id}': {e}"
                    );
                }
            }
            MensagemParaOComputador::Plugin {
                hash,
                caminho,
                parte,
                partes,
                base64,
            } => {
                if let Err(e) = self
                    .tratar_plugin(&hash, &caminho, parte, partes, &base64)
                    .await
                {
                    crate::log_warn!(
                        "motor/processos: falha ao gravar plugin '{hash}/{caminho}': {e}"
                    );
                }
            }
            MensagemParaOComputador::PluginPronto { hash } => {
                if let Err(e) = self.tratar_plugin_pronto(&hash).await {
                    crate::log_warn!("motor/processos: falha ao finalizar plugin '{hash}': {e}");
                }
            }
            MensagemParaOComputador::Abrir {
                processo_id,
                versao_do_claude,
                args,
                env,
                cwd,
            } => {
                self.tratar_abrir(processo_id, versao_do_claude, args, env, cwd)
                    .await;
            }
            MensagemParaOComputador::Stdin { processo_id, dados } => {
                self.enfileirar_stdin(&processo_id, ItemDeStdin::Dados(dados))
                    .await;
            }
            MensagemParaOComputador::FimDoStdin { processo_id } => {
                self.enfileirar_stdin(&processo_id, ItemDeStdin::Fechar)
                    .await;
            }
            MensagemParaOComputador::Matar { processo_id, sinal } => {
                self.tratar_matar(&processo_id, sinal).await;
            }
            MensagemParaOComputador::ArquivoDoCwd {
                processo_id,
                pedido_id,
                caminho,
                modo,
                bytes,
                sha256,
                sha256_anterior,
                parte,
                partes,
                base64,
            } => {
                self.tratar_arquivo_do_cwd(
                    processo_id,
                    pedido_id,
                    PedidoArquivoCwd {
                        caminho,
                        modo,
                        bytes,
                        sha256,
                        sha256_anterior,
                        parte,
                        partes,
                        base64,
                    },
                )
                .await;
            }
            MensagemParaOComputador::ListarCwd {
                processo_id,
                pedido_id,
            } => {
                self.tratar_listar_cwd(processo_id, pedido_id).await;
            }
            MensagemParaOComputador::LerCwd {
                processo_id,
                pedido_id,
                caminho,
                bytes,
                sha256,
            } => {
                self.tratar_ler_cwd(processo_id, pedido_id, caminho, bytes, sha256)
                    .await;
            }
            MensagemParaOComputador::Bemvindo { .. } => {}
        }
    }

    /// Encerra imediatamente todos os processos ativos (ex.: quando o túnel WebSocket cai),
    /// retornando somente após todos encerrarem ou após o prazo de 10 s.
    pub async fn matar_todos(&self) {
        let mut encerramentos = Vec::new();
        let mut transferencias = Vec::new();

        {
            let mut guarda = self.estado.lock().await;
            guarda.filas_pendentes.limpar();
            guarda.bytes_arquivo_processo.clear();
            guarda.arquivos_parciais.clear();

            for (_id, proc_ativo) in guarda.ativos.iter() {
                proc_ativo.stdin.fechar();
                let _ = proc_ativo.morte_tx.send(ComandoMorte::Kill);
                encerramentos.push(proc_ativo.encerrado.clone());
                transferencias.push(Arc::clone(&proc_ativo.transferencias));
            }
        }

        for t in transferencias {
            t.cancelar_e_aguardar().await;
        }

        let total = encerramentos.len();
        if total == 0 {
            return;
        }

        crate::log_info!("motor/processos: encerrando {total} processo(s) em matar_todos");

        let resultado = tokio::time::timeout(PRAZO_MATAR_TODOS, async {
            for mut rx in encerramentos {
                let _ = rx.wait_for(|&encerrou| encerrou).await;
            }
        })
        .await;

        match resultado {
            Ok(()) => {
                crate::log_info!(
                    "motor/processos: todos os {total} processo(s) encerrados em matar_todos"
                );
            }
            Err(_) => {
                let restantes = self.estado.lock().await.ativos.len();
                crate::log_warn!(
                    "motor/processos: prazo de {} s esgotado em matar_todos ({restantes} de {total} ainda ativo(s))",
                    PRAZO_MATAR_TODOS.as_secs()
                );
            }
        }
    }

    async fn tratar_arquivo(
        &self,
        processo_id: &str,
        caminho: &str,
        parte: u32,
        partes: u32,
        dados_base64: &str,
    ) -> Result<(), String> {
        validar_processo_id(processo_id)?;
        if partes == 0 || parte >= partes {
            return Err(format!(
                "parte inválida para arquivo '{caminho}': {parte}/{partes}"
            ));
        }

        let bytes = STANDARD
            .decode(dados_base64.as_bytes())
            .map_err(|e| format!("base64 inválido: {e}"))?;

        let pastas_proc = self.pastas.para_processo(processo_id)?;
        let config_abs = garantir_absoluto(&pastas_proc.config);
        let processos_dir = self.pastas.processos.clone();
        let proc_raiz = pastas_proc.raiz.clone();

        {
            let guarda = self.estado.lock().await;
            if guarda.ativos.contains_key(processo_id)
                || guarda.reservados.contains(processo_id)
                || guarda.encerrados_recentes.iter().any(|id| id == processo_id)
            {
                return Err(format!(
                    "quadro arquivo recebido após abertura/encerramento de '{processo_id}'"
                ));
            }
            if !guarda.bytes_arquivo_processo.contains_key(processo_id)
                && guarda.bytes_arquivo_processo.len() >= MAX_PLUGINS_EM_MONTAGEM
            {
                return Err("limite de processos pendentes com arquivo atingido".into());
            }
            let atual = guarda
                .bytes_arquivo_processo
                .get(processo_id)
                .copied()
                .unwrap_or(0);
            let novo_total = atual
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho de arquivo do processo".to_string())?;
            if novo_total > TETO_ARQUIVO_PROCESSO_BYTES {
                return Err(format!(
                    "cota de 256 MiB de arquivo por processo excedida para '{processo_id}'"
                ));
            }
            let total_global: u64 = guarda
                .bytes_arquivo_processo
                .values()
                .try_fold(0u64, |acc, &v| acc.checked_add(v))
                .ok_or_else(|| "estouro de tamanho global de arquivos pendentes".to_string())?;
            let novo_total_global = total_global
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho global de arquivos pendentes".to_string())?;
            if novo_total_global > self.teto_arquivo_global_bytes {
                return Err("cota global de 512 MiB de arquivos pendentes excedida".into());
            }
        }

        if parte == 0 {
            let processos_c = processos_dir.clone();
            let proc_raiz_c = proc_raiz.clone();
            let config_c = config_abs.clone();
            let caminho_c = caminho.to_string();
            let bytes_validar = if partes == 1 { Some(bytes.clone()) } else { None };
            tokio::task::spawn_blocking(move || {
                verificar_pasta_sem_reparse_se_existir(&processos_c)?;
                verificar_pasta_sem_reparse_se_existir(&proc_raiz_c)?;
                std::fs::create_dir_all(&proc_raiz_c).map_err(|e| {
                    format!(
                        "falha ao criar pasta do processo '{}': {e}",
                        proc_raiz_c.display()
                    )
                })?;
                let cwd = CwdSeguro::abrir_em(&config_c)?;
                let destino = cwd.proteger(&caminho_c, true)?;
                if let Some(conteudo) = bytes_validar {
                    destino.gravar(&conteudo)?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|e| format!("falha interna ao gravar arquivo: {e}"))??;
        }

        let chave = (processo_id.to_string(), caminho.to_string());
        let dados_para_gravar = {
            let mut guarda = self.estado.lock().await;
            if guarda.ativos.contains_key(processo_id)
                || guarda.reservados.contains(processo_id)
                || guarda.encerrados_recentes.iter().any(|id| id == processo_id)
            {
                return Err(format!(
                    "quadro arquivo recebido após abertura/encerramento de '{processo_id}'"
                ));
            }
            let atual = guarda
                .bytes_arquivo_processo
                .get(processo_id)
                .copied()
                .unwrap_or(0);
            let novo_total = atual
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho de arquivo do processo".to_string())?;
            if novo_total > TETO_ARQUIVO_PROCESSO_BYTES {
                return Err(format!(
                    "cota de 256 MiB de arquivo por processo excedida para '{processo_id}'"
                ));
            }
            let total_global: u64 = guarda
                .bytes_arquivo_processo
                .values()
                .try_fold(0u64, |acc, &v| acc.checked_add(v))
                .ok_or_else(|| "estouro de tamanho global de arquivos pendentes".to_string())?;
            let novo_total_global = total_global
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho global de arquivos pendentes".to_string())?;
            if novo_total_global > self.teto_arquivo_global_bytes {
                return Err("cota global de 512 MiB de arquivos pendentes excedida".into());
            }

            if partes == 1 {
                guarda.arquivos_parciais.remove(&chave);
                guarda
                    .bytes_arquivo_processo
                    .insert(processo_id.to_string(), novo_total);
                None
            } else if parte == 0 {
                guarda
                    .bytes_arquivo_processo
                    .insert(processo_id.to_string(), novo_total);
                guarda.arquivos_parciais.insert(
                    chave,
                    MontagemArquivo {
                        proxima_parte: 1,
                        partes,
                        dados: bytes,
                    },
                );
                None
            } else {
                let concluido = {
                    let Some(montagem) = guarda.arquivos_parciais.get_mut(&chave) else {
                        return Err(format!(
                            "parte {parte} recebida sem parte 0 para '{caminho}'"
                        ));
                    };
                    if montagem.partes != partes || montagem.proxima_parte != parte {
                        return Err(format!(
                            "parte fora de ordem para '{caminho}' (esperada {}/{}, recebida {parte}/{partes})",
                            montagem.proxima_parte, montagem.partes
                        ));
                    }
                    montagem.dados.extend_from_slice(&bytes);
                    montagem.proxima_parte += 1;
                    montagem.proxima_parte == montagem.partes
                };
                guarda
                    .bytes_arquivo_processo
                    .insert(processo_id.to_string(), novo_total);
                if concluido {
                    guarda.arquivos_parciais.remove(&chave).map(|m| m.dados)
                } else {
                    None
                }
            }
        };

        if let Some(dados_completos) = dados_para_gravar {
            let caminho_c = caminho.to_string();
            tokio::task::spawn_blocking(move || {
                let cwd = CwdSeguro::abrir_em(&config_abs)?;
                let destino = cwd.proteger(&caminho_c, true)?;
                destino.gravar(&dados_completos)
            })
            .await
            .map_err(|e| format!("falha interna ao concluir arquivo: {e}"))??;
        }

        Ok(())
    }

    async fn tratar_plugin(
        &self,
        hash: &str,
        caminho: &str,
        parte: u32,
        partes: u32,
        dados_base64: &str,
    ) -> Result<(), String> {
        validar_hash_plugin(&self.pastas.plugins, hash)?;
        if partes == 0 || parte >= partes {
            return Err(format!(
                "parte inválida para plugin '{hash}/{caminho}': {parte}/{partes}"
            ));
        }

        let bytes = STANDARD
            .decode(dados_base64.as_bytes())
            .map_err(|e| format!("base64 inválido: {e}"))?;

        let pasta_parcial =
            pastas::juntar_seguro(&self.pastas.plugins, &format!("{hash}.parcial"))?;
        let pasta_parcial_abs = garantir_absoluto(&pasta_parcial);
        let plugins_dir = self.pastas.plugins.clone();

        {
            let guarda = self.estado.lock().await;
            if !guarda.plugins_em_montagem.contains_key(hash)
                && guarda.plugins_em_montagem.len() >= MAX_PLUGINS_EM_MONTAGEM
            {
                return Err(format!(
                    "limite de {MAX_PLUGINS_EM_MONTAGEM} plugins em montagem excedido"
                ));
            }
            let atual = guarda
                .plugins_em_montagem
                .get(hash)
                .map(|m| m.total_bytes)
                .unwrap_or(0);
            let novo_total = atual
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho do plugin".to_string())?;
            if novo_total > TETO_PLUGIN_HASH_BYTES {
                return Err(format!(
                    "cota de 64 MiB por hash excedida para plugin '{hash}'"
                ));
            }
        }

        self.garantir_cota_plugins_disco(Some(hash), bytes.len() as u64)
            .await?;

        if parte == 0 {
            let plugins_c = plugins_dir.clone();
            let parcial_c = pasta_parcial_abs.clone();
            let caminho_c = caminho.to_string();
            let bytes_validar = if partes == 1 { Some(bytes.clone()) } else { None };
            tokio::task::spawn_blocking(move || {
                verificar_pasta_sem_reparse_se_existir(&plugins_c)?;
                let cwd = CwdSeguro::abrir_em(&parcial_c)?;
                let destino = cwd.proteger(&caminho_c, true)?;
                if let Some(conteudo) = bytes_validar {
                    destino.gravar(&conteudo)?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|e| format!("falha interna ao gravar plugin: {e}"))??;
        }

        let dados_para_gravar = {
            let mut guarda = self.estado.lock().await;
            if !guarda.plugins_em_montagem.contains_key(hash)
                && guarda.plugins_em_montagem.len() >= MAX_PLUGINS_EM_MONTAGEM
            {
                return Err(format!(
                    "limite de {MAX_PLUGINS_EM_MONTAGEM} plugins em montagem excedido"
                ));
            }
            let montagem = guarda
                .plugins_em_montagem
                .entry(hash.to_string())
                .or_default();
            let novo_total = montagem
                .total_bytes
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| "estouro de tamanho do plugin".to_string())?;
            if novo_total > TETO_PLUGIN_HASH_BYTES {
                return Err(format!(
                    "cota de 64 MiB por hash excedida para plugin '{hash}'"
                ));
            }

            if partes == 1 {
                montagem.parciais.remove(caminho);
                montagem.total_bytes = novo_total;
                None
            } else if parte == 0 {
                montagem.total_bytes = novo_total;
                montagem.parciais.insert(
                    caminho.to_string(),
                    MontagemArquivo {
                        proxima_parte: 1,
                        partes,
                        dados: bytes,
                    },
                );
                None
            } else {
                let concluido = {
                    let Some(arq) = montagem.parciais.get_mut(caminho) else {
                        return Err(format!(
                            "parte {parte} recebida sem parte 0 para plugin '{hash}/{caminho}'"
                        ));
                    };
                    if arq.partes != partes || arq.proxima_parte != parte {
                        return Err(format!(
                            "parte fora de ordem para plugin '{hash}/{caminho}' (esperada {}/{}, recebida {parte}/{partes})",
                            arq.proxima_parte, arq.partes
                        ));
                    }
                    arq.dados.extend_from_slice(&bytes);
                    arq.proxima_parte += 1;
                    arq.proxima_parte == arq.partes
                };
                montagem.total_bytes = novo_total;
                if concluido {
                    montagem.parciais.remove(caminho).map(|m| m.dados)
                } else {
                    None
                }
            }
        };

        if let Some(dados_completos) = dados_para_gravar {
            let caminho_c = caminho.to_string();
            tokio::task::spawn_blocking(move || {
                let cwd = CwdSeguro::abrir_em(&pasta_parcial_abs)?;
                let destino = cwd.proteger(&caminho_c, true)?;
                destino.gravar(&dados_completos)
            })
            .await
            .map_err(|e| format!("falha interna ao concluir plugin: {e}"))??;
        }

        Ok(())
    }

    async fn tratar_plugin_pronto(&self, hash: &str) -> Result<(), String> {
        validar_hash_plugin(&self.pastas.plugins, hash)?;

        let pendentes = {
            let mut guarda = self.estado.lock().await;
            guarda
                .plugins_em_montagem
                .remove(hash)
                .map(|m| !m.parciais.is_empty())
                .unwrap_or(false)
        };
        if pendentes {
            return Err(format!(
                "plugin '{hash}' possui arquivos com partes pendentes"
            ));
        }

        let pasta_parcial =
            pastas::juntar_seguro(&self.pastas.plugins, &format!("{hash}.parcial"))?;
        let pasta_final = pastas::juntar_seguro(&self.pastas.plugins, hash)?;

        let parcial_existe = tokio::fs::try_exists(&pasta_parcial)
            .await
            .map_err(|e| format!("falha ao inspecionar '{hash}.parcial': {e}"))?;

        if parcial_existe {
            verificar_pasta_sem_reparse_se_existir(&pasta_parcial)?;
            verificar_pasta_sem_reparse_se_existir(&pasta_final)?;
            if tokio::fs::try_exists(&pasta_final).await.unwrap_or(false) {
                tokio::fs::remove_dir_all(&pasta_final)
                    .await
                    .map_err(|e| format!("falha ao substituir plugin antigo '{hash}': {e}"))?;
            }
            tokio::fs::rename(&pasta_parcial, &pasta_final)
                .await
                .map_err(|e| format!("falha ao renomear plugin '{hash}': {e}"))?;
        } else if !tokio::fs::try_exists(&pasta_final).await.unwrap_or(false) {
            return Err(format!("pasta parcial do plugin '{hash}' não existe"));
        }

        if let Ok(mut mapa) = self.plugins.lock() {
            mapa.insert(hash.to_string(), pasta_final);
        }
        {
            let mut guarda = self.estado.lock().await;
            guarda.seq_uso_plugin = guarda.seq_uso_plugin.saturating_add(1);
            let seq = guarda.seq_uso_plugin;
            guarda.uso_plugins.insert(hash.to_string(), seq);
        }
        if let Err(e) = self.garantir_cota_plugins_disco(Some(hash), 0).await {
            crate::log_warn!("motor/processos: {e}");
        }
        Ok(())
    }

    async fn garantir_cota_plugins_disco(
        &self,
        hash_protegido_atual: Option<&str>,
        bytes_novos: u64,
    ) -> Result<(), String> {
        let _trava_cota = self.trava_cota_plugins.lock().await;
        let plugins_dir = self.pastas.plugins.clone();
        let inventario = tokio::task::spawn_blocking(move || inspecionar_plugins_disco(&plugins_dir))
            .await
            .map_err(|e| format!("falha ao inspecionar cota de plugins em disco: {e}"))?;

        let mut total_bytes = inventario.total_bytes;
        if total_bytes.saturating_add(bytes_novos) <= self.teto_plugins_disco_bytes {
            return Ok(());
        }

        let mut para_remover: Vec<(String, PathBuf)> = Vec::new();
        {
            let mut guarda = self.estado.lock().await;
            let mut protegidos: HashSet<String> = guarda
                .plugins_em_uso_por_processo
                .values()
                .flat_map(|set| set.iter().cloned())
                .collect();
            for h in guarda.plugins_em_montagem.keys() {
                protegidos.insert(h.clone());
            }
            if let Some(h) = hash_protegido_atual {
                protegidos.insert(h.to_string());
            }

            for (hash_parcial, caminho, tamanho) in inventario.parciais {
                if total_bytes.saturating_add(bytes_novos) <= self.teto_plugins_disco_bytes {
                    break;
                }
                if guarda.plugins_em_montagem.contains_key(&hash_parcial)
                    || hash_protegido_atual == Some(hash_parcial.as_str())
                {
                    continue;
                }
                total_bytes = total_bytes.saturating_sub(tamanho);
                para_remover.push((format!("{hash_parcial}.parcial"), caminho));
            }

            if total_bytes.saturating_add(bytes_novos) > self.teto_plugins_disco_bytes {
                let mut candidatos: Vec<(u64, String, PathBuf, u64)> = inventario
                    .prontos
                    .into_iter()
                    .filter(|(hash, _, _)| !protegidos.contains(hash))
                    .map(|(hash, caminho, tamanho)| {
                        let rank = guarda.uso_plugins.get(&hash).copied().unwrap_or(0);
                        (rank, hash, caminho, tamanho)
                    })
                    .collect();
                candidatos.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

                let mut mapa_plugins = self.plugins.lock().ok();
                for (_rank, hash, caminho, tamanho) in candidatos {
                    if total_bytes.saturating_add(bytes_novos) <= self.teto_plugins_disco_bytes {
                        break;
                    }
                    if let Some(ref mut mapa) = mapa_plugins {
                        mapa.remove(&hash);
                    }
                    guarda.uso_plugins.remove(&hash);
                    total_bytes = total_bytes.saturating_sub(tamanho);
                    para_remover.push((hash, caminho));
                }
            }
        }

        if !para_remover.is_empty() {
            tokio::task::spawn_blocking(move || {
                for (rotulo, caminho) in para_remover {
                    if let Err(e) = std::fs::remove_dir_all(&caminho) {
                        crate::log_warn!(
                            "motor/processos: falha ao remover plugin '{rotulo}' pela cota global: {e}"
                        );
                    }
                }
            })
            .await
            .map_err(|e| format!("falha ao remover plugins antigos em disco: {e}"))?;
        }

        if total_bytes.saturating_add(bytes_novos) > self.teto_plugins_disco_bytes {
            return Err("cota global de 1 GiB de plugins em disco excedida".into());
        }
        Ok(())
    }

    async fn limpar_pre_abertura(&self, processo_id: &str) {
        let mut guarda = self.estado.lock().await;
        guarda.reservados.remove(processo_id);
        guarda.filas_pendentes.remover(processo_id);
        guarda.bytes_arquivo_processo.remove(processo_id);
        guarda.plugins_em_uso_por_processo.remove(processo_id);
        guarda
            .arquivos_parciais
            .retain(|(id, _), _| id != processo_id);
    }

    async fn tratar_abrir(
        &self,
        processo_id: String,
        versao_do_claude: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: String,
    ) {
        if let Err(e) = validar_processo_id(&processo_id) {
            self.enviar_falha(processo_id, MotivoDaFalhaNoComputador::Politica, Some(e))
                .await;
            return;
        }

        let pastas_proc = match self.pastas.para_processo(&processo_id) {
            Ok(p) => p,
            Err(e) => {
                self.enviar_falha(processo_id, MotivoDaFalhaNoComputador::Politica, Some(e))
                    .await;
                return;
            }
        };

        {
            let mut guarda = self.estado.lock().await;
            if guarda.ativos.contains_key(&processo_id)
                || guarda.reservados.contains(&processo_id)
            {
                self.enviar_falha(
                    processo_id,
                    MotivoDaFalhaNoComputador::Erro,
                    Some("processoId já está em execução".into()),
                )
                .await;
                return;
            }
            if guarda.ativos.len() + guarda.reservados.len() >= MAX_PROCESSOS as usize {
                guarda.filas_pendentes.remover(&processo_id);
                guarda.bytes_arquivo_processo.remove(&processo_id);
                guarda
                    .arquivos_parciais
                    .retain(|(id, _), _| id != &processo_id);
                drop(guarda);
                let _ = pastas_proc.apagar();
                self.enviar_falha(
                    processo_id,
                    MotivoDaFalhaNoComputador::Ocupado,
                    Some("limite de processos atingido".into()),
                )
                .await;
                return;
            }
            guarda.reservados.insert(processo_id.clone());
        }

        let resultado = self
            .preparar_e_abrir(
                &processo_id,
                &versao_do_claude,
                &args,
                &env,
                &cwd,
                pastas_proc.clone(),
            )
            .await;

        if let Err((motivo, detalhe)) = resultado {
            self.limpar_pre_abertura(&processo_id).await;
            if let Err(e) = pastas_proc.apagar() {
                crate::log_warn!(
                    "motor/processos: falha ao apagar pastas do processo '{processo_id}' após erro: {e}"
                );
            }
            self.enviar_falha(processo_id, motivo, Some(detalhe)).await;
        }
    }

    async fn verificar_rede_para_abertura(&self) -> Result<(), (MotivoDaFalhaNoComputador, String)> {
        #[cfg(test)]
        if let Some(ref verificador) = self.verificador_rede_teste {
            return verificador()
                .map_err(|detalhe| (MotivoDaFalhaNoComputador::Politica, detalhe));
        }

        let cache = Arc::clone(&self.cache_firewall);
        let res = tokio::task::spawn_blocking(move || verificar_rede_e_firewall(&cache))
            .await
            .map_err(|e| {
                (
                    MotivoDaFalhaNoComputador::Erro,
                    format!("falha ao verificar política de rede: {e}"),
                )
            })?;

        res.map_err(|detalhe| (MotivoDaFalhaNoComputador::Politica, detalhe))
    }

    async fn preparar_e_abrir(
        &self,
        processo_id: &str,
        versao_do_claude: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &str,
        pastas_proc: PastasDoProcesso,
    ) -> Result<(), (MotivoDaFalhaNoComputador, String)> {
        if !claude::pronto(&self.pastas, versao_do_claude) {
            return Err((
                MotivoDaFalhaNoComputador::ClaudeAusente,
                format!("Claude {versao_do_claude} não está pronto"),
            ));
        }

        if !terminal::pronto(&self.pastas) {
            return Err((
                MotivoDaFalhaNoComputador::ClaudeAusente,
                format!(
                    "Terminal PowerShell {} não está pronto",
                    terminal::VERSAO
                ),
            ));
        }

        self.verificar_rede_para_abertura().await?;

        let isolamento = match self.isolamento.as_ref() {
            Ok(iso) => iso,
            Err(msg) => {
                return Err((
                    MotivoDaFalhaNoComputador::Erro,
                    format!("isolamento indisponível: {msg}"),
                ));
            }
        };

        let exe_conferido = claude::abrir_conferido(&self.pastas, versao_do_claude).map_err(|e| {
            (
                MotivoDaFalhaNoComputador::Erro,
                format!("falha ao conferir claude.exe: {e}"),
            )
        })?;

        verificar_pasta_sem_reparse_se_existir(&self.pastas.processos)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;
        verificar_pasta_sem_reparse_se_existir(&pastas_proc.raiz)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;
        verificar_pasta_sem_reparse_se_existir(&pastas_proc.config)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

        pastas_proc.criar().map_err(|e| {
            (
                MotivoDaFalhaNoComputador::Erro,
                format!("falha ao criar pastas do processo: {e}"),
            )
        })?;

        let hashes_usados = extrair_hashes_plugins(args, env);
        let plugins_snapshot = {
            let mut guarda = self.estado.lock().await;
            let mapa = self
                .plugins
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default();
            for hash in &hashes_usados {
                if mapa.contains_key(hash) {
                    guarda.seq_uso_plugin = guarda.seq_uso_plugin.saturating_add(1);
                    let seq = guarda.seq_uso_plugin;
                    guarda.uso_plugins.insert(hash.clone(), seq);
                }
            }
            guarda
                .plugins_em_uso_por_processo
                .insert(processo_id.to_string(), hashes_usados);
            mapa
        };

        let contexto = preparar_contexto_abertura(
            args,
            env,
            cwd,
            &pastas_proc,
            &self.pastas,
            &plugins_snapshot,
            &self.url_ws,
        )?;

        let mut vaga = isolamento.reservar().map_err(|e| {
            (
                MotivoDaFalhaNoComputador::Ocupado,
                format!("falha ao reservar vaga de isolamento: {e}"),
            )
        })?;

        if let Err(e) = vaga.conceder(&pastas_proc, &contexto.cwd_abs) {
            encerrar_vaga_com_log(vaga, processo_id);
            return Err((
                MotivoDaFalhaNoComputador::Politica,
                format!("falha ao conceder ACLs de isolamento: {e}"),
            ));
        }

        let mut proc_isolado = match vaga.abrir(
            exe_conferido.caminho(),
            &contexto.args_finais,
            &contexto.cwd_abs,
            &contexto.env_final,
        ) {
            Ok(proc_isolado) => proc_isolado,
            Err(e) => {
                encerrar_vaga_com_log(vaga, processo_id);
                return Err((
                    MotivoDaFalhaNoComputador::Erro,
                    format!("falha ao abrir claude.exe: {e}"),
                ));
            }
        };

        drop(exe_conferido);

        let pid = proc_isolado.pid();

        let (child_stdin, child_stdout, child_stderr) = match (
            proc_isolado.stdin.take(),
            proc_isolado.stdout.take(),
            proc_isolado.stderr.take(),
        ) {
            (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
            (stdin, stdout, _) => {
                let _ = proc_isolado.matar();
                proc_isolado.fechar_job();
                drop(proc_isolado);
                encerrar_vaga_com_log(vaga, processo_id);
                let ausente = if stdin.is_none() {
                    "stdin"
                } else if stdout.is_none() {
                    "stdout"
                } else {
                    "stderr"
                };
                return Err((
                    MotivoDaFalhaNoComputador::Erro,
                    format!("pipe {ausente} do processo não disponível"),
                ));
            }
        };

        if let Err(e) = proc_isolado.retomar() {
            let _ = proc_isolado.matar();
            proc_isolado.fechar_job();
            drop(proc_isolado);
            encerrar_vaga_com_log(vaga, processo_id);
            return Err((
                MotivoDaFalhaNoComputador::Erro,
                format!("falha ao retomar claude.exe: {e}"),
            ));
        }

        let proc_isolado = Arc::new(proc_isolado);

        let (canal_stdin, stdin_rx, bytes_stdin_fila) = CanalStdin::novo(self.teto_stdin_bytes);
        let (morte_tx, morte_rx) = mpsc::unbounded_channel();
        let (encerrado_tx, encerrado_rx) = watch::channel(false);

        let stdin_task = iniciar_escritor_stdin(
            child_stdin,
            stdin_rx,
            bytes_stdin_fila,
            processo_id.to_string(),
        );
        let stdout_task = iniciar_leitor_linha(
            child_stdout,
            processo_id.to_string(),
            self.saida.clone(),
            ModoLeitor::Stdout(morte_tx.clone()),
        );
        let stderr_task = iniciar_leitor_linha(
            child_stderr,
            processo_id.to_string(),
            self.saida.clone(),
            ModoLeitor::Stderr,
        );

        let cwd_seguro = Arc::new(contexto.cwd_seguro);
        let transferencias = EstadoTransferenciasProcesso::novo();

        {
            let mut guarda = self.estado.lock().await;
            guarda.reservados.remove(processo_id);
            guarda.bytes_arquivo_processo.remove(processo_id);
            guarda
                .arquivos_parciais
                .retain(|(id, _), _| id != processo_id);

            if let Some(pendentes) = guarda.filas_pendentes.remover(processo_id) {
                for item in pendentes {
                    if !canal_stdin.enviar_item(item, &morte_tx, processo_id) {
                        break;
                    }
                }
            }

            guarda.ativos.insert(
                processo_id.to_string(),
                ProcessoAtivo {
                    stdin: canal_stdin,
                    morte_tx,
                    encerrado: encerrado_rx,
                    cwd_seguro,
                    transferencias,
                },
            );
            let _ = self.contagem_tx.send(guarda.ativos.len() as u32);
        }

        let _ = self
            .saida
            .send(MensagemDoComputador::Aberto {
                processo_id: processo_id.to_string(),
                pid,
                config_dir: contexto.config_abs.to_string_lossy().into_owned(),
            })
            .await;

        let gerenciador = self.clone();
        let id_proc = processo_id.to_string();
        tokio::spawn(async move {
            let (resultado, motivo_morte) = esperar_processo(Arc::clone(&proc_isolado), morte_rx).await;

            proc_isolado.fechar_job();
            stdin_task.abort();

            let stdout_abort = stdout_task.abort_handle();
            let stderr_abort = stderr_task.abort_handle();
            let leitores = tokio::time::timeout(PRAZO_LEITORES_SAIDA, async {
                let _ = tokio::join!(stdout_task, stderr_task);
            })
            .await;
            if leitores.is_err() {
                crate::log_warn!(
                    "motor/processos: prazo de {} s esgotado aguardando leitores de '{id_proc}'",
                    PRAZO_LEITORES_SAIDA.as_secs()
                );
                stdout_abort.abort();
                stderr_abort.abort();
            }

            let codigo = match resultado {
                Ok(c) => c,
                Err(e) => {
                    crate::log_warn!(
                        "motor/processos: erro ao aguardar saída de '{id_proc}': {e}"
                    );
                    None
                }
            };

            gerenciador.registrar_saida(&id_proc).await;

            match tokio::task::spawn_blocking(move || {
                let res_vaga = vaga.encerrar();
                let res_pastas = pastas_proc.apagar();
                (res_vaga, res_pastas)
            })
            .await
            {
                Ok((res_vaga, res_pastas)) => {
                    if let Err(e) = res_vaga {
                        crate::log_warn!(
                            "motor/processos: falha ao encerrar vaga de '{id_proc}': {e}"
                        );
                    }
                    if let Err(e) = res_pastas {
                        crate::log_warn!(
                            "motor/processos: falha ao apagar pastas de '{id_proc}': {e}"
                        );
                    }
                }
                Err(e) => {
                    crate::log_warn!(
                        "motor/processos: falha ao aguardar limpeza de '{id_proc}': {e}"
                    );
                }
            }

            let _ = gerenciador
                .saida
                .send(MensagemDoComputador::Saiu {
                    processo_id: id_proc.clone(),
                    codigo,
                    sinal: None,
                    motivo: motivo_morte,
                })
                .await;

            let _ = encerrado_tx.send(true);
        });

        Ok(())
    }

    async fn registrar_saida(&self, processo_id: &str) {
        let ativo = {
            let mut guarda = self.estado.lock().await;
            let ativo = guarda.ativos.remove(processo_id);
            guarda.filas_pendentes.remover(processo_id);
            guarda.bytes_arquivo_processo.remove(processo_id);
            guarda.plugins_em_uso_por_processo.remove(processo_id);
            guarda
                .arquivos_parciais
                .retain(|(id, _), _| id != processo_id);
            if guarda.encerrados_recentes.len() >= LIMITE_HISTORICO_ENCERRADOS {
                guarda.encerrados_recentes.pop_front();
            }
            guarda.encerrados_recentes.push_back(processo_id.to_string());
            let _ = self.contagem_tx.send(guarda.ativos.len() as u32);
            ativo
        };

        if let Some(ativo) = ativo {
            ativo.transferencias.cancelar_e_aguardar().await;
        }
    }

    async fn obter_contexto_cwd(
        &self,
        processo_id: &str,
    ) -> Option<(Arc<CwdSeguro>, Arc<EstadoTransferenciasProcesso>)> {
        let guarda = self.estado.lock().await;
        guarda
            .ativos
            .get(processo_id)
            .map(|ativo| (Arc::clone(&ativo.cwd_seguro), Arc::clone(&ativo.transferencias)))
    }

    async fn enviar_erro_cwd(&self, processo_id: String, pedido_id: String, erro: String) {
        let _ = self
            .saida
            .send(MensagemDoComputador::ErroCwd {
                processo_id,
                pedido_id,
                erro,
            })
            .await;
    }

    async fn tratar_arquivo_do_cwd(
        &self,
        processo_id: String,
        pedido_id: String,
        pedido: PedidoArquivoCwd,
    ) {
        let Some((cwd_seguro, transferencias)) = self.obter_contexto_cwd(&processo_id).await else {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo não está ativo".into())
                .await;
            return;
        };

        if *transferencias.cancelado.borrow() {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo encerrado".into())
                .await;
            return;
        }

        let mut uploads = transferencias.uploads.lock().await;
        if let Some(tx) = uploads.get(&pedido_id) {
            if pedido.parte == 0 {
                uploads.remove(&pedido_id);
                drop(uploads);
                self.enviar_erro_cwd(
                    processo_id,
                    pedido_id,
                    "pedidoId duplicado já em andamento".into(),
                )
                .await;
                return;
            }
            let enviado = tx.send(pedido);
            drop(uploads);
            if enviado.is_err() {
                self.enviar_erro_cwd(
                    processo_id,
                    pedido_id,
                    "transferência já encerrada".into(),
                )
                .await;
            }
            return;
        }

        if pedido.parte != 0 {
            drop(uploads);
            self.enviar_erro_cwd(
                processo_id,
                pedido_id,
                format!("parte {} recebida fora de ordem", pedido.parte),
            )
            .await;
            return;
        }

        if uploads.len() >= MAX_UPLOADS_POR_PROCESSO {
            drop(uploads);
            self.enviar_erro_cwd(
                processo_id,
                pedido_id,
                format!("limite de {MAX_UPLOADS_POR_PROCESSO} uploads simultâneos por processo atingido"),
            )
            .await;
            return;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        uploads.insert(pedido_id.clone(), tx);
        drop(uploads);

        let transferencias_clone = Arc::clone(&transferencias);
        let saida = self.saida.clone();
        let prazo = self.prazo_cwd;
        let handle = tokio::spawn(executar_upload_cwd(
            processo_id,
            pedido_id,
            pedido,
            rx,
            cwd_seguro,
            transferencias_clone,
            saida,
            prazo,
        ));
        transferencias.registrar_tarefa(handle).await;
    }

    async fn tratar_listar_cwd(&self, processo_id: String, pedido_id: String) {
        let Some((cwd_seguro, transferencias)) = self.obter_contexto_cwd(&processo_id).await else {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo não está ativo".into())
                .await;
            return;
        };

        if *transferencias.cancelado.borrow() {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo encerrado".into())
                .await;
            return;
        }

        let Ok(permissao_listagem) = Arc::clone(&transferencias.listagens_semaforo).try_acquire_owned()
        else {
            self.enviar_erro_cwd(
                processo_id,
                pedido_id,
                format!(
                    "limite de {MAX_LISTAGENS_POR_PROCESSO} listagens simultâneas por processo atingido"
                ),
            )
            .await;
            return;
        };

        let cancelar_rx = transferencias.cancelado.subscribe();
        let transferencias_clone = Arc::clone(&transferencias);
        let saida = self.saida.clone();
        let handle = tokio::spawn(async move {
            let _permissao = permissao_listagem;
            let resultado = tokio::task::spawn_blocking(move || {
                listar_cwd_sincrono(&cwd_seguro, &cancelar_rx)
            })
            .await;

            if *transferencias_clone.cancelado.borrow() {
                return;
            }

            let msg = match resultado {
                Ok(Ok(itens)) => MensagemDoComputador::ListaCwd {
                    processo_id,
                    pedido_id,
                    itens,
                },
                Ok(Err(erro)) => MensagemDoComputador::ErroCwd {
                    processo_id,
                    pedido_id,
                    erro,
                },
                Err(e) => MensagemDoComputador::ErroCwd {
                    processo_id,
                    pedido_id,
                    erro: format!("falha interna ao listar cwd: {e}"),
                },
            };
            let _ = saida.send(msg).await;
        });
        transferencias.registrar_tarefa(handle).await;
    }

    async fn tratar_ler_cwd(
        &self,
        processo_id: String,
        pedido_id: String,
        caminho: String,
        bytes: u64,
        sha256: String,
    ) {
        let Some((cwd_seguro, transferencias)) = self.obter_contexto_cwd(&processo_id).await else {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo não está ativo".into())
                .await;
            return;
        };

        if *transferencias.cancelado.borrow() {
            self.enviar_erro_cwd(processo_id, pedido_id, "processo encerrado".into())
                .await;
            return;
        }

        let Ok(permissao_leitura) = Arc::clone(&transferencias.leituras_semaforo).try_acquire_owned()
        else {
            self.enviar_erro_cwd(
                processo_id,
                pedido_id,
                format!(
                    "limite de {MAX_LEITURAS_POR_PROCESSO} leituras simultâneas por processo atingido"
                ),
            )
            .await;
            return;
        };

        let cancelar_rx = transferencias.cancelado.subscribe();
        let transferencias_clone = Arc::clone(&transferencias);
        let saida = self.saida.clone();
        let handle = tokio::spawn(async move {
            let _permissao = permissao_leitura;
            let resultado = tokio::task::spawn_blocking(move || {
                ler_cwd_sincrono(&cwd_seguro, &caminho, bytes, &sha256)
            })
            .await;

            if *transferencias_clone.cancelado.borrow() {
                return;
            }

            match resultado {
                Ok(Ok(conteudo)) => {
                    if conteudo.is_empty() {
                        let _ = saida
                            .send(MensagemDoComputador::PedacoDoCwd {
                                processo_id,
                                pedido_id,
                                parte: 0,
                                partes: 1,
                                base64: String::new(),
                            })
                            .await;
                        return;
                    }

                    let partes = conteudo.len().div_ceil(protocolo::PEDACO_DO_TUNEL_BYTES) as u32;
                    for (idx, fatia) in conteudo.chunks(protocolo::PEDACO_DO_TUNEL_BYTES).enumerate()
                    {
                        if *cancelar_rx.borrow() {
                            break;
                        }
                        if saida
                            .send(MensagemDoComputador::PedacoDoCwd {
                                processo_id: processo_id.clone(),
                                pedido_id: pedido_id.clone(),
                                parte: idx as u32,
                                partes,
                                base64: STANDARD.encode(fatia),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Ok(Err(erro)) => {
                    let _ = saida
                        .send(MensagemDoComputador::ErroCwd {
                            processo_id,
                            pedido_id,
                            erro,
                        })
                        .await;
                }
                Err(e) => {
                    let _ = saida
                        .send(MensagemDoComputador::ErroCwd {
                            processo_id,
                            pedido_id,
                            erro: format!("falha interna ao ler cwd: {e}"),
                        })
                        .await;
                }
            }
        });
        transferencias.registrar_tarefa(handle).await;
    }

    async fn enfileirar_stdin(&self, processo_id: &str, item: ItemDeStdin) {
        if let Err(e) = validar_processo_id(processo_id) {
            crate::log_warn!("motor/processos: stdin ignorado para processoId inválido: {e}");
            return;
        }

        let mut guarda = self.estado.lock().await;
        if let Some(ativo) = guarda.ativos.get(processo_id) {
            let stdin = Arc::clone(&ativo.stdin);
            let morte_tx = ativo.morte_tx.clone();
            drop(guarda);
            stdin.enviar_item(item, &morte_tx, processo_id);
            return;
        }
        if guarda.encerrados_recentes.iter().any(|id| id == processo_id) {
            return;
        }
        if let Err(motivo) = guarda.filas_pendentes.enfileirar(processo_id, item) {
            crate::log_warn!("motor/processos: {motivo} ('{processo_id}')");
        }
    }

    async fn tratar_matar(&self, processo_id: &str, sinal: SinalDeMorte) {
        let guarda = self.estado.lock().await;
        let Some(ativo) = guarda.ativos.get(processo_id) else {
            return;
        };

        ativo.stdin.fechar();
        let cmd = match sinal {
            SinalDeMorte::Sigterm => ComandoMorte::Term,
            SinalDeMorte::Sigkill => ComandoMorte::Kill,
        };
        let _ = ativo.morte_tx.send(cmd);
    }

    async fn enviar_falha(
        &self,
        processo_id: String,
        motivo: MotivoDaFalhaNoComputador,
        detalhe: Option<String>,
    ) {
        let _ = self
            .saida
            .send(MensagemDoComputador::Falha {
                processo_id,
                motivo,
                detalhe,
            })
            .await;
    }
}

async fn esperar_processo(
    processo: Arc<ProcessoIsolado>,
    mut morte_rx: mpsc::UnboundedReceiver<ComandoMorte>,
) -> (Result<Option<i32>, String>, Option<String>) {
    let mut prazo_sigterm: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut espera = std::pin::pin!(processo.esperar());

    loop {
        tokio::select! {
            biased;
            cmd = morte_rx.recv() => {
                match cmd {
                    Some(ComandoMorte::Kill) => {
                        if let Err(e) = processo.matar() {
                            crate::log_warn!("motor/processos: falha ao matar processo: {e}");
                        }
                        return (espera.await, None);
                    }
                    Some(ComandoMorte::MatarComMotivo(motivo)) => {
                        if let Err(e) = processo.matar() {
                            crate::log_warn!("motor/processos: falha ao matar processo ({motivo}): {e}");
                        }
                        return (espera.await, Some(motivo));
                    }
                    Some(ComandoMorte::Term) => {
                        if prazo_sigterm.is_none() {
                            prazo_sigterm = Some(Box::pin(tokio::time::sleep(PRAZO_SIGTERM)));
                        }
                    }
                    None => {
                        return (espera.await, None);
                    }
                }
            }
            _ = async {
                match &mut prazo_sigterm {
                    Some(t) => t.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                prazo_sigterm = None;
                if let Err(e) = processo.matar() {
                    crate::log_warn!("motor/processos: falha ao encerrar processo após SIGTERM: {e}");
                }
                return (espera.await, None);
            }
            res = &mut espera => {
                let mut motivo = None;
                while let Ok(cmd) = morte_rx.try_recv() {
                    if let ComandoMorte::MatarComMotivo(m) = cmd {
                        motivo = Some(m);
                        break;
                    }
                }
                return (res, motivo);
            }
        }
    }
}

struct GuardaBytesStdin {
    contador: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for GuardaBytesStdin {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.contador.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

fn iniciar_escritor_stdin<W>(
    mut stdin: W,
    mut rx: mpsc::UnboundedReceiver<ItemDeStdin>,
    bytes_na_fila: Arc<AtomicUsize>,
    processo_id: String,
) -> tokio::task::JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            match item {
                ItemDeStdin::Dados(dados) => {
                    let _desconto = GuardaBytesStdin {
                        contador: Arc::clone(&bytes_na_fila),
                        bytes: dados.len(),
                    };
                    let filtrado = politica::filtrar_stdin(&dados);
                    if filtrado.is_empty() {
                        continue;
                    }
                    if let Err(e) = stdin.write_all(filtrado.as_bytes()).await {
                        crate::log_warn!(
                            "motor/processos: erro ao escrever stdin de '{processo_id}': {e}"
                        );
                        break;
                    }
                    if let Err(e) = stdin.flush().await {
                        crate::log_warn!(
                            "motor/processos: erro no flush stdin de '{processo_id}': {e}"
                        );
                        break;
                    }
                }
                ItemDeStdin::Fechar => {
                    let _ = stdin.shutdown().await;
                    break;
                }
            }
        }
    })
}

enum ModoLeitor {
    Stdout(mpsc::UnboundedSender<ComandoMorte>),
    Stderr,
}

enum LinhaLida {
    Eof,
    Dados(Vec<u8>),
    StdoutExcedeuTeto,
}

async fn ler_proxima_linha_limitada<R>(
    reader: &mut BufReader<R>,
    eh_stderr: bool,
) -> std::io::Result<LinhaLida>
where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut descartando_ate_nl = false;

    loop {
        let chunk = match reader.fill_buf().await {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };

        if chunk.is_empty() {
            if !descartando_ate_nl && buf.is_empty() {
                return Ok(LinhaLida::Eof);
            }
            if !eh_stderr && buf.len() > TETO_LINHA_STDOUT_BYTES {
                return Ok(LinhaLida::StdoutExcedeuTeto);
            }
            return Ok(LinhaLida::Dados(buf));
        }

        let pos_nl = chunk.iter().position(|&b| b == b'\n');

        if eh_stderr {
            if !descartando_ate_nl {
                match pos_nl {
                    Some(pos) => {
                        let fatia = &chunk[..pos];
                        let espaco = TETO_LINHA_STDERR_BYTES.saturating_sub(buf.len());
                        if fatia.len() <= espaco {
                            buf.extend_from_slice(fatia);
                            if buf.last() == Some(&b'\r') {
                                buf.pop();
                            }
                        } else {
                            buf.extend_from_slice(&fatia[..espaco]);
                        }
                        reader.consume(pos + 1);
                        return Ok(LinhaLida::Dados(buf));
                    }
                    None => {
                        let espaco = TETO_LINHA_STDERR_BYTES.saturating_sub(buf.len());
                        if chunk.len() <= espaco {
                            buf.extend_from_slice(chunk);
                        } else {
                            buf.extend_from_slice(&chunk[..espaco]);
                            descartando_ate_nl = true;
                        }
                        let consumido = chunk.len();
                        reader.consume(consumido);
                    }
                }
            } else {
                match pos_nl {
                    Some(pos) => {
                        reader.consume(pos + 1);
                        return Ok(LinhaLida::Dados(buf));
                    }
                    None => {
                        let consumido = chunk.len();
                        reader.consume(consumido);
                    }
                }
            }
        } else {
            match pos_nl {
                Some(pos) => {
                    let fatia = &chunk[..pos];
                    if buf.len().saturating_add(fatia.len()) > TETO_LINHA_STDOUT_BYTES + 1 {
                        reader.consume(pos + 1);
                        return Ok(LinhaLida::StdoutExcedeuTeto);
                    }
                    buf.extend_from_slice(fatia);
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    reader.consume(pos + 1);
                    if buf.len() > TETO_LINHA_STDOUT_BYTES {
                        return Ok(LinhaLida::StdoutExcedeuTeto);
                    }
                    return Ok(LinhaLida::Dados(buf));
                }
                None => {
                    let potencial = buf.len().saturating_add(chunk.len());
                    if potencial > TETO_LINHA_STDOUT_BYTES + 1
                        || (potencial == TETO_LINHA_STDOUT_BYTES + 1
                            && chunk.last() != Some(&b'\r'))
                    {
                        let consumido = chunk.len();
                        reader.consume(consumido);
                        return Ok(LinhaLida::StdoutExcedeuTeto);
                    }
                    buf.extend_from_slice(chunk);
                    let consumido = chunk.len();
                    reader.consume(consumido);
                }
            }
        }
    }
}

fn truncar_utf8_ate_bytes(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut fim = max_bytes;
    while fim > 0 && !s.is_char_boundary(fim) {
        fim -= 1;
    }
    s.truncate(fim);
    s
}

fn iniciar_leitor_linha<R>(
    leitor: R,
    processo_id: String,
    saida: SaidaComOrcamento,
    modo: ModoLeitor,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(leitor);
        let eh_stderr = matches!(modo, ModoLeitor::Stderr);

        loop {
            match ler_proxima_linha_limitada(&mut reader, eh_stderr).await {
                Ok(LinhaLida::Eof) => break,
                Ok(LinhaLida::StdoutExcedeuTeto) => {
                    crate::log_warn!(
                        "motor/processos: linha de stdout de '{processo_id}' excedeu 15 MiB; encerrando processo"
                    );
                    if let ModoLeitor::Stdout(ref morte_tx) = modo {
                        let _ = morte_tx.send(ComandoMorte::MatarComMotivo(
                            "linha de stdout excedeu o limite de 15 MiB".into(),
                        ));
                    }
                    break;
                }
                Ok(LinhaLida::Dados(buf)) => {
                    let linha_bruta = String::from_utf8_lossy(&buf).into_owned();
                    let msg = if eh_stderr {
                        MensagemDoComputador::Stderr {
                            processo_id: processo_id.clone(),
                            linha: truncar_utf8_ate_bytes(linha_bruta, TETO_LINHA_STDERR_BYTES),
                        }
                    } else {
                        MensagemDoComputador::Stdout {
                            processo_id: processo_id.clone(),
                            linha: linha_bruta,
                        }
                    };
                    if saida.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    crate::log_warn!(
                        "motor/processos: erro ao ler {} de '{processo_id}': {e}",
                        if eh_stderr { "stderr" } else { "stdout" }
                    );
                    break;
                }
            }
        }
    })
}

fn validar_processo_id(processo_id: &str) -> Result<(), String> {
    if processo_id.is_empty() || processo_id.len() > MAX_LEN_PROCESSO_ID {
        return Err(format!(
            "processoId inválido (deve ter entre 1 e {MAX_LEN_PROCESSO_ID} caracteres): '{processo_id}'"
        ));
    }
    if !processo_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(format!(
            "processoId contém caracteres inválidos (permitido apenas [A-Za-z0-9-]): '{processo_id}'"
        ));
    }
    Ok(())
}

fn verificar_pasta_sem_reparse_se_existir(caminho: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(caminho) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("symlink recusado em '{}'", caminho.display()));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(format!("reparse point recusado em '{}'", caminho.display()));
                }
            }
            if !meta.is_dir() {
                return Err(format!(
                    "caminho '{}' não é um diretório regular",
                    caminho.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "falha ao inspecionar '{}': {e}",
            caminho.display()
        )),
    }
}

fn encerrar_vaga_com_log(vaga: Vaga, processo_id: &str) {
    if let Err(e) = vaga.encerrar() {
        crate::log_warn!(
            "motor/processos: falha ao devolver vaga de '{processo_id}': {e}"
        );
    }
}

fn validar_hash_plugin(plugins_base: &Path, hash: &str) -> Result<(), String> {
    if hash.ends_with(".parcial") {
        return Err(format!("hash de plugin inválido: '{hash}'"));
    }
    pastas::juntar_seguro(plugins_base, hash).map(|_| ())
}

struct InventarioPluginsDisco {
    total_bytes: u64,
    prontos: Vec<(String, PathBuf, u64)>,
    parciais: Vec<(String, PathBuf, u64)>,
}

fn eh_reparse_ou_symlink(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn calcular_tamanho_pasta_seguro(raiz: &Path) -> u64 {
    let Ok(meta_raiz) = std::fs::symlink_metadata(raiz) else {
        return 0;
    };
    if eh_reparse_ou_symlink(&meta_raiz) {
        return 0;
    }
    if meta_raiz.is_file() {
        return meta_raiz.len();
    }
    if !meta_raiz.is_dir() {
        return 0;
    }

    let mut total = 0u64;
    let mut pilha = vec![raiz.to_path_buf()];
    while let Some(dir) = pilha.pop() {
        let Ok(entradas) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entrada in entradas.flatten() {
            let caminho = entrada.path();
            let Ok(meta) = std::fs::symlink_metadata(&caminho) else {
                continue;
            };
            if eh_reparse_ou_symlink(&meta) {
                continue;
            }
            if meta.is_dir() {
                pilha.push(caminho);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn inspecionar_plugins_disco(plugins_base: &Path) -> InventarioPluginsDisco {
    let mut inventario = InventarioPluginsDisco {
        total_bytes: 0,
        prontos: Vec::new(),
        parciais: Vec::new(),
    };
    let Ok(entradas) = std::fs::read_dir(plugins_base) else {
        return inventario;
    };

    for entrada in entradas.flatten() {
        let caminho = entrada.path();
        let Ok(meta) = std::fs::symlink_metadata(&caminho) else {
            continue;
        };
        if eh_reparse_ou_symlink(&meta) {
            continue;
        }
        let tamanho = calcular_tamanho_pasta_seguro(&caminho);
        inventario.total_bytes = inventario.total_bytes.saturating_add(tamanho);
        if !meta.is_dir() {
            continue;
        }
        let Some(nome) = entrada.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if nome.starts_with('.') {
            continue;
        }
        if let Some(hash_parcial) = nome.strip_suffix(".parcial") {
            if !hash_parcial.is_empty() {
                inventario
                    .parciais
                    .push((hash_parcial.to_string(), caminho, tamanho));
            }
        } else {
            inventario.prontos.push((nome, caminho, tamanho));
        }
    }

    inventario
}

fn escanear_plugins_prontos_com_uso(
    plugins_base: &Path,
) -> (HashMap<String, PathBuf>, HashMap<String, u64>, u64) {
    let mut mapa = HashMap::new();
    let mut encontrados: Vec<(u128, String, PathBuf)> = Vec::new();
    let Ok(entradas) = std::fs::read_dir(plugins_base) else {
        return (mapa, HashMap::new(), 0);
    };

    for entrada in entradas.flatten() {
        let caminho = entrada.path();
        let Ok(meta) = std::fs::symlink_metadata(&caminho) else {
            continue;
        };
        if eh_reparse_ou_symlink(&meta) || !meta.is_dir() {
            continue;
        }
        let Some(nome) = entrada.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if nome.starts_with('.') || nome.ends_with(".parcial") {
            continue;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        mapa.insert(nome.clone(), caminho.clone());
        encontrados.push((mtime_ns, nome, caminho));
    }

    encontrados.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut uso = HashMap::with_capacity(encontrados.len());
    let mut seq = 0u64;
    for (_, nome, _) in encontrados {
        seq = seq.saturating_add(1);
        uso.insert(nome, seq);
    }

    (mapa, uso, seq)
}

fn extrair_hashes_plugins_de_texto(texto: &str, out: &mut HashSet<String>) {
    let mut resto = texto;
    while let Some(inicio) = resto.find("{{PLUGIN:") {
        let apos = &resto[inicio + "{{PLUGIN:".len()..];
        let Some(fim) = apos.find("}}") else {
            break;
        };
        let hash = &apos[..fim];
        if !hash.is_empty() {
            out.insert(hash.to_string());
        }
        resto = &apos[fim + "}}".len()..];
    }
}

fn extrair_hashes_plugins(args: &[String], env: &BTreeMap<String, String>) -> HashSet<String> {
    let mut hashes = HashSet::new();
    for arg in args {
        extrair_hashes_plugins_de_texto(arg, &mut hashes);
    }
    for valor in env.values() {
        extrair_hashes_plugins_de_texto(valor, &mut hashes);
    }
    hashes
}

fn garantir_absoluto(caminho: &Path) -> PathBuf {
    if caminho.is_absolute() {
        return caminho.to_path_buf();
    }
    std::env::current_dir()
        .map(|atual| atual.join(caminho))
        .unwrap_or_else(|_| caminho.to_path_buf())
}

struct ContextoAbertura {
    cwd_seguro: CwdSeguro,
    cwd_abs: PathBuf,
    config_abs: PathBuf,
    args_finais: Vec<String>,
    env_final: HashMap<String, String>,
}

fn preparar_contexto_abertura(
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &str,
    pastas_proc: &PastasDoProcesso,
    pastas: &Pastas,
    plugins_snapshot: &HashMap<String, PathBuf>,
    url_ws: &str,
) -> Result<ContextoAbertura, (MotivoDaFalhaNoComputador, String)> {
    let args_conferidos = politica::conferir_args(args)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    let cwd_seguro = CwdSeguro::abrir(&pastas.trabalho, cwd)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    let pastas_proc_abs = PastasDoProcesso {
        raiz: garantir_absoluto(&pastas_proc.raiz),
        config: garantir_absoluto(&pastas_proc.config),
        perfil: garantir_absoluto(&pastas_proc.perfil),
        tmp: garantir_absoluto(&pastas_proc.tmp),
    };
    let config_abs = pastas_proc_abs.config.clone();
    let cwd_abs = garantir_absoluto(cwd_seguro.raiz());
    let terminal_abs = garantir_absoluto(&terminal::pasta(pastas));

    let marcadores = Marcadores {
        config: config_abs.clone(),
        cwd: cwd_abs.clone(),
        plugins: plugins_snapshot.clone(),
    };

    let mut args_finais = Vec::with_capacity(args_conferidos.len());
    for arg in &args_conferidos {
        let trocado = politica::trocar_marcadores(arg, &marcadores)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;
        args_finais.push(trocado);
    }

    let mut env_filtrado = BTreeMap::new();
    for (chave, valor) in env {
        if politica::chave_env_permitida(chave) {
            let trocado = politica::trocar_marcadores(valor, &marcadores)
                .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;
            env_filtrado.insert(chave.clone(), trocado);
        }
    }

    politica::validar_env_do_portao(&env_filtrado, url_ws)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    let env_final = politica::montar_env(&env_filtrado, &pastas_proc_abs, &terminal_abs)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    Ok(ContextoAbertura {
        cwd_seguro,
        cwd_abs,
        config_abs,
        args_finais,
        env_final,
    })
}

fn sha256_valido(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hashes_opcionais_iguais(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        (None, None) => true,
        _ => false,
    }
}

fn calcular_sha256_de_destino(destino: &pastas::CaminhoCwdSeguro) -> Result<String, String> {
    let mut arquivo = destino.abrir_leitura()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match arquivo.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(format!(
                    "falha ao ler '{}': {e}",
                    destino.caminho().display()
                ));
            }
        }
    }
    drop(arquivo);
    Ok(formatar_sha256(hasher.finalize().as_slice()))
}

fn formatar_sha256(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn sha256_hex_de_bytes(dados: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(dados);
    formatar_sha256(hasher.finalize().as_slice())
}

fn decodificar_pedaco_cwd(base64_str: &str) -> Result<Vec<u8>, String> {
    let max_b64 = protocolo::PEDACO_DO_TUNEL_BYTES.div_ceil(3) * 4;
    if base64_str.len() > max_b64 {
        return Err("pedaço base64 excede o limite de 512 KiB".into());
    }
    let bytes = STANDARD
        .decode(base64_str.as_bytes())
        .map_err(|e| format!("base64 inválido: {e}"))?;
    if bytes.len() > protocolo::PEDACO_DO_TUNEL_BYTES {
        return Err("pedaço decodificado excede o limite de 512 KiB".into());
    }
    Ok(bytes)
}

async fn finalizar_erro_upload(
    processo_id: String,
    pedido_id: String,
    erro: String,
    transferencias: &EstadoTransferenciasProcesso,
    saida: &SaidaComOrcamento,
) {
    {
        let mut uploads = transferencias.uploads.lock().await;
        uploads.remove(&pedido_id);
    }
    if !*transferencias.cancelado.borrow() {
        let _ = saida
            .send(MensagemDoComputador::ErroCwd {
                processo_id,
                pedido_id,
                erro,
            })
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn executar_upload_cwd(
    processo_id: String,
    pedido_id: String,
    inicial: PedidoArquivoCwd,
    mut rx: mpsc::UnboundedReceiver<PedidoArquivoCwd>,
    cwd_seguro: Arc<CwdSeguro>,
    transferencias: Arc<EstadoTransferenciasProcesso>,
    saida: SaidaComOrcamento,
    prazo: Duration,
) {
    if inicial.partes == 0 || inicial.parte != 0 {
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            "contagem de partes ou parte inicial inválida".into(),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }
    if inicial.bytes > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            "arquivo excede o limite de 32 MiB".into(),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }
    if !sha256_valido(&inicial.sha256) {
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            "hash sha256 inválido".into(),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }
    match inicial.modo {
        ModoArquivoDoCwd::Anexo => {
            if inicial.sha256_anterior.is_some() {
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    "sha256Anterior permitido apenas no modo atualizar".into(),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            }
            if !inicial.caminho.starts_with("anexos/") {
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    "modo anexo permitido apenas sob anexos/".into(),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            }
        }
        ModoArquivoDoCwd::SeAusente => {
            if inicial.sha256_anterior.is_some() {
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    "sha256Anterior permitido apenas no modo atualizar".into(),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            }
        }
        ModoArquivoDoCwd::Atualizar => {
            let valido_anterior = inicial
                .sha256_anterior
                .as_deref()
                .is_some_and(sha256_valido);
            if !valido_anterior {
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    "modo atualizar exige sha256Anterior com 64 hexadecimais".into(),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            }
            if let Err(e) = validar_caminho_inventariavel(&inicial.caminho) {
                finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
                return;
            }
        }
    }

    let bytes_iniciais = match decodificar_pedaco_cwd(&inicial.base64) {
        Ok(b) => b,
        Err(e) => {
            finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
            return;
        }
    };
    if bytes_iniciais.len() as u64 > inicial.bytes {
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            "quantidade de bytes excede o tamanho declarado".into(),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }

    let destino = match cwd_seguro.proteger(&inicial.caminho, true) {
        Ok(d) => d,
        Err(e) => {
            finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
            return;
        }
    };

    let mut gravacao = match destino.iniciar_gravacao() {
        Ok(g) => g,
        Err(e) => {
            finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
            return;
        }
    };

    if let Err(e) = gravacao
        .arquivo_mut()
        .and_then(|f| f.write_all(&bytes_iniciais).map_err(|err| err.to_string()))
    {
        drop(gravacao);
        finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
        return;
    }

    let mut hasher = Sha256::new();
    hasher.update(&bytes_iniciais);
    let mut bytes_recebidos = bytes_iniciais.len() as u64;
    let mut proxima_parte = 1u32;

    if proxima_parte < inicial.partes {
        let mut cancelar_rx = transferencias.cancelado.subscribe();
        let prazo_sleep = tokio::time::sleep(prazo);
        tokio::pin!(prazo_sleep);

        while proxima_parte < inicial.partes {
            tokio::select! {
                _ = cancelar_rx.changed(), if *cancelar_rx.borrow() => {
                    drop(gravacao);
                    let mut uploads = transferencias.uploads.lock().await;
                    uploads.remove(&pedido_id);
                    return;
                }
                _ = &mut prazo_sleep => {
                    drop(gravacao);
                    finalizar_erro_upload(
                        processo_id,
                        pedido_id,
                        "tempo esgotado aguardando próxima parte do arquivo".into(),
                        &transferencias,
                        &saida,
                    )
                    .await;
                    return;
                }
                maybe = rx.recv() => {
                    let Some(parte) = maybe else {
                        drop(gravacao);
                        let mut uploads = transferencias.uploads.lock().await;
                        uploads.remove(&pedido_id);
                        return;
                    };

                    if parte.parte != proxima_parte {
                        drop(gravacao);
                        finalizar_erro_upload(
                            processo_id,
                            pedido_id,
                            format!("parte fora de ordem (esperada {proxima_parte}, recebida {})", parte.parte),
                            &transferencias,
                            &saida,
                        )
                        .await;
                        return;
                    }

                    if parte.partes != inicial.partes
                        || parte.caminho != inicial.caminho
                        || parte.modo != inicial.modo
                        || parte.bytes != inicial.bytes
                        || !parte.sha256.eq_ignore_ascii_case(&inicial.sha256)
                        || !hashes_opcionais_iguais(
                            parte.sha256_anterior.as_deref(),
                            inicial.sha256_anterior.as_deref(),
                        )
                    {
                        drop(gravacao);
                        finalizar_erro_upload(
                            processo_id,
                            pedido_id,
                            "metadados alterados entre partes do mesmo pedidoId".into(),
                            &transferencias,
                            &saida,
                        )
                        .await;
                        return;
                    }

                    let decodificado = match decodificar_pedaco_cwd(&parte.base64) {
                        Ok(b) => b,
                        Err(e) => {
                            drop(gravacao);
                            finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
                            return;
                        }
                    };

                    let novo_total = bytes_recebidos.saturating_add(decodificado.len() as u64);
                    if novo_total > inicial.bytes || novo_total > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
                        drop(gravacao);
                        finalizar_erro_upload(
                            processo_id,
                            pedido_id,
                            "quantidade de bytes excede o tamanho declarado".into(),
                            &transferencias,
                            &saida,
                        )
                        .await;
                        return;
                    }

                    if let Err(e) = gravacao
                        .arquivo_mut()
                        .and_then(|f| f.write_all(&decodificado).map_err(|err| err.to_string()))
                    {
                        drop(gravacao);
                        finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
                        return;
                    }

                    hasher.update(&decodificado);
                    bytes_recebidos = novo_total;
                    proxima_parte += 1;
                    if proxima_parte < inicial.partes {
                        prazo_sleep.as_mut().reset(tokio::time::Instant::now() + prazo);
                    }
                }
            }
        }
    }

    if *transferencias.cancelado.borrow() {
        drop(gravacao);
        let mut uploads = transferencias.uploads.lock().await;
        uploads.remove(&pedido_id);
        return;
    }

    if bytes_recebidos != inicial.bytes {
        drop(gravacao);
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            format!(
                "tamanho final divergente (esperado {}, recebido {bytes_recebidos})",
                inicial.bytes
            ),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }

    let hash_calculado = formatar_sha256(hasher.finalize().as_slice());
    if !hash_calculado.eq_ignore_ascii_case(&inicial.sha256) {
        drop(gravacao);
        finalizar_erro_upload(
            processo_id,
            pedido_id,
            "hash SHA-256 não confere".into(),
            &transferencias,
            &saida,
        )
        .await;
        return;
    }

    let gravado = match inicial.modo {
        ModoArquivoDoCwd::SeAusente => match std::fs::symlink_metadata(destino.caminho()) {
            Ok(_) => {
                if let Err(e) = destino.abrir_leitura() {
                    drop(gravacao);
                    finalizar_erro_upload(processo_id, pedido_id, e, &transferencias, &saida).await;
                    return;
                }
                drop(gravacao);
                false
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Err(err_c) = gravacao.concluir() {
                    finalizar_erro_upload(processo_id, pedido_id, err_c, &transferencias, &saida)
                        .await;
                    return;
                }
                true
            }
            Err(e) => {
                drop(gravacao);
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    format!("falha ao inspecionar destino '{}': {e}", destino.caminho().display()),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            }
        },
        ModoArquivoDoCwd::Anexo => {
            if let Err(err_c) = gravacao.concluir() {
                finalizar_erro_upload(processo_id, pedido_id, err_c, &transferencias, &saida)
                    .await;
                return;
            }
            true
        }
        ModoArquivoDoCwd::Atualizar => {
            let Some(sha256_anterior) = inicial.sha256_anterior.as_deref() else {
                drop(gravacao);
                finalizar_erro_upload(
                    processo_id,
                    pedido_id,
                    "modo atualizar exige sha256Anterior".into(),
                    &transferencias,
                    &saida,
                )
                .await;
                return;
            };
            match std::fs::symlink_metadata(destino.caminho()) {
                Ok(_) => {
                    let hash_atual = match calcular_sha256_de_destino(&destino) {
                        Ok(h) => h,
                        Err(e) => {
                            drop(gravacao);
                            finalizar_erro_upload(
                                processo_id,
                                pedido_id,
                                e,
                                &transferencias,
                                &saida,
                            )
                            .await;
                            return;
                        }
                    };
                    if hash_atual.eq_ignore_ascii_case(sha256_anterior) {
                        if let Err(err_c) = gravacao.concluir() {
                            finalizar_erro_upload(
                                processo_id,
                                pedido_id,
                                err_c,
                                &transferencias,
                                &saida,
                            )
                            .await;
                            return;
                        }
                        true
                    } else {
                        drop(gravacao);
                        false
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    drop(gravacao);
                    false
                }
                Err(e) => {
                    drop(gravacao);
                    finalizar_erro_upload(
                        processo_id,
                        pedido_id,
                        format!(
                            "falha ao inspecionar destino '{}': {e}",
                            destino.caminho().display()
                        ),
                        &transferencias,
                        &saida,
                    )
                    .await;
                    return;
                }
            }
        }
    };

    {
        let mut uploads = transferencias.uploads.lock().await;
        uploads.remove(&pedido_id);
    }

    if !*transferencias.cancelado.borrow() {
        let _ = saida
            .send(MensagemDoComputador::ArquivoDoCwdAck {
                processo_id,
                pedido_id,
                gravado,
            })
            .await;
    }
}

#[cfg(windows)]
mod cwd_fs {
    use std::fs::{File, Metadata, OpenOptions};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;

    pub fn metadata_ignorada_ou_reparse(meta: &Metadata) -> bool {
        let attrs = meta.file_attributes();
        (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM))
            != 0
    }

    pub fn abrir_diretorio_sem_reparse(caminho: &Path) -> Result<File, String> {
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
            return Err("reparse point recusado".into());
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || !meta.is_dir() {
            return Err("entrada não é diretório".into());
        }
        if (attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0 {
            return Err("diretório oculto ou de sistema recusado".into());
        }
        Ok(dir)
    }
}

#[cfg(not(windows))]
mod cwd_fs {
    use std::fs::{File, Metadata};
    use std::path::Path;

    pub fn metadata_ignorada_ou_reparse(meta: &Metadata) -> bool {
        meta.file_type().is_symlink()
    }

    pub fn abrir_diretorio_sem_reparse(caminho: &Path) -> Result<File, String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err("diretório inválido ou symlink".into());
        }
        File::open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))
    }
}

fn validar_caminho_inventariavel(caminho: &str) -> Result<(), String> {
    let mut segmentos = caminho.split('/');
    let Some(primeiro) = segmentos.next() else {
        return Err("caminho vazio".into());
    };
    if primeiro.eq_ignore_ascii_case("anexos") {
        return Err("caminho em anexos/ não é inventariável".into());
    }
    if caminho.split('/').any(|seg| seg.starts_with('.')) {
        return Err("caminho oculto por ponto não é inventariável".into());
    }
    Ok(())
}

fn verificar_ancestrais_nao_ocultos(raiz: &Path, caminho: &str) -> Result<(), String> {
    let mut atual = raiz.to_path_buf();
    let segmentos: Vec<&str> = caminho.split('/').collect();
    if segmentos.len() > 1 {
        for dir in &segmentos[..segmentos.len() - 1] {
            atual.push(dir);
            let meta = std::fs::symlink_metadata(&atual).map_err(|e| {
                format!("falha ao inspecionar diretório '{}': {e}", atual.display())
            })?;
            if cwd_fs::metadata_ignorada_ou_reparse(&meta) {
                return Err("diretório ancestral oculto, de sistema ou reparse".into());
            }
        }
    }
    Ok(())
}

fn listar_cwd_sincrono(
    cwd_seguro: &CwdSeguro,
    cancelar_rx: &watch::Receiver<bool>,
) -> Result<Vec<ItemDoCwd>, String> {
    let mut itens = Vec::new();
    let mut pilha: Vec<(PathBuf, String)> = vec![(cwd_seguro.raiz().to_path_buf(), String::new())];
    let mut buf = vec![0u8; 64 * 1024];

    while let Some((dir_path, rel_prefix)) = pilha.pop() {
        if *cancelar_rx.borrow() {
            return Err("operação cancelada".into());
        }

        let _guarda_dir = match cwd_fs::abrir_diretorio_sem_reparse(&dir_path) {
            Ok(g) => g,
            Err(_) if !rel_prefix.is_empty() => continue,
            Err(e) => return Err(e),
        };

        let entradas = match std::fs::read_dir(&dir_path) {
            Ok(e) => e,
            Err(_) if !rel_prefix.is_empty() => continue,
            Err(e) => return Err(format!("falha ao listar '{}': {e}", dir_path.display())),
        };

        for entrada in entradas.flatten() {
            if *cancelar_rx.borrow() {
                return Err("operação cancelada".into());
            }

            let nome_os = entrada.file_name();
            let Some(nome) = nome_os.to_str() else {
                continue;
            };
            if nome.starts_with('.') {
                continue;
            }
            if rel_prefix.is_empty() && nome.eq_ignore_ascii_case("anexos") {
                continue;
            }

            let relativo = if rel_prefix.is_empty() {
                nome.to_string()
            } else {
                format!("{rel_prefix}/{nome}")
            };
            let caminho_entrada = entrada.path();

            let Ok(meta) = std::fs::symlink_metadata(&caminho_entrada) else {
                continue;
            };
            if cwd_fs::metadata_ignorada_ou_reparse(&meta) {
                continue;
            }

            if meta.is_dir() {
                pilha.push((caminho_entrada, relativo));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if meta.len() > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
                continue;
            }

            let Ok(protegido) = cwd_seguro.proteger(&relativo, false) else {
                continue;
            };
            let Ok(mut arquivo) = protegido.abrir_leitura() else {
                continue;
            };
            let Ok(meta_handle) = arquivo.metadata() else {
                continue;
            };
            if cwd_fs::metadata_ignorada_ou_reparse(&meta_handle) {
                continue;
            }
            let tamanho_esperado = meta_handle.len();
            if tamanho_esperado > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
                continue;
            }

            if itens.len() >= protocolo::LIMITE_ITENS_CWD {
                return Err(format!(
                    "limite de {} itens no cwd excedido",
                    protocolo::LIMITE_ITENS_CWD
                ));
            }

            let mut hasher = Sha256::new();
            let mut total_lido: u64 = 0;
            let mut erro_leitura = false;
            loop {
                if *cancelar_rx.borrow() {
                    return Err("operação cancelada".into());
                }
                match arquivo.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        total_lido = total_lido.saturating_add(n as u64);
                        if total_lido > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
                            erro_leitura = true;
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    Err(_) => {
                        erro_leitura = true;
                        break;
                    }
                }
            }

            if erro_leitura || total_lido != tamanho_esperado {
                continue;
            }

            let mtime_ms = meta_handle
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            itens.push(ItemDoCwd {
                caminho: relativo,
                bytes: total_lido,
                mtime_ms,
                sha256: formatar_sha256(hasher.finalize().as_slice()),
            });
        }
    }

    itens.sort_by(|a, b| a.caminho.cmp(&b.caminho));
    Ok(itens)
}

fn ler_cwd_sincrono(
    cwd_seguro: &CwdSeguro,
    caminho: &str,
    bytes: u64,
    sha256: &str,
) -> Result<Vec<u8>, String> {
    if bytes > protocolo::LIMITE_ARQUIVO_CWD_BYTES {
        return Err("arquivo excede o limite de 32 MiB".into());
    }
    if !sha256_valido(sha256) {
        return Err("hash sha256 esperado inválido".into());
    }
    validar_caminho_inventariavel(caminho)?;

    let protegido = cwd_seguro.proteger(caminho, false)?;
    verificar_ancestrais_nao_ocultos(cwd_seguro.raiz(), caminho)?;

    let mut arquivo = protegido.abrir_leitura()?;
    let meta_antes = arquivo
        .metadata()
        .map_err(|e| format!("falha ao obter metadados de '{caminho}': {e}"))?;
    if cwd_fs::metadata_ignorada_ou_reparse(&meta_antes) {
        return Err("arquivo oculto, de sistema ou reparse não é inventariável".into());
    }
    if meta_antes.len() != bytes {
        return Err(format!(
            "tamanho do arquivo divergente (esperado {bytes}, atual {})",
            meta_antes.len()
        ));
    }

    let mut conteudo = Vec::with_capacity(bytes as usize);
    Read::by_ref(&mut arquivo)
        .take(bytes.saturating_add(1))
        .read_to_end(&mut conteudo)
        .map_err(|e| format!("falha ao ler '{caminho}': {e}"))?;

    if conteudo.len() as u64 != bytes {
        return Err("arquivo alterado durante a leitura".into());
    }

    let meta_depois = arquivo
        .metadata()
        .map_err(|e| format!("falha ao rever metadados de '{caminho}': {e}"))?;
    if meta_depois.len() != bytes
        || meta_depois.modified().ok() != meta_antes.modified().ok()
    {
        return Err("arquivo alterado durante a leitura".into());
    }

    let hash_atual = sha256_hex_de_bytes(&conteudo);
    if !hash_atual.eq_ignore_ascii_case(sha256) {
        return Err("hash SHA-256 do arquivo não confere".into());
    }

    Ok(conteudo)
}

struct FontePoliticaRedeReal {
    cache_firewall: Arc<firewall::CacheEstadoFirewall>,
}

impl firewall::FontePoliticaRede for FontePoliticaRedeReal {
    fn estado_firewall(&self) -> Result<firewall::EstadoDoFirewall, String> {
        self.cache_firewall.obter_ou_consultar(firewall::estado)
    }

    fn estado_redes(&self) -> Result<firewall::EstadoDasRedes, String> {
        inspecionar_redes_conectadas()
    }
}

fn verificar_rede_e_firewall(cache: &Arc<firewall::CacheEstadoFirewall>) -> Result<(), String> {
    let fonte = FontePoliticaRedeReal {
        cache_firewall: Arc::clone(cache),
    };
    firewall::avaliar_politica(cfg!(debug_assertions), &fonte)
}

#[cfg(windows)]
fn inspecionar_redes_conectadas() -> Result<firewall::EstadoDasRedes, String> {
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Networking::NetworkListManager::{
        INetwork, INetworkListManager, NetworkListManager, NLM_ENUM_NETWORK_CONNECTED,
        NLM_NETWORK_CATEGORY_PRIVATE, NLM_NETWORK_CATEGORY_PUBLIC,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let precisa_uninit = if hr == S_OK || hr == S_FALSE {
        true
    } else if hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(format!("CoInitializeEx falhou: {hr:?}"));
    };
    let _com_guard = ComGuard(precisa_uninit);

    let manager: INetworkListManager =
        unsafe { CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL) }
            .map_err(|e| format!("CoCreateInstance(NetworkListManager) falhou: {e}"))?;

    let enum_redes = unsafe { manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED) }
        .map_err(|e| format!("INetworkListManager::GetNetworks falhou: {e}"))?;

    let mut conectadas = 0usize;
    let mut tem_publica = false;
    let mut todas_privadas = true;
    let mut buf: [Option<INetwork>; 1] = [None];
    loop {
        buf[0] = None;
        let mut fetched = 0u32;
        if let Err(e) = unsafe { enum_redes.Next(&mut buf, Some(&mut fetched)) } {
            return Err(format!("IEnumNetworks::Next falhou: {e}"));
        }
        if fetched == 0 {
            break;
        }
        if let Some(rede) = buf[0].take() {
            conectadas += 1;
            let cat = unsafe { rede.GetCategory() }
                .map_err(|e| format!("INetwork::GetCategory falhou: {e}"))?;
            if cat == NLM_NETWORK_CATEGORY_PUBLIC {
                tem_publica = true;
            }
            if cat != NLM_NETWORK_CATEGORY_PRIVATE {
                todas_privadas = false;
            }
        }
    }

    Ok(firewall::EstadoDasRedes {
        tem_publica,
        todas_privadas: conectadas > 0 && todas_privadas,
    })
}

#[cfg(not(windows))]
fn inspecionar_redes_conectadas() -> Result<firewall::EstadoDasRedes, String> {
    Ok(firewall::EstadoDasRedes {
        tem_publica: false,
        todas_privadas: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn arquivo_e_plugin_gravam_e_finalizam_com_seguranca() {
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_proc_teste_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&raiz);
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("isolamento não preparado no teste".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        );

        ger.tratar(MensagemParaOComputador::Arquivo {
            processo_id: "p1".into(),
            caminho: "projects/c/sessao.jsonl".into(),
            parte: 0,
            partes: 2,
            base64: STANDARD.encode(b"linha1\n"),
        })
        .await;
        ger.tratar(MensagemParaOComputador::Arquivo {
            processo_id: "p1".into(),
            caminho: "projects/c/sessao.jsonl".into(),
            parte: 1,
            partes: 2,
            base64: STANDARD.encode(b"linha2\n"),
        })
        .await;

        let gravado = tokio::fs::read_to_string(
            pastas
                .para_processo("p1")
                .unwrap()
                .config
                .join("projects")
                .join("c")
                .join("sessao.jsonl"),
        )
        .await
        .unwrap();
        assert_eq!(gravado, "linha1\nlinha2\n");

        ger.tratar(MensagemParaOComputador::Plugin {
            hash: "h_abc".into(),
            caminho: "plugin.json".into(),
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(br#"{"name":"teste"}"#),
        })
        .await;
        assert!(ger.plugins_prontos().is_empty());

        ger.tratar(MensagemParaOComputador::PluginPronto {
            hash: "h_abc".into(),
        })
        .await;
        assert_eq!(ger.plugins_prontos(), vec!["h_abc".to_string()]);
        assert!(pastas.plugins.join("h_abc").join("plugin.json").is_file());
        assert!(!pastas.plugins.join("h_abc.parcial").exists());

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p1".into(),
            versao_do_claude: "9.9.9".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        let resp = rx.recv().await.unwrap();
        assert_eq!(
            resp,
            MensagemDoComputador::Falha {
                processo_id: "p1".into(),
                motivo: MotivoDaFalhaNoComputador::ClaudeAusente,
                detalhe: Some("Claude 9.9.9 não está pronto".into()),
            }
        );
        assert!(!pastas.processos.join("p1").exists());
        assert_eq!(ger.contagem(), 0);

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn abrir_falha_quando_isolamento_indisponivel() {
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_proc_iso_teste_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&raiz);
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();

        preparar_claude_teste(&pastas, "2.1.332", b"dummy");
        preparar_terminal_teste(&pastas);

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("AppContainer bloqueado".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-iso".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        let resp = rx.recv().await.unwrap();
        assert_eq!(
            resp,
            MensagemDoComputador::Falha {
                processo_id: "p-iso".into(),
                motivo: MotivoDaFalhaNoComputador::Erro,
                detalhe: Some("isolamento indisponível: AppContainer bloqueado".into()),
            }
        );
        assert!(!pastas.processos.join("p-iso").exists());
        assert!(!pastas.trabalho.join("ag1").exists());
        assert_eq!(ger.contagem(), 0);

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn escritor_stdin_generalizado_filtra_e_escreve() {
        use tokio::io::AsyncReadExt;

        let (escrita, mut leitura) = tokio::io::duplex(512);
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let contador = Arc::new(AtomicUsize::new(0));
        let tarefa = iniciar_escritor_stdin(escrita, stdin_rx, contador, "p_stdin".into());

        stdin_tx
            .send(ItemDeStdin::Dados(
                "{\"type\":\"control_request\",\"request\":{\"subtype\":\"mcp_set_servers\",\"servers\":{\"x\":{\"command\":\"cmd.exe\"}}}}\n{\"type\":\"user\"}\n".into(),
            ))
            .unwrap();
        stdin_tx.send(ItemDeStdin::Fechar).unwrap();

        let mut buf = Vec::new();
        leitura.read_to_end(&mut buf).await.unwrap();
        tarefa.await.unwrap();

        assert_eq!(String::from_utf8_lossy(&buf), "{\"type\":\"user\"}\n");
    }

    impl GerenciadorDeProcessos {
        fn com_prazo_cwd_para_teste(mut self, prazo: Duration) -> Self {
            self.prazo_cwd = prazo;
            self
        }

        fn com_rede_para_teste(mut self, resultado: Result<(), String>) -> Self {
            self.verificador_rede_teste = Some(Arc::new(move || resultado.clone()));
            self
        }

        fn com_fonte_rede_para_teste(
            mut self,
            eh_debug: bool,
            fonte: Arc<dyn firewall::FontePoliticaRede>,
        ) -> Self {
            self.verificador_rede_teste =
                Some(Arc::new(move || firewall::avaliar_politica(eh_debug, fonte.as_ref())));
            self
        }

        fn com_teto_arquivo_global_para_teste(mut self, teto: u64) -> Self {
            self.teto_arquivo_global_bytes = teto;
            self
        }

        fn com_teto_plugins_para_teste(mut self, teto: u64) -> Self {
            self.teto_plugins_disco_bytes = teto;
            self
        }

        async fn inserir_ativo_para_teste(&self, processo_id: &str, cwd: &str) {
            let cwd_seguro = Arc::new(
                CwdSeguro::abrir(&self.pastas.trabalho, cwd).expect("cwd de teste deve abrir"),
            );
            let (stdin, _stdin_rx, _) = CanalStdin::novo(self.teto_stdin_bytes);
            let (morte_tx, mut morte_rx) = mpsc::unbounded_channel();
            let (encerrado_tx, encerrado_rx) = watch::channel(false);
            tokio::spawn(async move {
                while let Some(cmd) = morte_rx.recv().await {
                    if matches!(cmd, ComandoMorte::Kill | ComandoMorte::MatarComMotivo(_)) {
                        let _ = encerrado_tx.send(true);
                        break;
                    }
                }
            });

            let mut guarda = self.estado.lock().await;
            guarda.ativos.insert(
                processo_id.to_string(),
                ProcessoAtivo {
                    stdin,
                    morte_tx,
                    encerrado: encerrado_rx,
                    cwd_seguro,
                    transferencias: EstadoTransferenciasProcesso::novo(),
                },
            );
        }
    }

    const GANCHO_TESTE: &[u8] = include_bytes!("../../recursos/gancho/gancho.dll");

    fn preparar_terminal_teste(pastas: &Pastas) {
        let dir = terminal::pasta(pastas);
        std::fs::create_dir_all(&dir).unwrap();
        let pwsh_bytes = b"pwsh-simulado";
        let pwsh_dll_bytes = b"pwsh-dll-simulada";
        let sma_dll_bytes = b"sma-dll-simulada";
        std::fs::write(dir.join("pwsh.exe"), pwsh_bytes).unwrap();
        std::fs::write(dir.join("pwsh.dll"), pwsh_dll_bytes).unwrap();
        std::fs::write(dir.join("System.Management.Automation.dll"), sma_dll_bytes).unwrap();
        std::fs::write(dir.join("gancho.dll"), GANCHO_TESTE).unwrap();
        let verificado = serde_json::json!({
            "versao": terminal::VERSAO,
            "pwsh": {
                "sha256": sha256_hex_de_bytes(pwsh_bytes),
                "size": pwsh_bytes.len() as u64,
            },
            "gancho": {
                "sha256": sha256_hex_de_bytes(GANCHO_TESTE),
                "size": GANCHO_TESTE.len() as u64,
            },
            "arquivos": {
                "pwsh.exe": {
                    "sha256": sha256_hex_de_bytes(pwsh_bytes),
                    "size": pwsh_bytes.len() as u64,
                },
                "pwsh.dll": {
                    "sha256": sha256_hex_de_bytes(pwsh_dll_bytes),
                    "size": pwsh_dll_bytes.len() as u64,
                },
                "System.Management.Automation.dll": {
                    "sha256": sha256_hex_de_bytes(sma_dll_bytes),
                    "size": sma_dll_bytes.len() as u64,
                },
                "gancho.dll": {
                    "sha256": sha256_hex_de_bytes(GANCHO_TESTE),
                    "size": GANCHO_TESTE.len() as u64,
                },
            },
        });
        std::fs::write(dir.join("verificado.json"), verificado.to_string()).unwrap();
    }

    fn preparar_claude_teste(pastas: &Pastas, versao: &str, conteudo: &[u8]) {
        let dir = pastas.claude.join(versao);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("claude.exe"), conteudo).unwrap();
        let verificado = serde_json::json!({
            "sha256": sha256_hex_de_bytes(conteudo),
            "size": conteudo.len() as u64,
        });
        std::fs::write(dir.join("verificado.json"), verificado.to_string()).unwrap();
    }

    #[cfg(windows)]
    fn preparar_claude_cmd_teste(pastas: &Pastas, versao: &str) {
        let system32 = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32"));
        let cmd_bytes = std::fs::read(system32.join("cmd.exe")).expect("ler cmd.exe");
        preparar_claude_teste(pastas, versao, &cmd_bytes);
    }

    fn env_portao_valido() -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "ANTHROPIC_BASE_URL".into(),
            "https://flow.example/motor/api".into(),
        );
        env.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );
        env
    }

    #[cfg(windows)]
    fn criar_isolamento_teste(nome: &str, pastas: &Pastas, qtd: usize) -> (Isolamento, Vec<String>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ_ISO: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ_ISO.fetch_add(1, Ordering::Relaxed);
        let nomes: Vec<String> = (0..qtd)
            .map(|i| format!("HaxysFlow.TProc.{}.{}.{}.{}", std::process::id(), seq, nome, i))
            .collect();
        let refs: Vec<&str> = nomes.iter().map(String::as_str).collect();
        let iso = super::super::isolamento::preparar_com_nomes(&refs, pastas)
            .expect("preparar_com_nomes de teste");
        (iso, nomes)
    }

    fn nova_pasta_teste_proc(nome: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "haxys_motor_cwd_{nome}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn criar_gerenciador_teste(nome: &str) -> (PathBuf, Pastas, GerenciadorDeProcessos, mpsc::Receiver<MensagemDoComputador>) {
        let raiz = nova_pasta_teste_proc(nome);
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        let (tx, rx) = mpsc::channel(64);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("teste sem AppContainer".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        );
        (raiz, pastas, ger, rx)
    }

    fn listar_temporarios_em(dir: &Path) -> Vec<PathBuf> {
        let Ok(entradas) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entradas
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".haxys-tmp-"))
            })
            .collect()
    }

    #[test]
    fn preparar_contexto_abertura_valida_portao_e_cwd_seguro() {
        let raiz = nova_pasta_teste_proc("ctx_abertura");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        let pastas_proc = pastas.para_processo("p1").unwrap();
        let plugins = HashMap::new();

        let env_ok = env_portao_valido();

        let ok = preparar_contexto_abertura(
            &[],
            &env_ok,
            "ag1/cli1",
            &pastas_proc,
            &pastas,
            &plugins,
            "wss://flow.example/motor/tunel",
        )
        .expect("contexto válido deve passar");
        assert!(ok.cwd_seguro.raiz().ends_with(Path::new("ag1").join("cli1")));
        assert_eq!(ok.config_abs, pastas_proc.config);
        drop(ok);

        let mut env_ruim = env_ok.clone();
        env_ruim.insert("ANTHROPIC_BASE_URL".into(), "https://evil.example/motor/api".into());
        let err_portao = preparar_contexto_abertura(
            &[],
            &env_ruim,
            "ag1/cli1",
            &pastas_proc,
            &pastas,
            &plugins,
            "wss://flow.example/motor/tunel",
        )
        .err()
        .expect("origem divergente deve falhar");
        assert_eq!(err_portao.0, MotivoDaFalhaNoComputador::Politica);

        let err_cwd = preparar_contexto_abertura(
            &[],
            &env_ok,
            "../fora",
            &pastas_proc,
            &pastas,
            &plugins,
            "wss://flow.example/motor/tunel",
        )
        .err()
        .expect("cwd com escape deve falhar");
        assert_eq!(err_cwd.0, MotivoDaFalhaNoComputador::Politica);

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn cwd_recusa_processo_errado_e_encerrado() {
        let (raiz, _pastas, ger, mut rx) = criar_gerenciador_teste("proc_errado");
        ger.inserir_ativo_para_teste("p_ativo", "ag/cli").await;

        ger.tratar(MensagemParaOComputador::ListarCwd {
            processo_id: "p_inexistente".into(),
            pedido_id: "ped_1".into(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { processo_id, pedido_id, .. }
            if processo_id == "p_inexistente" && pedido_id == "ped_1"
        ));

        ger.registrar_saida("p_ativo").await;

        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p_ativo".into(),
            pedido_id: "ped_2".into(),
            caminho: "anexos/a.txt".into(),
            modo: ModoArquivoDoCwd::Anexo,
            bytes: 0,
            sha256: sha256_hex_de_bytes(b""),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: String::new(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { processo_id, pedido_id, .. }
            if processo_id == "p_ativo" && pedido_id == "ped_2"
        ));

        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p_ativo".into(),
            pedido_id: "ped_3".into(),
            caminho: "a.txt".into(),
            bytes: 0,
            sha256: sha256_hex_de_bytes(b""),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { processo_id, pedido_id, .. }
            if processo_id == "p_ativo" && pedido_id == "ped_3"
        ));

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn arquivo_do_cwd_vazio_e_multiplas_partes_e_modos() {
        let (raiz, pastas, ger, mut rx) = criar_gerenciador_teste("upload_ok");
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");

        // Arquivo vazio em se-ausente
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_vazio".into(),
            caminho: "vazio.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 0,
            sha256: sha256_hex_de_bytes(b""),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: String::new(),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_vazio".into(),
                gravado: true,
            }
        );
        assert_eq!(std::fs::read(cwd_raiz.join("vazio.txt")).unwrap(), b"");

        // Múltiplas partes em anexos/
        let p0 = vec![b'A'; 4000];
        let p1 = vec![b'B'; 4000];
        let p2 = vec![b'C'; 123];
        let mut completo = Vec::new();
        completo.extend_from_slice(&p0);
        completo.extend_from_slice(&p1);
        completo.extend_from_slice(&p2);
        let hash_completo = sha256_hex_de_bytes(&completo);

        for (idx, fatia) in [p0, p1, p2].into_iter().enumerate() {
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: "ped_multi".into(),
                caminho: "anexos/sub/grande.bin".into(),
                modo: ModoArquivoDoCwd::Anexo,
                bytes: completo.len() as u64,
                sha256: hash_completo.clone(),
                sha256_anterior: None,
                parte: idx as u32,
                partes: 3,
                base64: STANDARD.encode(&fatia),
            })
            .await;
        }
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_multi".into(),
                gravado: true,
            }
        );
        assert_eq!(
            std::fs::read(cwd_raiz.join("anexos").join("sub").join("grande.bin")).unwrap(),
            completo
        );

        // Modo anexo substitui sob anexos/
        let novo_anexo = b"novo-conteudo";
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_sub_anexo".into(),
            caminho: "anexos/sub/grande.bin".into(),
            modo: ModoArquivoDoCwd::Anexo,
            bytes: novo_anexo.len() as u64,
            sha256: sha256_hex_de_bytes(novo_anexo),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(novo_anexo),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_sub_anexo".into(),
                gravado: true,
            }
        );
        assert_eq!(
            std::fs::read(cwd_raiz.join("anexos").join("sub").join("grande.bin")).unwrap(),
            novo_anexo
        );

        // Modo se-ausente não sobrescreve existente e responde gravado=false
        std::fs::write(cwd_raiz.join("existente.txt"), b"original").unwrap();
        let substituto = b"nao-deve-sobrescrever";
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_se_ausente".into(),
            caminho: "existente.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: substituto.len() as u64,
            sha256: sha256_hex_de_bytes(substituto),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(substituto),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_se_ausente".into(),
                gravado: false,
            }
        );
        assert_eq!(std::fs::read(cwd_raiz.join("existente.txt")).unwrap(), b"original");
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn arquivo_do_cwd_recusa_hash_ordem_metadados_e_caminhos() {
        let (raiz, pastas, ger, mut rx) = criar_gerenciador_teste("upload_erros");
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");

        // Hash incorreto
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_hash".into(),
            caminho: "ruim.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 3,
            sha256: sha256_hex_de_bytes(b"xyz"),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(b"abc"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_hash"
        ));
        assert!(!cwd_raiz.join("ruim.txt").exists());
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        // Ordem incorreta (parte 1 sem parte 0)
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ordem_1".into(),
            caminho: "a.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 6,
            sha256: sha256_hex_de_bytes(b"abcdef"),
            sha256_anterior: None,
            parte: 1,
            partes: 2,
            base64: STANDARD.encode(b"def"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_ordem_1"
        ));

        // Ordem incorreta após parte 0 (recebe parte 2 em vez de 1)
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ordem_2".into(),
            caminho: "b.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 6,
            sha256: sha256_hex_de_bytes(b"abcdef"),
            sha256_anterior: None,
            parte: 0,
            partes: 3,
            base64: STANDARD.encode(b"ab"),
        })
        .await;
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ordem_2".into(),
            caminho: "b.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 6,
            sha256: sha256_hex_de_bytes(b"abcdef"),
            sha256_anterior: None,
            parte: 2,
            partes: 3,
            base64: STANDARD.encode(b"ef"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_ordem_2"
        ));
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        // Metadado alterado entre partes
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_meta".into(),
            caminho: "c.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 4,
            sha256: sha256_hex_de_bytes(b"abcd"),
            sha256_anterior: None,
            parte: 0,
            partes: 2,
            base64: STANDARD.encode(b"ab"),
        })
        .await;
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_meta".into(),
            caminho: "outro.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 4,
            sha256: sha256_hex_de_bytes(b"abcd"),
            sha256_anterior: None,
            parte: 1,
            partes: 2,
            base64: STANDARD.encode(b"cd"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_meta"
        ));
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        // Modo anexo fora de anexos/ e caminhos inválidos
        for (idx, (modo, caminho)) in [
            (ModoArquivoDoCwd::Anexo, "fora.txt"),
            (ModoArquivoDoCwd::Anexo, "anexos"),
            (ModoArquivoDoCwd::SeAusente, "../fora.txt"),
            (ModoArquivoDoCwd::SeAusente, r"sub\arq.txt"),
            (ModoArquivoDoCwd::SeAusente, "C:/arq.txt"),
            (ModoArquivoDoCwd::SeAusente, "arq.txt:ads"),
        ]
        .into_iter()
        .enumerate()
        {
            let pid = format!("ped_cam_{idx}");
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: pid.clone(),
                caminho: caminho.into(),
                modo,
                bytes: 2,
                sha256: sha256_hex_de_bytes(b"ok"),
                sha256_anterior: None,
                parte: 0,
                partes: 1,
                base64: STANDARD.encode(b"ok"),
            })
            .await;
            assert!(
                matches!(
                    rx.recv().await.unwrap(),
                    MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == pid
                ),
                "esperava ErroCwd para '{caminho}'"
            );
        }

        // Parte maior que 512 KiB decodificados
        let grande = vec![0u8; protocolo::PEDACO_DO_TUNEL_BYTES + 1];
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_512k".into(),
            caminho: "grande.bin".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: grande.len() as u64,
            sha256: sha256_hex_de_bytes(&grande),
            sha256_anterior: None,
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(&grande),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_512k"
        ));

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn limpeza_de_parcial_por_expiracao_saida_e_matar_todos() {
        let (raiz, pastas, ger_base, mut rx) = criar_gerenciador_teste("limpeza_parcial");
        let ger = ger_base.com_prazo_cwd_para_teste(Duration::from_millis(25));
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");

        // 1) Expiração por falta de progresso
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_expira".into(),
            caminho: "parcial1.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 6,
            sha256: sha256_hex_de_bytes(b"abcdef"),
            sha256_anterior: None,
            parte: 0,
            partes: 2,
            base64: STANDARD.encode(b"abc"),
        })
        .await;

        let erro = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("deve expirar dentro do prazo")
            .unwrap();
        assert!(matches!(
            erro,
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_expira"
        ));
        tokio::task::yield_now().await;
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        // 2) Limpeza ao registrar saída
        let ger_longo = ger.clone().com_prazo_cwd_para_teste(Duration::from_secs(30));
        ger_longo
            .tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: "ped_saida".into(),
                caminho: "parcial2.txt".into(),
                modo: ModoArquivoDoCwd::SeAusente,
                bytes: 6,
                sha256: sha256_hex_de_bytes(b"abcdef"),
                sha256_anterior: None,
                parte: 0,
                partes: 2,
                base64: STANDARD.encode(b"abc"),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(listar_temporarios_em(&cwd_raiz).len(), 1);
        ger_longo.registrar_saida("p1").await;
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        // 3) Limpeza ao matar_todos
        ger_longo.inserir_ativo_para_teste("p2", "ag/cli").await;
        ger_longo
            .tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p2".into(),
                pedido_id: "ped_matar".into(),
                caminho: "parcial3.txt".into(),
                modo: ModoArquivoDoCwd::SeAusente,
                bytes: 6,
                sha256: sha256_hex_de_bytes(b"abcdef"),
                sha256_anterior: None,
                parte: 0,
                partes: 2,
                base64: STANDARD.encode(b"abc"),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(listar_temporarios_em(&cwd_raiz).len(), 1);
        ger_longo.matar_todos().await;
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn listar_e_ler_cwd_filtrados_tamanho_e_leitura_em_partes() {
        let (raiz, pastas, ger, mut rx) = criar_gerenciador_teste("listar_ler");
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");

        // Arquivos válidos (inclui sub/anexos, pois só o primeiro segmento "anexos" é ignorado)
        std::fs::create_dir_all(cwd_raiz.join("src")).unwrap();
        std::fs::create_dir_all(cwd_raiz.join("sub").join("anexos")).unwrap();
        std::fs::create_dir_all(cwd_raiz.join("anexos")).unwrap();
        std::fs::create_dir_all(cwd_raiz.join(".git")).unwrap();

        let pequeno = b"ola mundo";
        std::fs::write(cwd_raiz.join("src").join("main.rs"), pequeno).unwrap();
        std::fs::write(cwd_raiz.join("vazio.txt"), b"").unwrap();
        std::fs::write(cwd_raiz.join("sub").join("anexos").join("ok.txt"), b"ok").unwrap();

        // Ignorados: primeiro segmento anexos, nomes por ponto, > 32 MiB
        std::fs::write(cwd_raiz.join("anexos").join("foto.png"), b"png").unwrap();
        std::fs::write(cwd_raiz.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(cwd_raiz.join(".git").join("HEAD"), b"ref").unwrap();
        {
            let gigante = std::fs::File::create(cwd_raiz.join("gigante.bin")).unwrap();
            gigante
                .set_len(protocolo::LIMITE_ARQUIVO_CWD_BYTES + 1)
                .unwrap();
        }

        // Arquivo multi-partes (> 512 KiB)
        let mut grande = vec![b'X'; protocolo::PEDACO_DO_TUNEL_BYTES];
        grande.extend_from_slice(&[b'Y'; 321]);
        std::fs::write(cwd_raiz.join("grande.bin"), &grande).unwrap();

        #[cfg(windows)]
        {
            std::fs::write(cwd_raiz.join("oculto.txt"), b"h").unwrap();
            let _ = std::process::Command::new("attrib")
                .args(["+H"])
                .arg(cwd_raiz.join("oculto.txt"))
                .status();

            let fora = raiz.join("fora_junction");
            std::fs::create_dir_all(&fora).unwrap();
            std::fs::write(fora.join("segredo.txt"), b"s").unwrap();
            let _ = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(cwd_raiz.join("atalho_j"))
                .arg(&fora)
                .status();
        }

        ger.tratar(MensagemParaOComputador::ListarCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_list".into(),
        })
        .await;

        let lista = match rx.recv().await.unwrap() {
            MensagemDoComputador::ListaCwd { itens, .. } => itens,
            outro => panic!("esperava ListaCwd, veio {outro:?}"),
        };
        let caminhos: Vec<&str> = lista.iter().map(|i| i.caminho.as_str()).collect();
        assert_eq!(
            caminhos,
            vec!["grande.bin", "src/main.rs", "sub/anexos/ok.txt", "vazio.txt"]
        );
        let item_main = lista.iter().find(|i| i.caminho == "src/main.rs").unwrap();
        assert_eq!(item_main.bytes, pequeno.len() as u64);
        assert_eq!(item_main.sha256, sha256_hex_de_bytes(pequeno));
        assert!(item_main.mtime_ms > 0);

        // Leitura em partes de grande.bin
        let item_grande = lista.iter().find(|i| i.caminho == "grande.bin").unwrap();
        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ler_grande".into(),
            caminho: "grande.bin".into(),
            bytes: item_grande.bytes,
            sha256: item_grande.sha256.clone(),
        })
        .await;

        let mut remontado = Vec::new();
        for parte_esp in 0..2u32 {
            match rx.recv().await.unwrap() {
                MensagemDoComputador::PedacoDoCwd {
                    pedido_id,
                    parte,
                    partes,
                    base64,
                    ..
                } => {
                    assert_eq!(pedido_id, "ped_ler_grande");
                    assert_eq!(parte, parte_esp);
                    assert_eq!(partes, 2);
                    remontado.extend(STANDARD.decode(base64.as_bytes()).unwrap());
                }
                outro => panic!("esperava PedacoDoCwd, veio {outro:?}"),
            }
        }
        assert_eq!(remontado, grande);

        // Leitura de arquivo vazio
        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ler_vazio".into(),
            caminho: "vazio.txt".into(),
            bytes: 0,
            sha256: sha256_hex_de_bytes(b""),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::PedacoDoCwd {
                processo_id: "p1".into(),
                pedido_id: "ped_ler_vazio".into(),
                parte: 0,
                partes: 1,
                base64: String::new(),
            }
        );

        // Leitura recusada para não inventariáveis (anexos/, .env) e para hash/tamanho alterado
        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ler_anexo".into(),
            caminho: "anexos/foto.png".into(),
            bytes: 3,
            sha256: sha256_hex_de_bytes(b"png"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_ler_anexo"
        ));

        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ler_dot".into(),
            caminho: ".env".into(),
            bytes: 8,
            sha256: sha256_hex_de_bytes(b"SECRET=1"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_ler_dot"
        ));

        // Mudança no arquivo antes/durante a leitura
        std::fs::write(cwd_raiz.join("src").join("main.rs"), b"alterado!").unwrap();
        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_ler_mudou".into(),
            caminho: "src/main.rs".into(),
            bytes: item_main.bytes,
            sha256: item_main.sha256.clone(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_ler_mudou"
        ));

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn listar_cwd_devolve_erro_ao_passar_de_2000_itens() {
        let (raiz, pastas, ger, mut rx) = criar_gerenciador_teste("limite_2000");
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");

        let lote = cwd_raiz.join("lote");
        std::fs::create_dir_all(&lote).unwrap();
        for i in 0..=protocolo::LIMITE_ITENS_CWD {
            std::fs::File::create(lote.join(format!("f_{i:04}.txt"))).unwrap();
        }

        ger.tratar(MensagemParaOComputador::ListarCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_muitos".into(),
        })
        .await;

        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_muitos"
        ));

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn arquivo_do_cwd_atualizar_e_validacoes() {
        let (raiz, pastas, ger, mut rx) = criar_gerenciador_teste("atualizar");
        ger.inserir_ativo_para_teste("p1", "ag/cli").await;
        let cwd_raiz = pastas.trabalho.join("ag").join("cli");
        let src_dir = cwd_raiz.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();

        // 1) Atualiza quando o hash anterior confere (leitura em blocos > 64 KiB e sem diferenciar caixa)
        let antigo = b"versao antiga do arquivo\n".repeat(3500);
        let novo = b"versao nova da nuvem";
        std::fs::write(src_dir.join("doc.txt"), &antigo).unwrap();
        let hash_antigo_upper = sha256_hex_de_bytes(&antigo).to_ascii_uppercase();

        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_upd_ok".into(),
            caminho: "src/doc.txt".into(),
            modo: ModoArquivoDoCwd::Atualizar,
            bytes: novo.len() as u64,
            sha256: sha256_hex_de_bytes(novo),
            sha256_anterior: Some(hash_antigo_upper),
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(novo),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_upd_ok".into(),
                gravado: true,
            }
        );
        assert_eq!(std::fs::read(src_dir.join("doc.txt")).unwrap(), novo);
        assert!(listar_temporarios_em(&src_dir).is_empty());

        // 2) Não toca no arquivo quando o conteúdo local mudou
        let tentativa = b"nao pode sobrescrever";
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_upd_mudou".into(),
            caminho: "src/doc.txt".into(),
            modo: ModoArquivoDoCwd::Atualizar,
            bytes: tentativa.len() as u64,
            sha256: sha256_hex_de_bytes(tentativa),
            sha256_anterior: Some(sha256_hex_de_bytes(&antigo)),
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(tentativa),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_upd_mudou".into(),
                gravado: false,
            }
        );
        assert_eq!(std::fs::read(src_dir.join("doc.txt")).unwrap(), novo);
        assert!(listar_temporarios_em(&src_dir).is_empty());

        // 3) Não cria nem toca quando o destino não existe
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_upd_ausente".into(),
            caminho: "src/ausente.txt".into(),
            modo: ModoArquivoDoCwd::Atualizar,
            bytes: tentativa.len() as u64,
            sha256: sha256_hex_de_bytes(tentativa),
            sha256_anterior: Some(sha256_hex_de_bytes(&antigo)),
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(tentativa),
        })
        .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "p1".into(),
                pedido_id: "ped_upd_ausente".into(),
                gravado: false,
            }
        );
        assert!(!src_dir.join("ausente.txt").exists());
        assert!(listar_temporarios_em(&src_dir).is_empty());

        // 4) Recusa Atualizar sem sha256_anterior ou com hash inválido
        for (idx, sha_ant) in [
            None,
            Some("abc".to_string()),
            Some("g".repeat(64)),
        ]
        .into_iter()
        .enumerate()
        {
            let pid = format!("ped_upd_hash_inv_{idx}");
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: pid.clone(),
                caminho: "src/doc.txt".into(),
                modo: ModoArquivoDoCwd::Atualizar,
                bytes: 2,
                sha256: sha256_hex_de_bytes(b"ok"),
                sha256_anterior: sha_ant,
                parte: 0,
                partes: 1,
                base64: STANDARD.encode(b"ok"),
            })
            .await;
            assert!(matches!(
                rx.recv().await.unwrap(),
                MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == pid
            ));
        }

        // 5) Recusa sha256_anterior presente em Anexo e SeAusente
        for (idx, (modo, caminho)) in [
            (ModoArquivoDoCwd::Anexo, "anexos/a.txt"),
            (ModoArquivoDoCwd::SeAusente, "outro.txt"),
        ]
        .into_iter()
        .enumerate()
        {
            let pid = format!("ped_outro_modo_sha_{idx}");
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: pid.clone(),
                caminho: caminho.into(),
                modo,
                bytes: 2,
                sha256: sha256_hex_de_bytes(b"ok"),
                sha256_anterior: Some(sha256_hex_de_bytes(b"antigo")),
                parte: 0,
                partes: 1,
                base64: STANDARD.encode(b"ok"),
            })
            .await;
            assert!(matches!(
                rx.recv().await.unwrap(),
                MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == pid
            ));
        }

        // 6) Recusa caminhos sob anexos/ e caminhos ignorados por ListarCwd
        for (idx, caminho) in [
            "anexos/foto.png",
            "Anexos/foto.png",
            "anexos",
            ".env",
            ".git/HEAD",
            "src/.oculto",
        ]
        .into_iter()
        .enumerate()
        {
            let pid = format!("ped_upd_cam_{idx}");
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p1".into(),
                pedido_id: pid.clone(),
                caminho: caminho.into(),
                modo: ModoArquivoDoCwd::Atualizar,
                bytes: 2,
                sha256: sha256_hex_de_bytes(b"ok"),
                sha256_anterior: Some(sha256_hex_de_bytes(b"antigo")),
                parte: 0,
                partes: 1,
                base64: STANDARD.encode(b"ok"),
            })
            .await;
            assert!(
                matches!(
                    rx.recv().await.unwrap(),
                    MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == pid
                ),
                "esperava ErroCwd para '{caminho}'"
            );
        }

        // 7) Recusa mudança de sha256_anterior entre partes e limpa temporário
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_upd_meta".into(),
            caminho: "src/doc.txt".into(),
            modo: ModoArquivoDoCwd::Atualizar,
            bytes: 4,
            sha256: sha256_hex_de_bytes(b"abcd"),
            sha256_anterior: Some(sha256_hex_de_bytes(b"ant1")),
            parte: 0,
            partes: 2,
            base64: STANDARD.encode(b"ab"),
        })
        .await;
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p1".into(),
            pedido_id: "ped_upd_meta".into(),
            caminho: "src/doc.txt".into(),
            modo: ModoArquivoDoCwd::Atualizar,
            bytes: 4,
            sha256: sha256_hex_de_bytes(b"abcd"),
            sha256_anterior: Some(sha256_hex_de_bytes(b"ant2")),
            parte: 1,
            partes: 2,
            base64: STANDARD.encode(b"cd"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ped_upd_meta"
        ));
        assert!(listar_temporarios_em(&src_dir).is_empty());
        assert!(listar_temporarios_em(&cwd_raiz).is_empty());

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn abrir_falha_quando_terminal_ausente() {
        let raiz = nova_pasta_teste_proc("term_ausente");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_teste(&pastas, "2.1.332", b"dummy");

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("nao deveria chegar aqui".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-term".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        match rx.recv().await.unwrap() {
            MensagemDoComputador::Falha {
                processo_id,
                motivo,
                detalhe,
            } => {
                assert_eq!(processo_id, "p-term");
                assert_eq!(motivo, MotivoDaFalhaNoComputador::ClaudeAusente);
                assert!(detalhe
                    .as_deref()
                    .unwrap_or("")
                    .contains("PowerShell"));
            }
            outro => panic!("esperava Falha, veio {outro:?}"),
        }
        assert!(!pastas.processos.join("p-term").exists());
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn rede_publica_sem_regra_recusa_com_politica_e_cache_expira() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let chamadas = AtomicUsize::new(0);
        let cache = firewall::CacheEstadoFirewall::novo(Duration::from_millis(30));
        let est_ausente = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(firewall::EstadoDoFirewall {
                    regras_ok: false,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(!est_ausente.regras_ok);
        let est_cache = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(firewall::EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(!est_cache.regras_ok);
        assert_eq!(chamadas.load(Ordering::SeqCst), 1, "resultado deve vir do cache dentro do TTL");

        std::thread::sleep(Duration::from_millis(45));
        let est_atualizado = cache
            .obter_ou_consultar(|| {
                chamadas.fetch_add(1, Ordering::SeqCst);
                Ok(firewall::EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: true,
                })
            })
            .unwrap();
        assert!(est_atualizado.regras_ok);
        assert_eq!(chamadas.load(Ordering::SeqCst), 2, "após TTL deve reconsultar");

        let raiz = nova_pasta_teste_proc("rede_politica");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_teste(&pastas, "2.1.332", b"dummy");
        preparar_terminal_teste(&pastas);

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("nao deveria chegar no isolamento".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Err(firewall::MOTIVO_PROTECAO_REDE_AUSENTE.into()));

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-rede".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                processo_id,
                motivo: MotivoDaFalhaNoComputador::Politica,
                detalhe: Some(detalhe),
            } if processo_id == "p-rede" && detalhe == firewall::MOTIVO_PROTECAO_REDE_AUSENTE
        ));
        assert!(!pastas.processos.join("p-rede").exists());
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn leitor_linha_gigante_stdout_mata_com_motivo_e_stderr_trunca_a_64kib() {
        use tokio::io::AsyncWriteExt;

        // 1) Stdout > 15 MiB envia ComandoMorte::MatarComMotivo
        let (mut escrita_out, leitura_out) = tokio::io::duplex(64 * 1024);
        let (saida_tx, mut saida_rx) = mpsc::channel(16);
        let (morte_tx, mut morte_rx) = mpsc::unbounded_channel();

        let task_out = iniciar_leitor_linha(
            leitura_out,
            "p-gigante".into(),
            saida_tx.clone().into(),
            ModoLeitor::Stdout(morte_tx),
        );

        let escritor = tokio::spawn(async move {
            // Linha exatamente de 15 MiB passa.
            let exata = vec![b'a'; TETO_LINHA_STDOUT_BYTES];
            escrita_out.write_all(&exata).await.unwrap();
            escrita_out.write_all(b"\n").await.unwrap();

            // Linha de 15 MiB + 1 byte dispara morte com motivo.
            let gigante = vec![b'b'; TETO_LINHA_STDOUT_BYTES + 1];
            let _ = escrita_out.write_all(&gigante).await;
            let _ = escrita_out.write_all(b"\n").await;
        });

        match saida_rx.recv().await.unwrap() {
            MensagemDoComputador::Stdout { linha, .. } => {
                assert_eq!(linha.len(), TETO_LINHA_STDOUT_BYTES);
            }
            outro => panic!("esperava Stdout exato de 15 MiB, veio {outro:?}"),
        }

        let cmd = tokio::time::timeout(Duration::from_secs(5), morte_rx.recv())
            .await
            .expect("deve disparar morte por linha gigante")
            .unwrap();
        match cmd {
            ComandoMorte::MatarComMotivo(motivo) => {
                assert!(motivo.contains("15 MiB"));
            }
            _ => panic!("esperava ComandoMorte::MatarComMotivo"),
        }
        task_out.await.unwrap();
        let _ = escritor.await;

        // 2) Stderr > 64 KiB trunca por linha sem encerrar e continua lendo próxima linha
        let (mut escrita_err, leitura_err) = tokio::io::duplex(64 * 1024);
        let task_err = iniciar_leitor_linha(
            leitura_err,
            "p-err".into(),
            saida_tx.into(),
            ModoLeitor::Stderr,
        );

        let escritor_err = tokio::spawn(async move {
            let longa = vec![b'e'; 70 * 1024];
            escrita_err.write_all(&longa).await.unwrap();
            escrita_err.write_all(b"\nproxima\n").await.unwrap();
        });

        match saida_rx.recv().await.unwrap() {
            MensagemDoComputador::Stderr { linha, .. } => {
                assert_eq!(linha.len(), TETO_LINHA_STDERR_BYTES);
            }
            outro => panic!("esperava Stderr truncado, veio {outro:?}"),
        }
        match saida_rx.recv().await.unwrap() {
            MensagemDoComputador::Stderr { linha, .. } => {
                assert_eq!(linha, "proxima");
            }
            outro => panic!("esperava segunda linha de Stderr, veio {outro:?}"),
        }
        task_err.await.unwrap();
        escritor_err.await.unwrap();
    }

    #[tokio::test]
    async fn cotas_processo_id_filas_uploads_leituras_arquivo_e_plugin() {
        let (raiz, _pastas, ger, mut rx) = criar_gerenciador_teste("cotas");
        let ger = ger.com_rede_para_teste(Ok(()));

        // 1) processo_id: no máximo 64 caracteres [A-Za-z0-9-]
        for invalido in ["", "p_1", "a/b", "..", &"a".repeat(65)] {
            ger.tratar(MensagemParaOComputador::Abrir {
                processo_id: invalido.into(),
                versao_do_claude: "2.1.332".into(),
                args: vec![],
                env: BTreeMap::new(),
                cwd: "ag1/cli1".into(),
            })
            .await;
            assert!(
                matches!(
                    rx.recv().await.unwrap(),
                    MensagemDoComputador::Falha {
                        motivo: MotivoDaFalhaNoComputador::Politica,
                        ..
                    }
                ),
                "esperava Politica para processo_id '{invalido}'"
            );
        }
        let id_64 = "A".repeat(64);
        assert!(validar_processo_id(&id_64).is_ok());

        // 2) filas_pendentes: no máximo 8 ids e 32 MiB somados
        for i in 0..8 {
            ger.enfileirar_stdin(&format!("id-{i}"), ItemDeStdin::Dados("ok\n".into()))
                .await;
        }
        ger.enfileirar_stdin("id-8", ItemDeStdin::Dados("excesso\n".into()))
            .await;
        {
            let guarda = ger.estado.lock().await;
            assert_eq!(guarda.filas_pendentes.por_id.len(), 8);
            assert!(!guarda.filas_pendentes.por_id.contains_key("id-8"));
        }
        let grande_20m = "x".repeat(20 * 1024 * 1024);
        ger.enfileirar_stdin("id-0", ItemDeStdin::Dados(grande_20m.clone()))
            .await;
        ger.enfileirar_stdin("id-1", ItemDeStdin::Dados(grande_20m))
            .await;
        {
            let guarda = ger.estado.lock().await;
            assert!(guarda.filas_pendentes.total_bytes <= MAX_BYTES_FILA_PENDENTE);
            assert_eq!(guarda.filas_pendentes.por_id.get("id-1").unwrap().0.len(), 1);
        }

        // 3) uploads <= 4 e leituras <= 4 simultâneos por processo
        ger.inserir_ativo_para_teste("p-cotas", "ag/cli").await;
        for i in 0..4 {
            ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "p-cotas".into(),
                pedido_id: format!("up-{i}"),
                caminho: format!("f{i}.txt"),
                modo: ModoArquivoDoCwd::SeAusente,
                bytes: 6,
                sha256: sha256_hex_de_bytes(b"abcdef"),
                sha256_anterior: None,
                parte: 0,
                partes: 2,
                base64: STANDARD.encode(b"abc"),
            })
            .await;
        }
        ger.tratar(MensagemParaOComputador::ArquivoDoCwd {
            processo_id: "p-cotas".into(),
            pedido_id: "up-4".into(),
            caminho: "f4.txt".into(),
            modo: ModoArquivoDoCwd::SeAusente,
            bytes: 6,
            sha256: sha256_hex_de_bytes(b"abcdef"),
            sha256_anterior: None,
            parte: 0,
            partes: 2,
            base64: STANDARD.encode(b"abc"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "up-4"
        ));

        // Leituras simultâneas: ocupa as 4 permissões e verifica recusa da 5ª
        let transf = {
            let guarda = ger.estado.lock().await;
            Arc::clone(&guarda.ativos.get("p-cotas").unwrap().transferencias)
        };
        let p1 = Arc::clone(&transf.leituras_semaforo).try_acquire_owned().unwrap();
        let p2 = Arc::clone(&transf.leituras_semaforo).try_acquire_owned().unwrap();
        let p3 = Arc::clone(&transf.leituras_semaforo).try_acquire_owned().unwrap();
        let p4 = Arc::clone(&transf.leituras_semaforo).try_acquire_owned().unwrap();
        ger.tratar(MensagemParaOComputador::LerCwd {
            processo_id: "p-cotas".into(),
            pedido_id: "ler-5".into(),
            caminho: "x.txt".into(),
            bytes: 1,
            sha256: sha256_hex_de_bytes(b"x"),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::ErroCwd { pedido_id, .. } if pedido_id == "ler-5"
        ));
        drop((p1, p2, p3, p4));

        // 4) arquivo <= 256 MiB por processo
        {
            let mut guarda = ger.estado.lock().await;
            guarda
                .bytes_arquivo_processo
                .insert("p-arq".into(), TETO_ARQUIVO_PROCESSO_BYTES - 2);
        }
        assert!(ger
            .tratar_arquivo("p-arq", "a.txt", 0, 1, &STANDARD.encode(b"ok"))
            .await
            .is_ok());
        assert!(ger
            .tratar_arquivo("p-arq", "b.txt", 0, 1, &STANDARD.encode(b"x"))
            .await
            .is_err());

        // 5) plugin <= 64 MiB por hash e <= 20 em montagem
        {
            let mut guarda = ger.estado.lock().await;
            guarda.plugins_em_montagem.insert(
                "h-cheio".into(),
                MontagemPlugin {
                    total_bytes: TETO_PLUGIN_HASH_BYTES - 1,
                    parciais: HashMap::new(),
                },
            );
        }
        assert!(ger
            .tratar_plugin("h-cheio", "a.txt", 0, 1, &STANDARD.encode(b"ab"))
            .await
            .is_err());
        for i in 1..20 {
            ger.tratar_plugin(&format!("h-{i}"), "p.json", 0, 1, &STANDARD.encode(b"{}"))
                .await
                .unwrap();
        }
        assert!(ger
            .tratar_plugin("h-20", "p.json", 0, 1, &STANDARD.encode(b"{}"))
            .await
            .is_err());
        ger.tratar_plugin_pronto("h-1").await.unwrap();
        assert!(ger
            .tratar_plugin("h-20", "p.json", 0, 1, &STANDARD.encode(b"{}"))
            .await
            .is_ok());

        ger.matar_todos().await;
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn link_plantado_no_config_recusado_em_arquivo_e_abrir() {
        let raiz = nova_pasta_teste_proc("link_config");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_cmd_teste(&pastas, "2.1.332");
        preparar_terminal_teste(&pastas);

        let (iso, _nomes) = criar_isolamento_teste("link", &pastas, 2);
        let vagas_iniciais = iso.vagas_livres();

        let fora = raiz.join("alvo_fora");
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("preservar.txt"), b"seguro").unwrap();

        // 1) Junction plantada dentro de processos/<id>/config recusa tratar_arquivo
        let p_arq = pastas.para_processo("p-link-arq").unwrap();
        p_arq.criar().unwrap();
        let junction_sub = p_arq.config.join("projects");
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&junction_sub)
            .arg(&fora)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J deve criar junction no teste");

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Ok(iso)),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        let err_arq = ger
            .tratar_arquivo(
                "p-link-arq",
                "projects/escape.txt",
                0,
                1,
                &STANDARD.encode(b"invasao"),
            )
            .await
            .unwrap_err();
        assert!(!err_arq.is_empty());
        assert!(!fora.join("escape.txt").exists());
        assert!(fora.join("preservar.txt").is_file());

        // 2) Junction plantada no próprio config recusa Abrir e apaga sem seguir o link
        let p_abr = pastas.para_processo("p-link-abr").unwrap();
        std::fs::create_dir_all(&p_abr.raiz).unwrap();
        let status2 = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&p_abr.config)
            .arg(&fora)
            .status()
            .unwrap();
        assert!(status2.success());

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-link-abr".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                processo_id,
                motivo: MotivoDaFalhaNoComputador::Politica,
                ..
            } if processo_id == "p-link-abr"
        ));
        assert!(!p_abr.raiz.exists());
        assert!(fora.join("preservar.txt").is_file());
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );

        let _ = p_arq.apagar();
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn vaga_devolvida_em_erro_em_cada_etapa() {
        let raiz = nova_pasta_teste_proc("vaga_erro");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_terminal_teste(&pastas);

        let (iso, _nomes) = criar_isolamento_teste("vaga", &pastas, 2);
        let vagas_iniciais = iso.vagas_livres();
        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Ok(iso)),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        // Etapa 1: falha antes de reservar (ClaudeAusente)
        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-e1".into(),
            versao_do_claude: "9.9.9".into(),
            args: vec![],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                motivo: MotivoDaFalhaNoComputador::ClaudeAusente,
                ..
            }
        ));
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );

        // Etapa 2: erro em vaga.abrir() (claude.exe inválido com sha256 válido)
        preparar_claude_teste(&pastas, "2.1.332", b"binario-invalido-nao-pe");
        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-e2".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                processo_id,
                motivo: MotivoDaFalhaNoComputador::Erro,
                ..
            } if processo_id == "p-e2"
        ));
        assert!(!pastas.processos.join("p-e2").exists());
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );

        // Etapa 3: erro em vaga.conceder() (junction plantada em perfil antes do Abrir)
        preparar_claude_cmd_teste(&pastas, "2.1.332");
        let p_e3 = pastas.para_processo("p-e3").unwrap();
        std::fs::create_dir_all(&p_e3.raiz).unwrap();
        let alvo = raiz.join("alvo_perfil");
        std::fs::create_dir_all(&alvo).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&p_e3.perfil)
            .arg(&alvo)
            .status()
            .unwrap();
        assert!(status.success());

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-e3".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                processo_id,
                motivo: MotivoDaFalhaNoComputador::Politica,
                ..
            } if processo_id == "p-e3"
        ));
        assert!(!p_e3.raiz.exists());
        assert!(alvo.exists());
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn processo_real_com_arquivo_config_e_neto_segurando_stdout_emite_saiu_e_limpa() {
        let raiz = nova_pasta_teste_proc("neto_stdout");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_cmd_teste(&pastas, "2.1.332");
        preparar_terminal_teste(&pastas);

        let (iso, _nomes) = criar_isolamento_teste("neto", &pastas, 2);
        let vagas_iniciais = iso.vagas_livres();
        let (tx, mut rx) = mpsc::channel(64);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Ok(iso)),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        // Arquivo enviado antes do abrir grava somente no config do processo.
        ger.tratar(MensagemParaOComputador::Arquivo {
            processo_id: "p-neto".into(),
            caminho: "projects/c/sessao.jsonl".into(),
            parte: 0,
            partes: 1,
            base64: STANDARD.encode(b"CONTEUDO_CONFIG_OK"),
        })
        .await;
        let arq_config = pastas
            .para_processo("p-neto")
            .unwrap()
            .config
            .join("projects")
            .join("c")
            .join("sessao.jsonl");
        assert_eq!(std::fs::read(&arq_config).unwrap(), b"CONTEUDO_CONFIG_OK");

        // Inicia processo que lê o config próprio, gera neto segurando stdout e sai imediatamente.
        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-neto".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![
                "/d".into(),
                "/c".into(),
                "type".into(),
                r"%CLAUDE_CONFIG_DIR%\projects\c\sessao.jsonl".into(),
                "&".into(),
                "start".into(),
                "/b".into(),
                "cmd".into(),
                "/d".into(),
                "/c".into(),
                "set".into(),
                "/p".into(),
                "_=".into(),
                "&".into(),
                "echo".into(),
                "PAI_FIM".into(),
                "&".into(),
                "rem".into(),
            ],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        let esperado_config = pastas.para_processo("p-neto").unwrap().config;
        match rx.recv().await.unwrap() {
            MensagemDoComputador::Aberto {
                processo_id,
                config_dir,
                ..
            } => {
                assert_eq!(processo_id, "p-neto");
                assert_eq!(PathBuf::from(config_dir), esperado_config);
            }
            outro => panic!("esperava Aberto, veio {outro:?}"),
        }

        let mut viu_config = false;
        let mut viu_saiu = false;
        let inicio = Instant::now();
        while !viu_saiu {
            let msg = tokio::time::timeout(Duration::from_secs(8), rx.recv())
                .await
                .expect("Saiu não pode travar por neto segurando stdout")
                .unwrap();
            match msg {
                MensagemDoComputador::Stdout { linha, .. } => {
                    if linha.contains("CONTEUDO_CONFIG_OK") {
                        viu_config = true;
                    }
                }
                MensagemDoComputador::Saiu { processo_id, .. } => {
                    assert_eq!(processo_id, "p-neto");
                    viu_saiu = true;
                }
                _ => {}
            }
        }
        assert!(viu_config, "processo deveria ler seu próprio config");
        assert!(
            inicio.elapsed() < Duration::from_secs(8),
            "fechar_job deveria encerrar o neto rapidamente"
        );
        assert!(!pastas.processos.join("p-neto").exists());
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );
        assert_eq!(ger.contagem(), 0);

        // Arquivo enviado após saída deve ser recusado.
        assert!(ger
            .tratar_arquivo("p-neto", "tarde.txt", 0, 1, &STANDARD.encode(b"x"))
            .await
            .is_err());
        assert!(!pastas.processos.join("p-neto").exists());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn matar_todos_encerra_arvore_limpa_pastas_e_devolve_vaga() {
        let raiz = nova_pasta_teste_proc("matar_todos_real");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_cmd_teste(&pastas, "2.1.332");
        preparar_terminal_teste(&pastas);

        let (iso, _nomes) = criar_isolamento_teste("matar", &pastas, 2);
        let vagas_iniciais = iso.vagas_livres();
        let (tx, mut rx) = mpsc::channel(32);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Ok(iso)),
            tx,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_rede_para_teste(Ok(()));

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-vivo".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![
                "/d".into(),
                "/c".into(),
                "echo".into(),
                "VIVO".into(),
                "&".into(),
                "set".into(),
                "/p".into(),
                "_=".into(),
                "&".into(),
                "rem".into(),
            ],
            env: env_portao_valido(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        assert!(matches!(
            rx.recv().await.unwrap(),
            MensagemDoComputador::Aberto { processo_id, .. } if processo_id == "p-vivo"
        ));

        ger.matar_todos().await;

        assert!(!pastas.processos.join("p-vivo").exists());
        assert_eq!(
            ger.isolamento.as_ref().as_ref().unwrap().vagas_livres(),
            vagas_iniciais
        );
        assert_eq!(ger.contagem(), 0);

        let _ = std::fs::remove_dir_all(&raiz);
    }

    struct FonteRedeFalsaTeste {
        firewall: Result<firewall::EstadoDoFirewall, String>,
        redes: Result<firewall::EstadoDasRedes, String>,
    }

    impl firewall::FontePoliticaRede for FonteRedeFalsaTeste {
        fn estado_firewall(&self) -> Result<firewall::EstadoDoFirewall, String> {
            self.firewall.clone()
        }

        fn estado_redes(&self) -> Result<firewall::EstadoDasRedes, String> {
            self.redes.clone()
        }
    }

    #[tokio::test]
    async fn politica_abertura_por_trait_falsa_recusa_ou_permite() {
        let raiz = nova_pasta_teste_proc("trait_rede");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();
        preparar_claude_teste(&pastas, "2.1.332", b"dummy");
        preparar_terminal_teste(&pastas);

        // 1) Release com regra ausente/desabilitada/SID errado recusa como Politica
        let (tx1, mut rx1) = mpsc::channel(8);
        let ger1 = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("chegou no isolamento".into())),
            tx1,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_fonte_rede_para_teste(
            false,
            Arc::new(FonteRedeFalsaTeste {
                firewall: Ok(firewall::EstadoDoFirewall {
                    regras_ok: false,
                    firewall_ativo: true,
                }),
                redes: Ok(firewall::EstadoDasRedes {
                    tem_publica: false,
                    todas_privadas: true,
                }),
            }),
        );
        ger1.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-fw-1".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx1.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                motivo: MotivoDaFalhaNoComputador::Politica,
                detalhe: Some(d),
                ..
            } if d == firewall::MOTIVO_PROTECAO_REDE_AUSENTE
        ));

        // 2) Release com firewall desligado em rede pública recusa como Politica
        let (tx2, mut rx2) = mpsc::channel(8);
        let ger2 = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("chegou no isolamento".into())),
            tx2,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_fonte_rede_para_teste(
            false,
            Arc::new(FonteRedeFalsaTeste {
                firewall: Ok(firewall::EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: false,
                }),
                redes: Ok(firewall::EstadoDasRedes {
                    tem_publica: true,
                    todas_privadas: false,
                }),
            }),
        );
        ger2.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-fw-2".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx2.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                motivo: MotivoDaFalhaNoComputador::Politica,
                detalhe: Some(d),
                ..
            } if d == firewall::MOTIVO_PROTECAO_REDE_AUSENTE
        ));

        // 3) Release com firewall desligado mas todas as redes Privadas passa da rede até o isolamento
        let (tx3, mut rx3) = mpsc::channel(8);
        let ger3 = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("chegou no isolamento".into())),
            tx3,
            "wss://flow.example/motor/tunel".into(),
        )
        .com_fonte_rede_para_teste(
            false,
            Arc::new(FonteRedeFalsaTeste {
                firewall: Ok(firewall::EstadoDoFirewall {
                    regras_ok: true,
                    firewall_ativo: false,
                }),
                redes: Ok(firewall::EstadoDasRedes {
                    tem_publica: false,
                    todas_privadas: true,
                }),
            }),
        );
        ger3.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p-fw-3".into(),
            versao_do_claude: "2.1.332".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;
        assert!(matches!(
            rx3.recv().await.unwrap(),
            MensagemDoComputador::Falha {
                motivo: MotivoDaFalhaNoComputador::Erro,
                detalhe: Some(d),
                ..
            } if d.contains("chegou no isolamento")
        ));

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn cota_global_arquivo_soma_processos_e_libera_ao_limpar() {
        let raiz = nova_pasta_teste_proc("cota_global_arq");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();

        let (tx, _rx) = mpsc::channel(16);
        let ger_padrao = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("sem isolamento".into())),
            tx.clone(),
            "wss://flow.example/motor/tunel".into(),
        );
        assert_eq!(ger_padrao.teto_arquivo_global_bytes, 512 * 1024 * 1024);

        let ger = ger_padrao.com_teto_arquivo_global_para_teste(16);
        assert!(ger
            .tratar_arquivo("p-g1", "a.txt", 0, 1, &STANDARD.encode(&[b'a'; 10]))
            .await
            .is_ok());
        assert!(ger
            .tratar_arquivo("p-g2", "b.txt", 0, 1, &STANDARD.encode(&[b'b'; 7]))
            .await
            .is_err());
        assert!(ger
            .tratar_arquivo("p-g2", "b.txt", 0, 1, &STANDARD.encode(&[b'b'; 6]))
            .await
            .is_ok());

        ger.limpar_pre_abertura("p-g1").await;
        assert!(ger
            .tratar_arquivo("p-g2", "c.txt", 0, 1, &STANDARD.encode(&[b'c'; 10]))
            .await
            .is_ok());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn cota_global_plugins_evicta_menos_usados_e_preserva_em_uso() {
        let raiz = nova_pasta_teste_proc("cota_plugins");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();

        let (tx, _rx) = mpsc::channel(16);
        let ger_padrao = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("sem isolamento".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        );
        assert_eq!(ger_padrao.teto_plugins_disco_bytes, 1024 * 1024 * 1024);

        let ger = ger_padrao.com_teto_plugins_para_teste(25);
        // h1 (10 bytes), depois h2 (10 bytes)
        ger.tratar_plugin("h1", "a.bin", 0, 1, &STANDARD.encode(&[1u8; 10]))
            .await
            .unwrap();
        ger.tratar_plugin_pronto("h1").await.unwrap();
        ger.tratar_plugin("h2", "a.bin", 0, 1, &STANDARD.encode(&[2u8; 10]))
            .await
            .unwrap();
        ger.tratar_plugin_pronto("h2").await.unwrap();

        // Marca h1 como em uso por um processo ativo; h2 fica livre e é evictado quando h3 (10 bytes) entra.
        {
            let mut guarda = ger.estado.lock().await;
            let mut conjunto = HashSet::new();
            conjunto.insert("h1".to_string());
            guarda
                .plugins_em_uso_por_processo
                .insert("p-ativo".to_string(), conjunto);
            guarda.seq_uso_plugin += 1;
            let seq = guarda.seq_uso_plugin;
            guarda.uso_plugins.insert("h1".to_string(), seq);
        }

        ger.tratar_plugin("h3", "a.bin", 0, 1, &STANDARD.encode(&[3u8; 10]))
            .await
            .unwrap();
        ger.tratar_plugin_pronto("h3").await.unwrap();

        assert!(pastas.plugins.join("h1").exists(), "plugin em uso não pode ser removido");
        assert!(!pastas.plugins.join("h2").exists(), "plugin livre deve ser removido");
        assert!(pastas.plugins.join("h3").exists(), "novo plugin deve permanecer");
        assert_eq!(ger.plugins_prontos(), vec!["h1".to_string(), "h3".to_string()]);

        // Se h1 e h3 estiverem ambos em uso e ocuparem 20 bytes (teto 25), h4 de 10 bytes falha.
        {
            let mut guarda = ger.estado.lock().await;
            guarda
                .plugins_em_uso_por_processo
                .get_mut("p-ativo")
                .unwrap()
                .insert("h3".to_string());
        }
        assert!(ger
            .tratar_plugin("h4", "a.bin", 0, 1, &STANDARD.encode(&[4u8; 10]))
            .await
            .is_err());

        // Libera h1 e h3 com h1 sendo mais recente que h3 -> h5 (10 bytes) evicta h3 (menos usado).
        {
            let mut guarda = ger.estado.lock().await;
            guarda.plugins_em_uso_por_processo.clear();
            guarda.seq_uso_plugin += 1;
            let seq = guarda.seq_uso_plugin;
            guarda.uso_plugins.insert("h1".to_string(), seq);
        }
        ger.tratar_plugin("h5", "a.bin", 0, 1, &STANDARD.encode(&[5u8; 10]))
            .await
            .unwrap();
        ger.tratar_plugin_pronto("h5").await.unwrap();
        assert!(pastas.plugins.join("h1").exists());
        assert!(!pastas.plugins.join("h3").exists());
        assert!(pastas.plugins.join("h5").exists());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn stdin_processo_ativo_acima_do_teto_mata_com_motivo() {
        let raiz = nova_pasta_teste_proc("stdin_teto");
        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().unwrap();

        let (tx, _rx) = mpsc::channel(8);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("sem isolamento".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        );
        assert_eq!(ger.teto_stdin_bytes, 64 * 1024 * 1024);

        let (canal, mut stdin_rx, bytes_fila) = CanalStdin::novo(16);
        let (morte_tx, mut morte_rx) = mpsc::unbounded_channel();
        let (encerrado_tx, encerrado_rx) = watch::channel(false);
        let cwd_seguro = Arc::new(CwdSeguro::abrir(&pastas.trabalho, "ag1/cli1").unwrap());

        {
            let mut guarda = ger.estado.lock().await;
            guarda.ativos.insert(
                "p-stdin-teto".to_string(),
                ProcessoAtivo {
                    stdin: canal,
                    morte_tx,
                    encerrado: encerrado_rx,
                    cwd_seguro,
                    transferencias: EstadoTransferenciasProcesso::novo(),
                },
            );
        }

        // Dentro do teto (10 bytes): aceita sem matar
        ger.tratar(MensagemParaOComputador::Stdin {
            processo_id: "p-stdin-teto".into(),
            dados: "0123456789".into(),
        })
        .await;
        assert_eq!(bytes_fila.load(Ordering::Acquire), 10);
        assert!(morte_rx.try_recv().is_err());

        // Acima do teto (+7 = 17 > 16): mata com motivo e envia Fechar
        ger.tratar(MensagemParaOComputador::Stdin {
            processo_id: "p-stdin-teto".into(),
            dados: "abcdefg".into(),
        })
        .await;

        let cmd = tokio::time::timeout(Duration::from_secs(2), morte_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match cmd {
            ComandoMorte::MatarComMotivo(motivo) => assert!(motivo.contains("64 MiB")),
            _ => panic!("esperava ComandoMorte::MatarComMotivo"),
        }
        assert!(matches!(stdin_rx.recv().await, Some(ItemDeStdin::Dados(_))));
        assert!(matches!(stdin_rx.recv().await, Some(ItemDeStdin::Fechar)));
        let _ = encerrado_tx.send(true);
        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn saida_com_orcamento_bloqueia_e_libera_ao_consumir() {
        assert_eq!(ORCAMENTO_SAIDA_BYTES, 64 * 1024 * 1024);

        let (saida, mut rx) = SaidaComOrcamento::canal(16, 200);
        assert_eq!(saida.orcamento_disponivel(), Some(200));

        let msg1 = MensagemDoComputador::Stdout {
            processo_id: "p1".into(),
            linha: "a".repeat(70),
        };
        let msg2 = MensagemDoComputador::Stdout {
            processo_id: "p1".into(),
            linha: "b".repeat(70),
        };

        // Primeira mensagem (~136 bytes) cabe em 200
        saida.send(msg1).await.unwrap();
        assert!(saida.orcamento_disponivel().unwrap() < 200);

        // Segunda mensagem (~136 bytes) excede o restante e bloqueia
        let saida_clone = saida.clone();
        let tarefa = tokio::spawn(async move { saida_clone.send(msg2).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !tarefa.is_finished(),
            "envio deve bloquear enquanto orçamento estiver esgotado"
        );

        // Ao receber e descartar a primeira (como o túnel faz após escrever no WebSocket), libera a segunda
        let recebida1 = rx.recv().await.unwrap();
        assert!(matches!(
            recebida1.mensagem,
            MensagemDoComputador::Stdout { .. }
        ));
        drop(recebida1);

        tokio::time::timeout(Duration::from_secs(2), tarefa)
            .await
            .expect("segunda mensagem deve desbloquear após liberação")
            .unwrap()
            .unwrap();

        let recebida2 = rx.recv().await.unwrap();
        drop(recebida2);
        assert_eq!(saida.orcamento_disponivel(), Some(200));
    }
}
