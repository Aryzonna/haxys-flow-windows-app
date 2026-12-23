//! Gerenciamento do ciclo de vida dos processos `claude.exe` no computador.
//!
//! Recebe mensagens de processo vindas do túnel (`MensagemParaOComputador`), materializa
//! arquivos de sessão e plugins em `<motor>/sessoes` e `<motor>/plugins`, aplica a política de
//! isolamento (`politica`) e encaminha `stdout`/`stderr`/`aberto`/`saiu`/`falha` pelo canal.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex, Notify};

use super::claude;
use super::isolamento::{Isolamento, ProcessoIsolado};
use super::pastas::{self, CwdSeguro, Pastas};
use super::politica::{self, Marcadores};
use super::protocolo::{
    self, ItemDoCwd, MensagemDoComputador, MensagemParaOComputador, ModoArquivoDoCwd,
    MotivoDaFalhaNoComputador, SinalDeMorte,
};

/// Limite máximo simultâneo de processos `claude.exe` abertos pelo túnel.
pub const MAX_PROCESSOS: u32 = 3;

const PRAZO_SIGTERM: Duration = Duration::from_secs(3);
const PRAZO_MATAR_TODOS: Duration = Duration::from_secs(5);
const LIMITE_FILA_PENDENTE: usize = 1024;
const LIMITE_HISTORICO_ENCERRADOS: usize = 128;

enum ItemDeStdin {
    Dados(String),
    Fechar,
}

enum ComandoMorte {
    Term,
    Kill,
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
    tarefas: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl EstadoTransferenciasProcesso {
    fn novo() -> Arc<Self> {
        let (cancelado, _) = watch::channel(false);
        Arc::new(Self {
            cancelado,
            uploads: Mutex::new(HashMap::new()),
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

struct ProcessoAtivo {
    stdin_tx: mpsc::UnboundedSender<ItemDeStdin>,
    morte_tx: mpsc::UnboundedSender<ComandoMorte>,
    encerrado: Arc<Notify>,
    cwd_seguro: Arc<CwdSeguro>,
    transferencias: Arc<EstadoTransferenciasProcesso>,
}

struct EstadoInterno {
    ativos: HashMap<String, ProcessoAtivo>,
    reservados: HashSet<String>,
    filas_pendentes: HashMap<String, Vec<ItemDeStdin>>,
    encerrados_recentes: VecDeque<String>,
}

/// Gerencia os processos `claude.exe`, seus arquivos temporários e o cache de plugins.
#[derive(Clone)]
pub struct GerenciadorDeProcessos {
    pastas: Pastas,
    isolamento: Arc<Result<Isolamento, String>>,
    saida: mpsc::Sender<MensagemDoComputador>,
    url_ws: String,
    prazo_cwd: Duration,
    estado: Arc<Mutex<EstadoInterno>>,
    plugins: Arc<std::sync::Mutex<HashMap<String, PathBuf>>>,
    contagem_tx: watch::Sender<u32>,
}

impl GerenciadorDeProcessos {
    /// Cria o gerenciador carregando os hashes de plugins já prontos em disco.
    pub fn novo(
        pastas: Pastas,
        isolamento: Arc<Result<Isolamento, String>>,
        saida: mpsc::Sender<MensagemDoComputador>,
        url_ws: String,
    ) -> Self {
        let plugins_iniciais = escanear_plugins_prontos(&pastas.plugins);
        let (contagem_tx, _) = watch::channel(0);

        Self {
            pastas,
            isolamento,
            saida,
            url_ws,
            prazo_cwd: Duration::from_millis(protocolo::PRAZO_CWD_MS),
            estado: Arc::new(Mutex::new(EstadoInterno {
                ativos: HashMap::new(),
                reservados: HashSet::new(),
                filas_pendentes: HashMap::new(),
                encerrados_recentes: VecDeque::new(),
            })),
            plugins: Arc::new(std::sync::Mutex::new(plugins_iniciais)),
            contagem_tx,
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
                partes: _,
                base64,
            } => {
                if let Err(e) = self.tratar_arquivo(&processo_id, &caminho, parte, &base64).await {
                    crate::log_warn!(
                        "motor/processos: falha ao gravar arquivo '{caminho}' de '{processo_id}': {e}"
                    );
                }
            }
            MensagemParaOComputador::Plugin {
                hash,
                caminho,
                parte,
                partes: _,
                base64,
            } => {
                if let Err(e) = self.tratar_plugin(&hash, &caminho, parte, &base64).await {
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

    /// Encerra imediatamente todos os processos ativos (ex.: quando o túnel WebSocket cai).
    pub async fn matar_todos(&self) {
        let mut encerramentos = Vec::new();
        let mut transferencias = Vec::new();

        {
            let mut guarda = self.estado.lock().await;
            guarda.filas_pendentes.clear();

            for (_id, proc_ativo) in guarda.ativos.iter() {
                let _ = proc_ativo.stdin_tx.send(ItemDeStdin::Fechar);
                let _ = proc_ativo.morte_tx.send(ComandoMorte::Kill);
                encerramentos.push(Arc::clone(&proc_ativo.encerrado));
                transferencias.push(Arc::clone(&proc_ativo.transferencias));
            }
        }

        for t in transferencias {
            t.cancelar_e_aguardar().await;
        }

        if encerramentos.is_empty() {
            return;
        }

        let _ = tokio::time::timeout(PRAZO_MATAR_TODOS, async {
            for notify in encerramentos {
                notify.notified().await;
            }
        })
        .await;
    }

    async fn tratar_arquivo(
        &self,
        processo_id: &str,
        caminho: &str,
        parte: u32,
        dados_base64: &str,
    ) -> Result<(), String> {
        let pasta_sessao = pastas::juntar_seguro(&self.pastas.sessoes, processo_id)?;
        let destino = pastas::juntar_seguro(&pasta_sessao, caminho)?;
        gravar_pedaco(&destino, parte, dados_base64).await
    }

    async fn tratar_plugin(
        &self,
        hash: &str,
        caminho: &str,
        parte: u32,
        dados_base64: &str,
    ) -> Result<(), String> {
        validar_hash_plugin(&self.pastas.plugins, hash)?;
        let pasta_parcial =
            pastas::juntar_seguro(&self.pastas.plugins, &format!("{hash}.parcial"))?;
        let destino = pastas::juntar_seguro(&pasta_parcial, caminho)?;
        gravar_pedaco(&destino, parte, dados_base64).await
    }

    async fn tratar_plugin_pronto(&self, hash: &str) -> Result<(), String> {
        validar_hash_plugin(&self.pastas.plugins, hash)?;
        let pasta_parcial =
            pastas::juntar_seguro(&self.pastas.plugins, &format!("{hash}.parcial"))?;
        let pasta_final = pastas::juntar_seguro(&self.pastas.plugins, hash)?;

        let parcial_existe = tokio::fs::try_exists(&pasta_parcial)
            .await
            .map_err(|e| format!("falha ao inspecionar '{hash}.parcial': {e}"))?;

        if parcial_existe {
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
        Ok(())
    }

    async fn tratar_abrir(
        &self,
        processo_id: String,
        versao_do_claude: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: String,
    ) {
        let config_dir = match pastas::juntar_seguro(&self.pastas.sessoes, &processo_id) {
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
                guarda.filas_pendentes.remove(&processo_id);
                drop(guarda);
                let _ = tokio::fs::remove_dir_all(&config_dir).await;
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
                &config_dir,
            )
            .await;

        if let Err((motivo, detalhe)) = resultado {
            {
                let mut guarda = self.estado.lock().await;
                guarda.reservados.remove(&processo_id);
                guarda.filas_pendentes.remove(&processo_id);
            }
            let _ = tokio::fs::remove_dir_all(&config_dir).await;
            self.enviar_falha(processo_id, motivo, Some(detalhe)).await;
        }
    }

    async fn preparar_e_abrir(
        &self,
        processo_id: &str,
        versao_do_claude: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &str,
        config_dir: &Path,
    ) -> Result<(), (MotivoDaFalhaNoComputador, String)> {
        if !claude::pronto(&self.pastas, versao_do_claude) {
            return Err((
                MotivoDaFalhaNoComputador::ClaudeAusente,
                format!("Claude {versao_do_claude} não está pronto"),
            ));
        }

        let isolamento = match self.isolamento.as_ref() {
            Ok(iso) => iso,
            Err(msg) => {
                return Err((
                    MotivoDaFalhaNoComputador::Erro,
                    format!("isolamento indisponível: {msg}"),
                ));
            }
        };

        let plugins_snapshot = self
            .plugins
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();

        let contexto = preparar_contexto_abertura(
            args,
            env,
            cwd,
            config_dir,
            &self.pastas,
            &plugins_snapshot,
            &self.url_ws,
        )?;

        tokio::fs::create_dir_all(config_dir)
            .await
            .map_err(|e| {
                (
                    MotivoDaFalhaNoComputador::Erro,
                    format!("falha ao criar pasta de sessão: {e}"),
                )
            })?;

        let exe = claude::caminho_do_claude(&self.pastas, versao_do_claude);
        let mut proc_isolado = isolamento
            .abrir(&exe, &contexto.args_finais, &contexto.cwd_abs, &contexto.env_final)
            .map_err(|e| {
                (
                    MotivoDaFalhaNoComputador::Erro,
                    format!("falha ao abrir claude.exe: {e}"),
                )
            })?;

        let pid = proc_isolado.pid();

        #[cfg(windows)]
        let job = prender_no_job_object(proc_isolado.handle_bruto());

        let (child_stdin, child_stdout, child_stderr) = match (
            proc_isolado.stdin.take(),
            proc_isolado.stdout.take(),
            proc_isolado.stderr.take(),
        ) {
            (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
            (stdin, stdout, _) => {
                let _ = proc_isolado.matar();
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
            return Err((
                MotivoDaFalhaNoComputador::Erro,
                format!("falha ao retomar claude.exe: {e}"),
            ));
        }

        let proc_isolado = Arc::new(proc_isolado);

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let (morte_tx, morte_rx) = mpsc::unbounded_channel();
        let encerrado = Arc::new(Notify::new());

        let stdin_task = iniciar_escritor_stdin(child_stdin, stdin_rx, processo_id.to_string());
        let stdout_task = iniciar_leitor_linha(
            child_stdout,
            processo_id.to_string(),
            self.saida.clone(),
            false,
        );
        let stderr_task = iniciar_leitor_linha(
            child_stderr,
            processo_id.to_string(),
            self.saida.clone(),
            true,
        );

        let cwd_seguro = Arc::new(contexto.cwd_seguro);
        let transferencias = EstadoTransferenciasProcesso::novo();

        {
            let mut guarda = self.estado.lock().await;
            guarda.reservados.remove(processo_id);

            if let Some(pendentes) = guarda.filas_pendentes.remove(processo_id) {
                for item in pendentes {
                    let _ = stdin_tx.send(item);
                }
            }

            guarda.ativos.insert(
                processo_id.to_string(),
                ProcessoAtivo {
                    stdin_tx,
                    morte_tx,
                    encerrado: Arc::clone(&encerrado),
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
        let config_limpar = contexto.config_abs;
        tokio::spawn(async move {
            #[cfg(windows)]
            let _job = job;

            let resultado = esperar_processo(proc_isolado, morte_rx).await;

            let _ = stdout_task.await;
            let _ = stderr_task.await;
            stdin_task.abort();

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

            let _ = gerenciador
                .saida
                .send(MensagemDoComputador::Saiu {
                    processo_id: id_proc.clone(),
                    codigo,
                    sinal: None,
                    motivo: None,
                })
                .await;

            if let Err(e) = tokio::fs::remove_dir_all(&config_limpar).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::log_warn!(
                        "motor/processos: falha ao apagar sessão '{id_proc}': {e}"
                    );
                }
            }

            encerrado.notify_waiters();
        });

        Ok(())
    }

    async fn registrar_saida(&self, processo_id: &str) {
        let ativo = {
            let mut guarda = self.estado.lock().await;
            let ativo = guarda.ativos.remove(processo_id);
            guarda.filas_pendentes.remove(processo_id);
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

        let cancelar_rx = transferencias.cancelado.subscribe();
        let transferencias_clone = Arc::clone(&transferencias);
        let saida = self.saida.clone();
        let handle = tokio::spawn(async move {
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

        let cancelar_rx = transferencias.cancelado.subscribe();
        let transferencias_clone = Arc::clone(&transferencias);
        let saida = self.saida.clone();
        let handle = tokio::spawn(async move {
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
        let mut guarda = self.estado.lock().await;
        if let Some(ativo) = guarda.ativos.get(processo_id) {
            let _ = ativo.stdin_tx.send(item);
            return;
        }
        if guarda.encerrados_recentes.iter().any(|id| id == processo_id) {
            return;
        }
        let fila = guarda
            .filas_pendentes
            .entry(processo_id.to_string())
            .or_default();
        if fila.len() < LIMITE_FILA_PENDENTE {
            fila.push(item);
        } else {
            crate::log_warn!(
                "motor/processos: fila pendente de stdin cheia para '{processo_id}'"
            );
        }
    }

    async fn tratar_matar(&self, processo_id: &str, sinal: SinalDeMorte) {
        let guarda = self.estado.lock().await;
        let Some(ativo) = guarda.ativos.get(processo_id) else {
            return;
        };

        let _ = ativo.stdin_tx.send(ItemDeStdin::Fechar);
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
) -> Result<Option<i32>, String> {
    let mut prazo_sigterm: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut espera = std::pin::pin!(processo.esperar());

    loop {
        tokio::select! {
            res = &mut espera => {
                return res;
            }
            cmd = morte_rx.recv() => {
                match cmd {
                    Some(ComandoMorte::Kill) => {
                        if let Err(e) = processo.matar() {
                            crate::log_warn!("motor/processos: falha ao matar processo: {e}");
                        }
                        return espera.await;
                    }
                    Some(ComandoMorte::Term) => {
                        if prazo_sigterm.is_none() {
                            prazo_sigterm = Some(Box::pin(tokio::time::sleep(PRAZO_SIGTERM)));
                        }
                    }
                    None => {
                        return espera.await;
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
                return espera.await;
            }
        }
    }
}

fn iniciar_escritor_stdin<W>(
    mut stdin: W,
    mut rx: mpsc::UnboundedReceiver<ItemDeStdin>,
    processo_id: String,
) -> tokio::task::JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            match item {
                ItemDeStdin::Dados(dados) => {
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

fn iniciar_leitor_linha<R>(
    leitor: R,
    processo_id: String,
    saida: mpsc::Sender<MensagemDoComputador>,
    eh_stderr: bool,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(leitor);
        let mut buf = Vec::new();

        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    if buf.last() == Some(&b'\n') {
                        buf.pop();
                        if buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                    }
                    let linha = String::from_utf8_lossy(&buf).into_owned();
                    let msg = if eh_stderr {
                        MensagemDoComputador::Stderr {
                            processo_id: processo_id.clone(),
                            linha,
                        }
                    } else {
                        MensagemDoComputador::Stdout {
                            processo_id: processo_id.clone(),
                            linha,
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

async fn gravar_pedaco(destino: &Path, parte: u32, dados_base64: &str) -> Result<(), String> {
    let bytes = STANDARD
        .decode(dados_base64.as_bytes())
        .map_err(|e| format!("base64 inválido: {e}"))?;

    if let Some(pai) = destino.parent() {
        tokio::fs::create_dir_all(pai)
            .await
            .map_err(|e| format!("falha ao criar pasta '{}': {e}", pai.display()))?;
    }

    let mut arquivo = if parte == 0 {
        tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(destino)
            .await
    } else {
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(destino)
            .await
    }
    .map_err(|e| format!("falha ao abrir '{}': {e}", destino.display()))?;

    arquivo
        .write_all(&bytes)
        .await
        .map_err(|e| format!("falha ao escrever '{}': {e}", destino.display()))?;
    arquivo
        .flush()
        .await
        .map_err(|e| format!("falha ao sincronizar '{}': {e}", destino.display()))?;

    Ok(())
}

fn validar_hash_plugin(plugins_base: &Path, hash: &str) -> Result<(), String> {
    if hash.ends_with(".parcial") {
        return Err(format!("hash de plugin inválido: '{hash}'"));
    }
    pastas::juntar_seguro(plugins_base, hash).map(|_| ())
}

fn escanear_plugins_prontos(plugins_base: &Path) -> HashMap<String, PathBuf> {
    let mut mapa = HashMap::new();
    let Ok(entradas) = std::fs::read_dir(plugins_base) else {
        return mapa;
    };

    for entrada in entradas.flatten() {
        let caminho = entrada.path();
        if !caminho.is_dir() {
            continue;
        }
        let Some(nome) = entrada.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if nome.starts_with('.') || nome.ends_with(".parcial") {
            continue;
        }
        mapa.insert(nome, caminho);
    }

    mapa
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
    config_dir: &Path,
    pastas: &Pastas,
    plugins_snapshot: &HashMap<String, PathBuf>,
    url_ws: &str,
) -> Result<ContextoAbertura, (MotivoDaFalhaNoComputador, String)> {
    let args_conferidos = politica::conferir_args(args)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    let cwd_seguro = CwdSeguro::abrir(&pastas.trabalho, cwd)
        .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

    let config_abs = garantir_absoluto(config_dir);
    let cwd_abs = garantir_absoluto(cwd_seguro.raiz());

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

    let env_final = politica::montar_env(&env_filtrado, pastas, &config_abs);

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
    saida: &mpsc::Sender<MensagemDoComputador>,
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
    saida: mpsc::Sender<MensagemDoComputador>,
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

#[cfg(windows)]
struct JobObject(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for JobObject {}

#[cfg(windows)]
unsafe impl Sync for JobObject {}

#[cfg(windows)]
impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn prender_no_job_object(processo: windows::Win32::Foundation::HANDLE) -> Option<JobObject> {
    use windows::core::PCWSTR;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    if processo.is_invalid() {
        return None;
    }
    unsafe {
        let job = match CreateJobObjectW(None, PCWSTR::null()) {
            Ok(h) => h,
            Err(e) => {
                crate::log_warn!("motor/processos: CreateJobObjectW falhou: {e}");
                return None;
            }
        };
        let guard = JobObject(job);

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            crate::log_warn!("motor/processos: SetInformationJobObject falhou: {e}");
            return None;
        }

        if let Err(e) = AssignProcessToJobObject(job, processo) {
            crate::log_warn!("motor/processos: AssignProcessToJobObject falhou: {e}");
            return None;
        }

        Some(guard)
    }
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
            pastas.sessoes.join("p1").join("projects").join("c").join("sessao.jsonl"),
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
        assert!(!pastas.sessoes.join("p1").exists());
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

        let dir_claude = pastas.claude.join("1.0.0");
        std::fs::create_dir_all(&dir_claude).unwrap();
        std::fs::write(dir_claude.join("claude.exe"), b"dummy").unwrap();
        std::fs::write(
            dir_claude.join("verificado.json"),
            r#"{"sha256":"abc123","size":5}"#,
        )
        .unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let ger = GerenciadorDeProcessos::novo(
            pastas.clone(),
            Arc::new(Err("AppContainer bloqueado".into())),
            tx,
            "wss://flow.example/motor/tunel".into(),
        );

        ger.tratar(MensagemParaOComputador::Abrir {
            processo_id: "p_iso".into(),
            versao_do_claude: "1.0.0".into(),
            args: vec![],
            env: BTreeMap::new(),
            cwd: "ag1/cli1".into(),
        })
        .await;

        let resp = rx.recv().await.unwrap();
        assert_eq!(
            resp,
            MensagemDoComputador::Falha {
                processo_id: "p_iso".into(),
                motivo: MotivoDaFalhaNoComputador::Erro,
                detalhe: Some("isolamento indisponível: AppContainer bloqueado".into()),
            }
        );
        assert!(!pastas.sessoes.join("p_iso").exists());
        assert!(!pastas.trabalho.join("ag1").exists());
        assert_eq!(ger.contagem(), 0);

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[tokio::test]
    async fn escritor_stdin_generalizado_filtra_e_escreve() {
        use tokio::io::AsyncReadExt;

        let (escrita, mut leitura) = tokio::io::duplex(512);
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let tarefa = iniciar_escritor_stdin(escrita, stdin_rx, "p_stdin".into());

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

        async fn inserir_ativo_para_teste(&self, processo_id: &str, cwd: &str) {
            let cwd_seguro = Arc::new(
                CwdSeguro::abrir(&self.pastas.trabalho, cwd).expect("cwd de teste deve abrir"),
            );
            let (stdin_tx, _stdin_rx) = mpsc::unbounded_channel();
            let (morte_tx, mut morte_rx) = mpsc::unbounded_channel();
            let encerrado = Arc::new(Notify::new());
            let encerrado_clone = Arc::clone(&encerrado);
            tokio::spawn(async move {
                while let Some(cmd) = morte_rx.recv().await {
                    if matches!(cmd, ComandoMorte::Kill) {
                        encerrado_clone.notify_waiters();
                        break;
                    }
                }
            });

            let mut guarda = self.estado.lock().await;
            guarda.ativos.insert(
                processo_id.to_string(),
                ProcessoAtivo {
                    stdin_tx,
                    morte_tx,
                    encerrado,
                    cwd_seguro,
                    transferencias: EstadoTransferenciasProcesso::novo(),
                },
            );
        }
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
        let config_dir = pastas.sessoes.join("p1");
        let plugins = HashMap::new();

        let mut env_ok = BTreeMap::new();
        env_ok.insert("ANTHROPIC_BASE_URL".into(), "https://flow.example/motor/api".into());
        env_ok.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
            "sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde".into(),
        );

        let ok = preparar_contexto_abertura(
            &[],
            &env_ok,
            "ag1/cli1",
            &config_dir,
            &pastas,
            &plugins,
            "wss://flow.example/motor/tunel",
        )
        .expect("contexto válido deve passar");
        assert!(ok.cwd_seguro.raiz().ends_with(Path::new("ag1").join("cli1")));
        drop(ok);

        let mut env_ruim = env_ok.clone();
        env_ruim.insert("ANTHROPIC_BASE_URL".into(), "https://evil.example/motor/api".into());
        let err_portao = preparar_contexto_abertura(
            &[],
            &env_ruim,
            "ag1/cli1",
            &config_dir,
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
            &config_dir,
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
}
