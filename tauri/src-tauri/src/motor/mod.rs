//! Motor local do Claude no computador (túnel, processos, binário e cofre).
//!
//! Mantém o estado compartilhado exposto à tela do Flow (`EstadoDoMotorNoApp`) e a árvore
//! isolada de pastas sob `<app_local_data_dir>/motor`.

pub mod claude;
pub mod cofre;
pub mod isolamento;
pub mod pastas;
pub mod politica;
pub mod processos;
pub mod protocolo;
pub mod terminal;
pub mod tunel;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Wry};
use tokio::sync::{watch, Mutex as AsyncMutex, RwLock};

use pastas::Pastas;

const TIMEOUT_PARADA_LACO: Duration = Duration::from_secs(5);
const TIMEOUT_ENCERRAR: Duration = Duration::from_secs(8);
const INTERVALO_RETENTATIVA_PREPARACAO: Duration = Duration::from_secs(10 * 60);

/// Estado do binário do Claude gerenciado pelo app (`EstadoDoMotorNoApp.claude` no contrato).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EstadoDoClaude {
    pub versao: Option<String>,
    pub pronto: bool,
    pub baixando: bool,
    pub progresso: Option<f64>,
}

/// Estado do motor enviado para o site do Flow via ponte (`window.haxys.app.motorEstado()`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EstadoDoMotorNoApp {
    pub pareado: bool,
    pub computador_id: Option<String>,
    pub conectado: bool,
    pub nome_do_computador: String,
    pub versao_do_app: String,
    pub claude: EstadoDoClaude,
    pub processos: u32,
    pub erro: Option<String>,
}

struct ControleDoLaco {
    parar: watch::Sender<bool>,
    tarefa: tokio::task::JoinHandle<()>,
}

struct GuardaAbortarTarefa(Option<tokio::task::JoinHandle<()>>);

impl Drop for GuardaAbortarTarefa {
    fn drop(&mut self) {
        if let Some(tarefa) = self.0.take() {
            tarefa.abort();
        }
    }
}

struct MotorInterno {
    #[cfg(not(test))]
    app: AppHandle<Wry>,
    #[cfg(test)]
    app: Option<AppHandle<Wry>>,
    pastas: Pastas,
    pastas_validas: bool,
    isolamento: std::sync::RwLock<Arc<Result<isolamento::Isolamento, String>>>,
    erro_preparacao: std::sync::RwLock<Option<String>>,
    preparacao_pronta_tx: watch::Sender<bool>,
    estado: RwLock<EstadoDoMotorNoApp>,
    claude_download: claude::CoordenadorDeDownload,
    laco: AsyncMutex<Option<ControleDoLaco>>,
    retentativa_preparacao: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    operacao_pareamento: AsyncMutex<()>,
    gerenciador_processos: std::sync::Mutex<Option<processos::GerenciadorDeProcessos>>,
    encerrar_tx: watch::Sender<bool>,
    encerrado: AtomicBool,
    trava_encerrar: AsyncMutex<()>,
    #[cfg(test)]
    em_teste: bool,
    #[cfg(test)]
    token_teste: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    nomes_isolamento_teste: Option<Vec<String>>,
    #[cfg(test)]
    ao_matar_todos_teste: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Liga o provedor de criptografia do TLS. O `reqwest` daqui não traz um, e contar com o que o
/// túnel instala ao conectar faria um download feito antes dele derrubar a tarefa.
pub(crate) fn garantir_criptografia() {
    static UMA_VEZ: std::sync::Once = std::sync::Once::new();
    UMA_VEZ.call_once(|| {
        // Err = outro módulo já instalou; serve igual.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Handle clonável do motor compartilhado entre o túnel, os comandos da ponte e os processos.
#[derive(Clone)]
pub struct Motor {
    interno: Arc<MotorInterno>,
}

impl Motor {
    /// Inicializa o motor garantindo que sempre exista; erros de pasta base ou isolamento ficam em `estado.erro` com nova tentativa em `parear` e a cada 10 min.
    pub fn iniciar(app: AppHandle<Wry>) -> Self {
        let (pastas, pastas_validas, erro_do_app) = match Pastas::do_app(&app) {
            Ok(p) => (p, true, None),
            Err(e) => {
                crate::log_warn!("motor: falha ao resolver pastas do app: {e}");
                let fallback =
                    Pastas::de_base(std::env::temp_dir().join("haxys-flow-motor-indisponivel"));
                (fallback, false, Some(e))
            }
        };

        let (resultado_isolamento, erro_prep) = if let Some(erro) = erro_do_app {
            (Err(erro.clone()), Some(erro))
        } else {
            preparar_e_isolar_sync(&pastas, None)
        };

        let (pareamento, tem_token) = if pastas_validas {
            let pareamento = cofre::ler_pareamento(&pastas.dados);
            if pareamento.is_none()
                && (cofre::ler_token().is_some() || cofre::existe_pareamento(&pastas.dados))
            {
                crate::log_warn!(
                    "motor: pareamento ausente ou inválido; removendo token salvo"
                );
                let _ = cofre::apagar_token();
            }
            let tem_token = pareamento.is_some() && cofre::ler_token().is_some();
            (pareamento, tem_token)
        } else {
            (None, false)
        };
        let computador_id = if tem_token {
            pareamento.map(|p| p.computador_id)
        } else {
            None
        };

        let prep_ok = erro_prep.is_none() && resultado_isolamento.is_ok();
        let (preparacao_pronta_tx, _) = watch::channel(prep_ok);
        let (encerrar_tx, _) = watch::channel(false);

        let estado = EstadoDoMotorNoApp {
            pareado: tem_token,
            computador_id,
            conectado: false,
            nome_do_computador: nome_do_computador_atual(),
            versao_do_app: app.package_info().version.to_string(),
            claude: EstadoDoClaude::default(),
            processos: 0,
            erro: erro_prep.clone(),
        };

        Self {
            interno: Arc::new(MotorInterno {
                #[cfg(not(test))]
                app,
                #[cfg(test)]
                app: Some(app),
                pastas,
                pastas_validas,
                isolamento: std::sync::RwLock::new(Arc::new(resultado_isolamento)),
                erro_preparacao: std::sync::RwLock::new(erro_prep),
                preparacao_pronta_tx,
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                retentativa_preparacao: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
                gerenciador_processos: std::sync::Mutex::new(None),
                encerrar_tx,
                encerrado: AtomicBool::new(false),
                trava_encerrar: AsyncMutex::new(()),
                #[cfg(test)]
                em_teste: false,
                #[cfg(test)]
                token_teste: std::sync::Mutex::new(None),
                #[cfg(test)]
                nomes_isolamento_teste: None,
                #[cfg(test)]
                ao_matar_todos_teste: std::sync::Mutex::new(None),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn de_teste(
        pastas: Pastas,
        isolamento: Result<isolamento::Isolamento, String>,
    ) -> Self {
        let prep_ok = isolamento.is_ok();
        let (preparacao_pronta_tx, _) = watch::channel(prep_ok);
        let (encerrar_tx, _) = watch::channel(false);
        let estado = EstadoDoMotorNoApp {
            pareado: false,
            computador_id: None,
            conectado: false,
            nome_do_computador: "PC-TESTE".into(),
            versao_do_app: "0.3.0-test".into(),
            claude: EstadoDoClaude::default(),
            processos: 0,
            erro: None,
        };
        Self {
            interno: Arc::new(MotorInterno {
                app: None,
                pastas,
                pastas_validas: true,
                isolamento: std::sync::RwLock::new(Arc::new(isolamento)),
                erro_preparacao: std::sync::RwLock::new(None),
                preparacao_pronta_tx,
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                retentativa_preparacao: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
                gerenciador_processos: std::sync::Mutex::new(None),
                encerrar_tx,
                encerrado: AtomicBool::new(false),
                trava_encerrar: AsyncMutex::new(()),
                em_teste: true,
                token_teste: std::sync::Mutex::new(None),
                nomes_isolamento_teste: None,
                ao_matar_todos_teste: std::sync::Mutex::new(None),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn de_teste_com_preparacao(
        pastas: Pastas,
        nomes_isolamento: Option<Vec<String>>,
    ) -> Self {
        let (resultado_isolamento, erro_prep) =
            preparar_e_isolar_sync(&pastas, nomes_isolamento.as_deref());
        let prep_ok = erro_prep.is_none() && resultado_isolamento.is_ok();
        let (preparacao_pronta_tx, _) = watch::channel(prep_ok);
        let (encerrar_tx, _) = watch::channel(false);
        let estado = EstadoDoMotorNoApp {
            pareado: false,
            computador_id: None,
            conectado: false,
            nome_do_computador: "PC-TESTE".into(),
            versao_do_app: "0.3.0-test".into(),
            claude: EstadoDoClaude::default(),
            processos: 0,
            erro: erro_prep.clone(),
        };
        Self {
            interno: Arc::new(MotorInterno {
                app: None,
                pastas,
                pastas_validas: true,
                isolamento: std::sync::RwLock::new(Arc::new(resultado_isolamento)),
                erro_preparacao: std::sync::RwLock::new(erro_prep),
                preparacao_pronta_tx,
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                retentativa_preparacao: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
                gerenciador_processos: std::sync::Mutex::new(None),
                encerrar_tx,
                encerrado: AtomicBool::new(false),
                trava_encerrar: AsyncMutex::new(()),
                em_teste: true,
                token_teste: std::sync::Mutex::new(None),
                nomes_isolamento_teste: nomes_isolamento,
                ao_matar_todos_teste: std::sync::Mutex::new(None),
            }),
        }
    }

    pub fn app(&self) -> &AppHandle<Wry> {
        #[cfg(not(test))]
        {
            &self.interno.app
        }
        #[cfg(test)]
        {
            self.interno
                .app
                .as_ref()
                .expect("Motor de teste sem AppHandle")
        }
    }

    pub fn pastas(&self) -> &Pastas {
        &self.interno.pastas
    }

    pub fn isolamento(&self) -> Arc<Result<isolamento::Isolamento, String>> {
        self.interno
            .isolamento
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn isolamento_ok(&self) -> bool {
        self.interno
            .isolamento
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_ok()
    }

    fn definir_isolamento(&self, novo: Result<isolamento::Isolamento, String>) {
        *self
            .interno
            .isolamento
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(novo);
    }

    pub(crate) fn erro_preparacao(&self) -> Option<String> {
        self.interno
            .erro_preparacao
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn definir_erro_preparacao(&self, erro: Option<String>) {
        *self
            .interno
            .erro_preparacao
            .write()
            .unwrap_or_else(|e| e.into_inner()) = erro;
    }

    pub(crate) fn observar_preparacao_pronta(&self) -> watch::Receiver<bool> {
        self.interno.preparacao_pronta_tx.subscribe()
    }

    pub(crate) fn pronto_geral_ok(&self) -> bool {
        terminal::pronto(&self.interno.pastas)
            && self.isolamento_ok()
            && self.erro_preparacao().is_none()
    }

    fn ultimo_erro_de_preparo_local(&self) -> Option<String> {
        if let Some(err_claude) = self.interno.claude_download.ultimo_erro() {
            return Some(err_claude);
        }
        if !terminal::pronto(&self.interno.pastas) {
            if let Some(err_term) = terminal::ultimo_erro() {
                return Some(err_term);
            }
        }
        None
    }

    pub async fn estado(&self) -> EstadoDoMotorNoApp {
        let mut estado = self.interno.estado.read().await.clone();
        estado.claude.pronto = estado.claude.pronto && self.pronto_geral_ok();
        if estado.erro.is_none() {
            if let Some(err_prep) = self.erro_preparacao() {
                estado.erro = Some(err_prep);
            } else if !estado.claude.pronto {
                estado.erro = self.ultimo_erro_de_preparo_local();
            }
        }
        estado
    }

    pub async fn definir_erro(&self, erro: impl Into<String>) {
        self.interno.estado.write().await.erro = Some(erro.into());
    }

    pub async fn limpar_erro(&self) {
        self.interno.estado.write().await.erro = self.erro_preparacao();
    }

    pub async fn definir_claude(&self, mut claude: EstadoDoClaude) {
        claude.pronto = claude.pronto && self.pronto_geral_ok();
        self.interno.estado.write().await.claude = claude;
    }

    pub async fn definir_processos(&self, processos: u32) {
        self.interno.estado.write().await.processos = processos;
    }

    pub async fn definir_conectado(&self, conectado: bool) {
        self.interno.estado.write().await.conectado = conectado;
    }

    pub(crate) async fn atualizar_conexao(
        &self,
        conectado: bool,
        erro: Option<Option<String>>,
    ) {
        let erro_prep = self.erro_preparacao();
        let mut estado = self.interno.estado.write().await;
        estado.conectado = conectado;
        if let Some(novo_erro) = erro {
            estado.erro = erro_prep.or(novo_erro);
        }
    }

    /// Inicia o laço do túnel se houver pareamento válido e token salvos.
    pub async fn iniciar_se_pareado(&self) {
        let _guarda = self.interno.operacao_pareamento.lock().await;
        if self.erro_preparacao().is_some() {
            self.iniciar_retentativa_preparacao(INTERVALO_RETENTATIVA_PREPARACAO)
                .await;
        }
        if !self.interno.pastas_validas {
            let mut estado = self.interno.estado.write().await;
            estado.pareado = false;
            estado.computador_id = None;
            estado.conectado = false;
            estado.erro = self.erro_preparacao();
            return;
        }

        let pareamento = cofre::ler_pareamento(&self.interno.pastas.dados);
        if pareamento.is_none()
            && (self.ler_token_atual().is_some()
                || cofre::existe_pareamento(&self.interno.pastas.dados))
        {
            crate::log_warn!(
                "motor: pareamento.json ausente ou inválido; apagando token e tratando como não pareado"
            );
            let _ = self.apagar_token_atual();
        }
        let tem_token = self.ler_token_atual().is_some();

        if let (Some(p), true) = (pareamento, tem_token) {
            {
                let mut estado = self.interno.estado.write().await;
                estado.pareado = true;
                estado.computador_id = Some(p.computador_id.clone());
                estado.erro = self.erro_preparacao();
            }
            crate::log_info!(
                "motor: pareamento encontrado (computador {}); iniciando túnel",
                p.computador_id
            );
            self.iniciar_laco_interno().await;
        } else {
            let mut estado = self.interno.estado.write().await;
            estado.pareado = false;
            estado.computador_id = None;
            estado.conectado = false;
            estado.erro = self.erro_preparacao();
            crate::log_info!("motor: não pareado; túnel inativo");
        }
    }

    /// Salva token no cofre e dados em `pareamento.json`, garante pastas/isolamento, e (re)inicia o laço do túnel.
    pub async fn parear(
        &self,
        token: String,
        computador_id: String,
        url: String,
    ) -> Result<(), String> {
        let token = token.trim().to_string();
        if token.is_empty() {
            return Err("Token de pareamento vazio.".into());
        }
        let computador_id = computador_id.trim().to_string();
        if computador_id.is_empty() {
            return Err("computadorId vazio.".into());
        }
        let url = url.trim().to_string();
        let _ = tunel::url_do_tunel_permitida(&url)?;

        let _guarda = self.interno.operacao_pareamento.lock().await;
        self.parar_laco_e_matar().await;

        if !self.interno.pastas_validas {
            return Err(self
                .erro_preparacao()
                .unwrap_or_else(|| "Falha ao resolver pastas do motor.".into()));
        }

        if !pastas_completas(&self.interno.pastas)
            || !self.isolamento_ok()
            || self.erro_preparacao().is_some()
        {
            if let Err(e) = self
                .preparar_e_isolar_ou_agendar(INTERVALO_RETENTATIVA_PREPARACAO)
                .await
            {
                if !pastas_completas(&self.interno.pastas) {
                    return Err(e);
                }
            }
        }

        self.guardar_token_atual(&token)?;
        let pareamento = cofre::Pareamento {
            computador_id: computador_id.clone(),
            url,
        };
        cofre::gravar_pareamento(&self.interno.pastas.dados, &pareamento)?;

        {
            let mut estado = self.interno.estado.write().await;
            estado.pareado = true;
            estado.computador_id = Some(computador_id.clone());
            estado.conectado = false;
            estado.processos = 0;
            estado.erro = self.erro_preparacao();
        }

        crate::log_info!("motor: computador {computador_id} pareado; iniciando túnel");
        self.iniciar_laco_interno().await;
        Ok(())
    }

    /// Para o laço, encerra os processos, remove token/pareamento/perfis AppContainer e apaga processos, trabalho e plugins.
    pub async fn desparear(&self) -> Result<(), String> {
        let _guarda = self.interno.operacao_pareamento.lock().await;
        self.parar_laco_e_matar().await;
        self.interno.claude_download.cancelar();

        let resultado = self.limpar_dados_e_pastas().await;
        {
            let mut estado = self.interno.estado.write().await;
            estado.pareado = false;
            estado.computador_id = None;
            estado.conectado = false;
            estado.claude = EstadoDoClaude::default();
            estado.processos = 0;
            estado.erro = self.erro_preparacao();
        }
        resultado?;
        crate::log_info!("motor: computador despareado");
        Ok(())
    }

    pub(crate) async fn desparear_por_recusa_401(&self, mensagem: &str) {
        self.matar_processos_ativos().await;
        if let Err(e) = self.limpar_dados_e_pastas().await {
            crate::log_warn!("motor: falha ao limpar dados após recusa 401: {e}");
        }
        let mut estado = self.interno.estado.write().await;
        estado.pareado = false;
        estado.computador_id = None;
        estado.conectado = false;
        estado.claude = EstadoDoClaude::default();
        estado.processos = 0;
        estado.erro = Some(mensagem.to_string());
    }

    /// Encerra o motor no fechamento ou atualização do app (prazo máximo de 8 s): mata agentes, encerra vagas e apaga `processos/*`.
    pub async fn encerrar(&self) {
        self.encerrar_com_prazo(TIMEOUT_ENCERRAR).await;
    }

    pub(crate) async fn encerrar_com_prazo(&self, prazo: Duration) {
        let _trava = self.interno.trava_encerrar.lock().await;
        if self.interno.encerrado.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::log_info!("motor: encerrando (prazo {} s)", prazo.as_secs());

        let _ = self.interno.encerrar_tx.send(true);
        self.interno.claude_download.cancelar();
        if !self.em_teste() {
            claude::cancelar();
            terminal::cancelar();
        }

        if let Some(tarefa_ret) = self.interno.retentativa_preparacao.lock().await.take() {
            tarefa_ret.abort();
        }

        let prazo_parada = prazo.saturating_sub(Duration::from_millis(500));
        let prazo_ativo = if prazo_parada.is_zero() {
            prazo
        } else {
            prazo_parada
        };

        let resultado = tokio::time::timeout(prazo_ativo, async {
            self.parar_laco_e_matar().await;
        })
        .await;

        if resultado.is_err() {
            crate::log_warn!(
                "motor: prazo de {} s esgotado ao encerrar; abortando laço e limpando sobras",
                prazo.as_secs()
            );
            if let Some(controle) = self.interno.laco.lock().await.take() {
                let _ = controle.parar.send(true);
                controle.tarefa.abort();
            }
            self.limpar_gerenciador();
        }

        self.limpar_processos_e_vagas_no_encerramento().await;
        self.definir_isolamento(Err("motor encerrado".into()));
        {
            let mut estado = self.interno.estado.write().await;
            estado.conectado = false;
            estado.processos = 0;
        }
        crate::log_info!("motor: encerramento concluído");
    }

    async fn limpar_processos_e_vagas_no_encerramento(&self) {
        let pasta_processos = self.interno.pastas.processos.clone();
        let em_teste = self.em_teste();
        let _ = tokio::task::spawn_blocking(move || {
            apagar_conteudo_processos(&pasta_processos);
            if !em_teste {
                if let Err(e) = remover_perfis_appcontainer() {
                    crate::log_warn!("motor: falha ao encerrar vagas AppContainer: {e}");
                }
            }
        })
        .await;
    }

    async fn preparar_e_isolar_ou_agendar(&self, intervalo_retentativa: Duration) -> Result<(), String> {
        let res = self.preparar_e_isolar_sem_agendar().await;
        if res.is_err() {
            self.iniciar_retentativa_preparacao(intervalo_retentativa)
                .await;
        }
        res
    }

    async fn preparar_e_isolar_sem_agendar(&self) -> Result<(), String> {
        if !self.interno.pastas_validas {
            return Err(self
                .erro_preparacao()
                .unwrap_or_else(|| "Falha ao resolver pastas do motor.".into()));
        }
        let anterior_prep_erro = self.erro_preparacao();
        let pastas = self.interno.pastas.clone();
        #[cfg(test)]
        let nomes_teste = self.interno.nomes_isolamento_teste.clone();
        #[cfg(not(test))]
        let nomes_teste: Option<Vec<String>> = None;

        let (res_iso, erro_prep) = tokio::task::spawn_blocking(move || {
            preparar_e_isolar_sync(&pastas, nomes_teste.as_deref())
        })
        .await
        .map_err(|e| format!("falha interna ao preparar motor: {e}"))?;

        let sucesso = erro_prep.is_none() && res_iso.is_ok();
        self.definir_isolamento(res_iso);
        self.definir_erro_preparacao(erro_prep.clone());
        let _ = self.interno.preparacao_pronta_tx.send(sucesso);

        if let Some(ref e) = erro_prep {
            self.interno.estado.write().await.erro = Some(e.clone());
            Err(e.clone())
        } else {
            {
                let mut estado = self.interno.estado.write().await;
                if estado.erro == anterior_prep_erro {
                    estado.erro = None;
                }
            }
            self.reavaliar_claude_pronto().await;
            Ok(())
        }
    }

    async fn iniciar_retentativa_preparacao(&self, intervalo: Duration) {
        if *self.interno.encerrar_tx.borrow() || self.interno.encerrado.load(Ordering::SeqCst) {
            return;
        }
        if !self.interno.pastas_validas || self.erro_preparacao().is_none() {
            return;
        }

        let mut guarda = self.interno.retentativa_preparacao.lock().await;
        if let Some(ref tarefa) = *guarda {
            if !tarefa.is_finished() {
                return;
            }
        }

        let motor = self.clone();
        let mut encerrar_rx = self.interno.encerrar_tx.subscribe();
        let tarefa = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = esperar_sinal_verdadeiro(&mut encerrar_rx) => break,
                    _ = tokio::time::sleep(intervalo) => {}
                }
                if *encerrar_rx.borrow() || motor.interno.encerrado.load(Ordering::SeqCst) {
                    break;
                }
                let _op = motor.interno.operacao_pareamento.lock().await;
                if *encerrar_rx.borrow() || motor.interno.encerrado.load(Ordering::SeqCst) {
                    break;
                }
                if motor.erro_preparacao().is_none() && motor.isolamento_ok() {
                    break;
                }
                if motor.preparar_e_isolar_sem_agendar().await.is_ok() {
                    crate::log_info!("motor: preparação/isolamento recuperados em nova tentativa");
                    break;
                }
            }
        });
        *guarda = Some(tarefa);
    }

    async fn iniciar_laco_interno(&self) {
        self.parar_laco_e_matar().await;
        let (parar, parar_rx) = watch::channel(false);
        let motor_clone = self.clone();
        let tarefa = tokio::spawn(async move {
            tunel::executar_laco(motor_clone, parar_rx).await;
        });
        *self.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });
    }

    async fn parar_laco_e_matar(&self) {
        let ger_antes = self.obter_gerenciador();
        if let Some(ref ger) = ger_antes {
            self.matar_no_gerenciador(ger).await;
        }
        let abortado = self.parar_laco_interno().await;
        if abortado {
            if let Some(ger_atual) = self.obter_gerenciador() {
                self.matar_no_gerenciador(&ger_atual).await;
            }
            if let Some(ref ger) = ger_antes {
                self.matar_no_gerenciador(ger).await;
            }
        }
        self.limpar_gerenciador();
    }

    async fn matar_no_gerenciador(&self, ger: &processos::GerenciadorDeProcessos) {
        #[cfg(test)]
        {
            let hook = self
                .interno
                .ao_matar_todos_teste
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = hook {
                cb();
            }
        }
        ger.matar_todos().await;
    }

    async fn parar_laco_interno(&self) -> bool {
        let controle = { self.interno.laco.lock().await.take() };
        let Some(controle) = controle else {
            return false;
        };
        let _ = controle.parar.send(true);
        let mut guarda = GuardaAbortarTarefa(Some(controle.tarefa));
        let res = {
            let tarefa = guarda.0.as_mut().expect("tarefa presente");
            tokio::time::timeout(TIMEOUT_PARADA_LACO, tarefa).await
        };
        match res {
            Ok(Ok(())) => {
                guarda.0.take();
                false
            }
            Ok(Err(e)) => {
                guarda.0.take();
                crate::log_warn!("motor: falha ao aguardar encerramento do túnel: {e}");
                false
            }
            Err(_) => {
                crate::log_warn!(
                    "motor: prazo de {} s esgotado ao parar túnel; abortando tarefa",
                    TIMEOUT_PARADA_LACO.as_secs()
                );
                if let Some(tarefa) = guarda.0.take() {
                    tarefa.abort();
                    let _ = tarefa.await;
                }
                true
            }
        }
    }

    pub(crate) fn obter_gerenciador(&self) -> Option<processos::GerenciadorDeProcessos> {
        self.interno
            .gerenciador_processos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn registrar_gerenciador(&self, ger: &processos::GerenciadorDeProcessos) {
        *self
            .interno
            .gerenciador_processos
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ger.clone());
    }

    pub(crate) fn limpar_gerenciador(&self) {
        *self
            .interno
            .gerenciador_processos
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn matar_processos_ativos(&self) {
        let ger = self
            .interno
            .gerenciador_processos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(ger) = ger {
            ger.matar_todos().await;
        }
    }

    async fn limpar_dados_e_pastas(&self) -> Result<(), String> {
        let mut erros = Vec::new();

        // Apaga o token sempre, independentemente de erros em disco ou nos perfis.
        if let Err(e) = self.apagar_token_atual() {
            erros.push(e);
        }
        if let Err(e) = cofre::apagar_pareamento(&self.interno.pastas.dados) {
            erros.push(e);
        }

        claude::definir_versao_anunciada(None);
        self.definir_isolamento(Err("motor despareado".into()));

        let mut pastas_remover = vec![
            &self.interno.pastas.processos,
            &self.interno.pastas.trabalho,
            &self.interno.pastas.plugins,
        ];
        if self.interno.pastas.sessoes != self.interno.pastas.processos {
            pastas_remover.push(&self.interno.pastas.sessoes);
        }

        for pasta in pastas_remover {
            match tokio::fs::remove_dir_all(pasta).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    erros.push(format!(
                        "falha ao apagar pasta '{}': {e}",
                        pasta.display()
                    ));
                }
            }
        }

        if !self.em_teste() {
            if let Err(e) = remover_perfis_appcontainer() {
                erros.push(e);
            }
        }

        // Garante mais uma vez a remoção do token mesmo se algo falhou antes.
        if !erros.is_empty() {
            let _ = self.apagar_token_atual();
            return Err(erros.join("; "));
        }
        Ok(())
    }

    pub(crate) fn ler_token_atual(&self) -> Option<String> {
        #[cfg(test)]
        if self.interno.em_teste {
            return self
                .interno
                .token_teste
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
        }
        cofre::ler_token()
    }

    fn guardar_token_atual(&self, token: &str) -> Result<(), String> {
        #[cfg(test)]
        if self.interno.em_teste {
            *self
                .interno
                .token_teste
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(token.to_string());
            return Ok(());
        }
        cofre::guardar_token(token)
    }

    pub(crate) fn apagar_token_atual(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.interno.em_teste {
            *self
                .interno
                .token_teste
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            return Ok(());
        }
        cofre::apagar_token()
    }

    fn em_teste(&self) -> bool {
        #[cfg(test)]
        {
            self.interno.em_teste
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    pub(crate) fn claude_coordenador(&self) -> &claude::CoordenadorDeDownload {
        &self.interno.claude_download
    }

    pub(crate) async fn atualizar_claude_e_erro(
        &self,
        mut claude: EstadoDoClaude,
        erro: Option<Option<String>>,
    ) {
        claude.pronto = claude.pronto && self.pronto_geral_ok();
        let erro_prep = self.erro_preparacao();
        let mut estado = self.interno.estado.write().await;
        estado.claude = claude;
        if let Some(novo_erro) = erro {
            estado.erro = erro_prep.or(novo_erro);
        }
    }

    pub(crate) async fn reavaliar_claude_pronto(&self) {
        let pronto_geral = self.pronto_geral_ok();
        let erro_prep = self.erro_preparacao();
        let mut estado = self.interno.estado.write().await;
        let claude_ok = estado
            .claude
            .versao
            .as_deref()
            .is_some_and(|v| claude::pronto(&self.interno.pastas, v));
        estado.claude.pronto = claude_ok && pronto_geral;
        if estado.claude.pronto && erro_prep.is_none() && estado.conectado {
            estado.erro = None;
        }
    }
}

fn preparar_e_isolar_sync(
    pastas: &Pastas,
    nomes_teste: Option<&[String]>,
) -> (Result<isolamento::Isolamento, String>, Option<String>) {
    if let Err(e) = pastas.preparar_base() {
        crate::log_warn!("motor: falha ao preparar pasta base: {e}");
        return (Err(e.clone()), Some(e));
    }
    pastas.migrar_antiga();
    if let Err(e) = pastas.criar_todas() {
        crate::log_warn!("motor: falha ao criar pastas do motor: {e}");
        return (Err(e.clone()), Some(e));
    }
    let resultado_isolamento = match nomes_teste {
        Some(nomes) => {
            let refs: Vec<&str> = nomes.iter().map(String::as_str).collect();
            isolamento::preparar_com_nomes(&refs, pastas)
        }
        None => isolamento::preparar(pastas),
    };
    registrar_log_isolamento(&resultado_isolamento);
    let erro = resultado_isolamento.as_ref().err().cloned();
    (resultado_isolamento, erro)
}

fn apagar_conteudo_processos(pasta_processos: &std::path::Path) {
    let Ok(entradas) = std::fs::read_dir(pasta_processos) else {
        return;
    };
    for entrada in entradas.flatten() {
        if let Err(e) = pastas::remover_sem_seguir_links(&entrada.path()) {
            crate::log_warn!(
                "motor: falha ao apagar sobra de processo '{}': {e}",
                entrada.path().display()
            );
        }
    }
}

async fn esperar_sinal_verdadeiro(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

fn registrar_log_isolamento(resultado: &Result<isolamento::Isolamento, String>) {
    match resultado {
        Ok(iso) => {
            crate::log_info!(
                "motor: isolamento AppContainer preparado ({} vagas, logon {})",
                iso.vagas_livres(),
                iso.logon_sid()
            );
        }
        Err(e) => {
            crate::log_warn!("motor: falha ao preparar isolamento AppContainer: {e}");
        }
    }
}

fn pastas_completas(pastas: &Pastas) -> bool {
    [
        &pastas.base,
        &pastas.dados,
        &pastas.claude,
        &pastas.terminal,
        &pastas.perfil,
        &pastas.tmp,
        &pastas.processos,
        &pastas.trabalho,
        &pastas.plugins,
    ]
    .into_iter()
    .all(|p| p.is_dir())
        && pastas.appdata_roaming().is_dir()
        && pastas.appdata_local().is_dir()
}

#[cfg(windows)]
fn remover_perfis_appcontainer() -> Result<(), String> {
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    use windows::Win32::Security::Isolation::DeleteAppContainerProfile;

    let mut erros = Vec::new();
    for nome in isolamento::NOMES {
        let utf16: Vec<u16> = nome.encode_utf16().chain(std::iter::once(0)).collect();
        let res = unsafe { DeleteAppContainerProfile(PCWSTR(utf16.as_ptr())) };
        match res {
            Ok(()) => {}
            Err(e)
                if e.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0)
                    || e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0)
                    || e.code() == HRESULT::from_win32(ERROR_PATH_NOT_FOUND.0) => {}
            Err(e) => erros.push(format!("falha ao remover perfil AppContainer '{nome}': {e}")),
        }
    }
    if erros.is_empty() {
        Ok(())
    } else {
        Err(erros.join("; "))
    }
}

#[cfg(not(windows))]
fn remover_perfis_appcontainer() -> Result<(), String> {
    Ok(())
}

fn nome_do_computador_atual() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estado_do_motor_serializa_exatamente_como_contrato_ts() {
        let estado = EstadoDoMotorNoApp {
            pareado: false,
            computador_id: None,
            conectado: false,
            nome_do_computador: "PC-TESTE".into(),
            versao_do_app: "0.2.5".into(),
            claude: EstadoDoClaude {
                versao: None,
                pronto: false,
                baixando: true,
                progresso: Some(0.5),
            },
            processos: 1,
            erro: Some("sem rede".into()),
        };

        let valor = serde_json::to_value(&estado).unwrap();
        let esperado = serde_json::json!({
            "pareado": false,
            "computadorId": null,
            "conectado": false,
            "nomeDoComputador": "PC-TESTE",
            "versaoDoApp": "0.2.5",
            "claude": {
                "versao": null,
                "pronto": false,
                "baixando": true,
                "progresso": 0.5
            },
            "processos": 1,
            "erro": "sem rede"
        });
        assert_eq!(valor, esperado);
    }

    #[cfg(test)]
    pub(crate) fn preparar_terminal_teste(pastas: &Pastas) {
        use sha2::{Digest, Sha256};

        const GANCHO_EMBUTIDO: &[u8] = include_bytes!("../../recursos/gancho/gancho.dll");

        let dir = terminal::pasta(pastas);
        std::fs::create_dir_all(&dir).unwrap();
        let pwsh_bytes = b"pwsh-teste";
        std::fs::write(terminal::caminho_do_pwsh(pastas), pwsh_bytes).unwrap();
        std::fs::write(terminal::caminho_do_gancho(pastas), GANCHO_EMBUTIDO).unwrap();
        let dll = b"dll-teste";
        std::fs::write(dir.join("pwsh.dll"), dll).unwrap();
        std::fs::write(dir.join("System.Management.Automation.dll"), dll).unwrap();
        let sha_dll = format!("{:x}", Sha256::digest(dll));

        let mut h_pwsh = Sha256::new();
        h_pwsh.update(pwsh_bytes);
        let sha_pwsh = format!("{:x}", h_pwsh.finalize());

        let mut h_gancho = Sha256::new();
        h_gancho.update(GANCHO_EMBUTIDO);
        let sha_gancho = format!("{:x}", h_gancho.finalize());

        let verificado = serde_json::json!({
            "versao": terminal::VERSAO,
            "pwsh": { "sha256": sha_pwsh, "size": pwsh_bytes.len() as u64 },
            "gancho": { "sha256": sha_gancho, "size": GANCHO_EMBUTIDO.len() as u64 },
            "arquivos": {
                "pwsh.exe": { "sha256": sha_pwsh, "size": pwsh_bytes.len() as u64 },
                "pwsh.dll": { "sha256": sha_dll, "size": dll.len() as u64 },
                "System.Management.Automation.dll": { "sha256": sha_dll, "size": dll.len() as u64 },
                "gancho.dll": { "sha256": sha_gancho, "size": GANCHO_EMBUTIDO.len() as u64 }
            }
        });
        std::fs::write(
            dir.join("verificado.json"),
            serde_json::to_string_pretty(&verificado).unwrap(),
        )
        .unwrap();
    }

    #[cfg(test)]
    pub(crate) fn preparar_claude_teste(pastas: &Pastas, versao: &str) {
        let dir = pastas.claude.join(versao);
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = b"claude-teste";
        std::fs::write(dir.join("claude.exe"), bytes).unwrap();
        let verificado = serde_json::json!({
            "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "size": bytes.len() as u64
        });
        std::fs::write(
            dir.join("verificado.json"),
            serde_json::to_string_pretty(&verificado).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn iniciar_se_pareado_ignora_pareamento_com_host_estranho_e_apaga_token() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_host_estranho_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let p = cofre::Pareamento {
            computador_id: "cmp_evil".into(),
            url: "https://evil.example.com".into(),
        };
        cofre::gravar_pareamento(&pastas.dados, &p).unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        motor.guardar_token_atual("tok_secreto").unwrap();
        motor.iniciar_se_pareado().await;

        let estado = motor.estado().await;
        assert!(!estado.pareado);
        assert_eq!(estado.computador_id, None);
        assert_eq!(motor.ler_token_atual(), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn parear_depois_de_desparear_recria_pastas_e_usa_dados() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_reparear_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("inicial".into()));
        motor
            .parear(
                "tok_1".into(),
                "cmp_1".into(),
                "http://127.0.0.1:1".into(),
            )
            .await
            .unwrap();

        assert!(pastas.dados.join("pareamento.json").is_file());
        assert!(!pastas.base.join("pareamento.json").exists());

        std::fs::write(pastas.processos.join("p1.txt"), b"x").unwrap();
        std::fs::write(pastas.trabalho.join("t1.txt"), b"y").unwrap();
        std::fs::write(pastas.plugins.join("pl1.txt"), b"z").unwrap();

        motor.desparear().await.unwrap();
        assert!(!pastas.processos.exists());
        assert!(!pastas.trabalho.exists());
        assert!(!pastas.plugins.exists());
        assert!(!pastas.dados.join("pareamento.json").exists());
        assert_eq!(motor.ler_token_atual(), None);
        assert!(!motor.estado().await.pareado);

        motor
            .parear(
                "tok_2".into(),
                "cmp_2".into(),
                "http://127.0.0.1:1".into(),
            )
            .await
            .unwrap();

        assert!(pastas_completas(&pastas));
        assert!(pastas.dados.join("pareamento.json").is_file());
        assert_eq!(motor.ler_token_atual().as_deref(), Some("tok_2"));
        assert!(motor.estado().await.pareado);
        assert_eq!(motor.estado().await.computador_id.as_deref(), Some("cmp_2"));

        motor.desparear().await.unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn desparear_apaga_token_mesmo_com_erro_ao_apagar_pasta() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = std::env::temp_dir().join(format!(
            "haxys_motor_desparear_erro_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        motor
            .parear(
                "tok_preso".into(),
                "cmp_preso".into(),
                "http://127.0.0.1:1".into(),
            )
            .await
            .unwrap();

        let arquivo_travado = pastas.trabalho.join("travado.bin");
        let guarda = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .share_mode(0)
            .open(&arquivo_travado)
            .unwrap();

        let res = motor.desparear().await;
        assert!(res.is_err(), "esperava erro ao apagar pasta com arquivo travado");
        assert_eq!(motor.ler_token_atual(), None);
        assert!(!pastas.dados.join("pareamento.json").exists());
        assert!(!motor.estado().await.pareado);

        drop(guarda);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn estado_so_pronto_com_terminal_e_isolamento_ok() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_pronto_terminal_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let iso_ok = isolamento::preparar_com_nomes(&["HaxysFlow.Teste.Motor"], &pastas)
            .expect("preparar_com_nomes deve funcionar");

        let motor = Motor::de_teste(pastas.clone(), Ok(iso_ok));
        preparar_claude_teste(&pastas, "2.1.332");

        motor
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                    baixando: false,
                    progresso: None,
                },
                Some(None),
            )
            .await;
        assert!(
            !motor.estado().await.claude.pronto,
            "sem terminal pronto, claude.pronto precisa continuar false"
        );

        preparar_terminal_teste(&pastas);
        motor.reavaliar_claude_pronto().await;
        assert!(
            motor.estado().await.claude.pronto,
            "com claude, terminal e isolamento ok, claude.pronto deve ser true"
        );

        let motor_sem_iso = Motor::de_teste(pastas.clone(), Err("sem isolamento".into()));
        motor_sem_iso
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                    baixando: false,
                    progresso: None,
                },
                Some(None),
            )
            .await;
        assert!(
            !motor_sem_iso.estado().await.claude.pronto,
            "com isolamento em erro, claude.pronto deve ser false"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn parar_laco_interno_aborta_tarefa_travada_apos_timeout() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_parar_timeout_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));

        let (parar, _parar_rx) = watch::channel(false);
        let tarefa = tokio::spawn(async {
            futures_util::future::pending::<()>().await;
        });
        *motor.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });

        let inicio = std::time::Instant::now();
        motor.parar_laco_interno().await;
        assert!(inicio.elapsed() >= Duration::from_secs(4));
        assert!(inicio.elapsed() < Duration::from_secs(8));
        assert!(motor.interno.laco.lock().await.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn desparear_com_abertura_presa_mata_os_outros() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let base = std::env::temp_dir().join(format!(
            "haxys_motor_desparear_presa_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ger = processos::GerenciadorDeProcessos::novo(
            pastas.clone(),
            motor.isolamento(),
            tx,
            "wss://flow2.haxys.com.br/motor/tunel".into(),
        );
        motor.registrar_gerenciador(&ger);

        let inicio = std::time::Instant::now();
        let chamadas = Arc::new(AtomicUsize::new(0));
        let tempos = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
        {
            let chamadas_c = Arc::clone(&chamadas);
            let tempos_c = Arc::clone(&tempos);
            *motor.interno.ao_matar_todos_teste.lock().unwrap() = Some(Arc::new(move || {
                chamadas_c.fetch_add(1, Ordering::SeqCst);
                tempos_c.lock().unwrap().push(inicio.elapsed());
            }));
        }

        struct GuardaTeste<'a>(&'a Motor);
        impl Drop for GuardaTeste<'_> {
            fn drop(&mut self) {
                self.0.limpar_gerenciador();
            }
        }

        let (parar, _parar_rx) = watch::channel(false);
        let motor_laco = motor.clone();
        let tarefa = tokio::spawn(async move {
            let _guarda = GuardaTeste(&motor_laco);
            futures_util::future::pending::<()>().await;
        });
        *motor.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });

        motor.desparear().await.unwrap();

        assert_eq!(
            chamadas.load(Ordering::SeqCst),
            2,
            "deve matar antes de parar o laço e novamente após abortar o laço preso"
        );
        let instantes = tempos.lock().unwrap().clone();
        assert!(
            instantes[0] < Duration::from_secs(1),
            "primeira chamada deve ocorrer antes do timeout do laço ({:?})",
            instantes[0]
        );
        assert!(
            instantes[1] >= Duration::from_secs(4),
            "segunda chamada deve ocorrer após aborto do laço preso ({:?})",
            instantes[1]
        );
        assert!(motor.obter_gerenciador().is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn erro_real_chega_ao_estado_e_nova_tentativa_recupera() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_erro_recupera_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::write(&base, b"arquivo-bloqueando-pasta-base").unwrap();

        let pastas = Pastas::de_base(base.clone());
        let nome_iso = format!("HaxysFlow.TRec.{}", std::process::id());
        let motor = Motor::de_teste_com_preparacao(pastas.clone(), Some(vec![nome_iso.clone()]));

        let estado_inicial = motor.estado().await;
        assert!(
            estado_inicial.erro.is_some(),
            "erro real de preparar_base deve chegar ao estado"
        );
        assert!(!motor.pronto_geral_ok());

        motor
            .atualizar_claude_e_erro(
                EstadoDoClaude {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                    baixando: false,
                    progresso: None,
                },
                Some(None),
            )
            .await;
        let estado_com_claude = motor.estado().await;
        assert!(
            !estado_com_claude.claude.pronto,
            "nunca deve anunciar pronto quando preparação falhou"
        );
        assert!(
            estado_com_claude.erro.is_some(),
            "erro de preparação não pode ser apagado"
        );

        let mut pronta_rx = motor.observar_preparacao_pronta();
        assert!(!*pronta_rx.borrow_and_update());

        std::fs::remove_file(&base).unwrap();
        motor
            .iniciar_retentativa_preparacao(Duration::from_millis(30))
            .await;

        tokio::time::timeout(Duration::from_secs(5), pronta_rx.wait_for(|&ok| ok))
            .await
            .expect("nova tentativa periódica deveria recuperar preparação")
            .unwrap();

        assert!(motor.isolamento_ok());
        assert!(motor.erro_preparacao().is_none());
        assert_eq!(motor.estado().await.erro, None);
        motor.encerrar().await;

        // Também recupera em `parear` após falha inicial.
        let base2 = std::env::temp_dir().join(format!(
            "haxys_motor_parear_recupera_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base2);
        std::fs::write(&base2, b"bloqueio").unwrap();
        let pastas2 = Pastas::de_base(base2.clone());
        let nome_iso2 = format!("HaxysFlow.TRecParear.{}", std::process::id());
        let motor2 = Motor::de_teste_com_preparacao(pastas2.clone(), Some(vec![nome_iso2]));
        assert!(motor2.estado().await.erro.is_some());
        assert!(motor2
            .parear("tok_1".into(), "cmp_1".into(), "http://127.0.0.1:1".into())
            .await
            .is_err());

        std::fs::remove_file(&base2).unwrap();
        motor2
            .parear("tok_1".into(), "cmp_1".into(), "http://127.0.0.1:1".into())
            .await
            .expect("parear deve tentar novamente e recuperar quando base for liberada");
        assert!(motor2.isolamento_ok());
        assert_eq!(motor2.estado().await.erro, None);

        motor2.desparear().await.unwrap();
        motor2.encerrar().await;
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[tokio::test]
    async fn encerrar_limpa_processos() {
        let base = std::env::temp_dir().join(format!(
            "haxys_motor_encerrar_limpa_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let pastas = Pastas::de_base(base.clone());
        pastas.criar_todas().unwrap();

        let p1_cfg = pastas.processos.join("p-1").join("config");
        let p2_perfil = pastas.processos.join("p-2").join("perfil");
        std::fs::create_dir_all(&p1_cfg).unwrap();
        std::fs::create_dir_all(&p2_perfil).unwrap();
        std::fs::write(p1_cfg.join("a.txt"), b"1").unwrap();
        std::fs::write(p2_perfil.join("b.txt"), b"2").unwrap();

        let motor = Motor::de_teste(pastas.clone(), Err("teste".into()));
        motor.definir_conectado(true).await;
        motor.definir_processos(2).await;

        let (parar, _rx) = watch::channel(false);
        let tarefa = tokio::spawn(async {
            futures_util::future::pending::<()>().await;
        });
        *motor.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });

        let inicio = std::time::Instant::now();
        motor.encerrar_com_prazo(Duration::from_millis(250)).await;
        assert!(
            inicio.elapsed() < Duration::from_secs(2),
            "encerrar_com_prazo deve respeitar o prazo estipulado"
        );

        let restantes = std::fs::read_dir(&pastas.processos)
            .unwrap()
            .collect::<Vec<_>>();
        assert!(
            restantes.is_empty(),
            "encerrar deve apagar processos/* (restaram: {})",
            restantes.len()
        );
        let st = motor.estado().await;
        assert!(!st.conectado);
        assert_eq!(st.processos, 0);
        assert!(!motor.isolamento_ok());

        let _ = std::fs::remove_dir_all(&base);
    }
}
