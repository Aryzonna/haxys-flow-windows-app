//! Gerenciamento do ciclo de vida dos processos `claude.exe` no computador.
//!
//! Recebe mensagens de processo vindas do túnel (`MensagemParaOComputador`), materializa
//! arquivos de sessão e plugins em `<motor>/sessoes` e `<motor>/plugins`, aplica a política de
//! isolamento (`politica`) e encaminha `stdout`/`stderr`/`aberto`/`saiu`/`falha` pelo canal.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex, Notify};

use super::claude;
use super::isolamento::{Isolamento, ProcessoIsolado};
use super::pastas::{self, Pastas};
use super::politica::{self, Marcadores};
use super::protocolo::{
    MensagemDoComputador, MensagemParaOComputador, MotivoDaFalhaNoComputador, SinalDeMorte,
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

struct ProcessoAtivo {
    stdin_tx: mpsc::UnboundedSender<ItemDeStdin>,
    morte_tx: mpsc::UnboundedSender<ComandoMorte>,
    encerrado: Arc<Notify>,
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
    ) -> Self {
        let plugins_iniciais = escanear_plugins_prontos(&pastas.plugins);
        let (contagem_tx, _) = watch::channel(0);

        Self {
            pastas,
            isolamento,
            saida,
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
            MensagemParaOComputador::Bemvindo { .. } => {}
        }
    }

    /// Encerra imediatamente todos os processos ativos (ex.: quando o túnel WebSocket cai).
    pub async fn matar_todos(&self) {
        let mut encerramentos = Vec::new();

        {
            let mut guarda = self.estado.lock().await;
            guarda.filas_pendentes.clear();

            for (_id, proc_ativo) in guarda.ativos.iter() {
                let _ = proc_ativo.stdin_tx.send(ItemDeStdin::Fechar);
                let _ = proc_ativo.morte_tx.send(ComandoMorte::Kill);
                encerramentos.push(Arc::clone(&proc_ativo.encerrado));
            }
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

        let args_conferidos = politica::conferir_args(args)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

        let cwd_dir = pastas::juntar_seguro(&self.pastas.trabalho, cwd)
            .map_err(|e| (MotivoDaFalhaNoComputador::Politica, e))?;

        tokio::fs::create_dir_all(config_dir)
            .await
            .map_err(|e| {
                (
                    MotivoDaFalhaNoComputador::Erro,
                    format!("falha ao criar pasta de sessão: {e}"),
                )
            })?;

        tokio::fs::create_dir_all(&cwd_dir).await.map_err(|e| {
            (
                MotivoDaFalhaNoComputador::Erro,
                format!("falha ao criar pasta de trabalho: {e}"),
            )
        })?;

        let config_abs = garantir_absoluto(config_dir);
        let cwd_abs = garantir_absoluto(&cwd_dir);
        let plugins_snapshot = self
            .plugins
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();

        let marcadores = Marcadores {
            config: config_abs.clone(),
            cwd: cwd_abs.clone(),
            plugins: plugins_snapshot,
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

        let env_final = politica::montar_env(&env_filtrado, &self.pastas, &config_abs);

        let exe = claude::caminho_do_claude(&self.pastas, versao_do_claude);
        let mut proc_isolado = isolamento
            .abrir(&exe, &args_finais, &cwd_abs, &env_final)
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
                },
            );
            let _ = self.contagem_tx.send(guarda.ativos.len() as u32);
        }

        let _ = self
            .saida
            .send(MensagemDoComputador::Aberto {
                processo_id: processo_id.to_string(),
                pid,
                config_dir: config_abs.to_string_lossy().into_owned(),
            })
            .await;

        let gerenciador = self.clone();
        let id_proc = processo_id.to_string();
        let config_limpar = config_abs;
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
        let mut guarda = self.estado.lock().await;
        guarda.ativos.remove(processo_id);
        guarda.filas_pendentes.remove(processo_id);
        if guarda.encerrados_recentes.len() >= LIMITE_HISTORICO_ENCERRADOS {
            guarda.encerrados_recentes.pop_front();
        }
        guarda.encerrados_recentes.push_back(processo_id.to_string());
        let _ = self.contagem_tx.send(guarda.ativos.len() as u32);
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
}
