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

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Wry};
use tokio::sync::{watch, Mutex as AsyncMutex, RwLock};

use pastas::Pastas;

const TIMEOUT_PARADA_LACO: Duration = Duration::from_secs(5);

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

struct MotorInterno {
    #[cfg(not(test))]
    app: AppHandle<Wry>,
    #[cfg(test)]
    app: Option<AppHandle<Wry>>,
    pastas: Pastas,
    isolamento: std::sync::RwLock<Arc<Result<isolamento::Isolamento, String>>>,
    estado: RwLock<EstadoDoMotorNoApp>,
    claude_download: claude::CoordenadorDeDownload,
    laco: AsyncMutex<Option<ControleDoLaco>>,
    operacao_pareamento: AsyncMutex<()>,
    gerenciador_processos: std::sync::Mutex<Option<processos::GerenciadorDeProcessos>>,
    #[cfg(test)]
    em_teste: bool,
    #[cfg(test)]
    token_teste: std::sync::Mutex<Option<String>>,
}

/// Handle clonável do motor compartilhado entre o túnel, os comandos da ponte e os processos.
#[derive(Clone)]
pub struct Motor {
    interno: Arc<MotorInterno>,
}

impl Motor {
    /// Inicializa pastas, migra dados antigos, prepara o isolamento AppContainer e carrega o estado inicial de pareamento sem abrir o túnel ainda.
    pub fn iniciar(app: AppHandle<Wry>) -> Result<Self, String> {
        let pastas = Pastas::do_app(&app)?;
        pastas.preparar_base()?;
        pastas.migrar_antiga();
        pastas.criar_todas()?;

        let resultado_isolamento = isolamento::preparar(&pastas);
        registrar_log_isolamento(&resultado_isolamento);
        let isolamento = std::sync::RwLock::new(Arc::new(resultado_isolamento));

        let pareamento = cofre::ler_pareamento(&pastas.dados);
        if pareamento.is_none()
            && (cofre::ler_token().is_some() || cofre::existe_pareamento(&pastas.dados))
        {
            crate::log_warn!("motor: pareamento ausente ou inválido; removendo token salvo");
            let _ = cofre::apagar_token();
        }
        let tem_token = pareamento.is_some() && cofre::ler_token().is_some();
        let computador_id = if tem_token {
            pareamento.map(|p| p.computador_id)
        } else {
            None
        };

        let estado = EstadoDoMotorNoApp {
            pareado: tem_token,
            computador_id,
            conectado: false,
            nome_do_computador: nome_do_computador_atual(),
            versao_do_app: app.package_info().version.to_string(),
            claude: EstadoDoClaude::default(),
            processos: 0,
            erro: None,
        };

        Ok(Self {
            interno: Arc::new(MotorInterno {
                #[cfg(not(test))]
                app,
                #[cfg(test)]
                app: Some(app),
                pastas,
                isolamento,
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
                gerenciador_processos: std::sync::Mutex::new(None),
                #[cfg(test)]
                em_teste: false,
                #[cfg(test)]
                token_teste: std::sync::Mutex::new(None),
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn de_teste(
        pastas: Pastas,
        isolamento: Result<isolamento::Isolamento, String>,
    ) -> Self {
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
                isolamento: std::sync::RwLock::new(Arc::new(isolamento)),
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
                gerenciador_processos: std::sync::Mutex::new(None),
                em_teste: true,
                token_teste: std::sync::Mutex::new(None),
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

    pub(crate) fn pronto_geral_ok(&self) -> bool {
        terminal::pronto(&self.interno.pastas) && self.isolamento_ok()
    }

    pub async fn estado(&self) -> EstadoDoMotorNoApp {
        self.interno.estado.read().await.clone()
    }

    pub async fn definir_erro(&self, erro: impl Into<String>) {
        self.interno.estado.write().await.erro = Some(erro.into());
    }

    pub async fn limpar_erro(&self) {
        self.interno.estado.write().await.erro = None;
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
        let mut estado = self.interno.estado.write().await;
        estado.conectado = conectado;
        if let Some(novo_erro) = erro {
            estado.erro = novo_erro;
        }
    }

    /// Inicia o laço do túnel se houver pareamento válido e token salvos.
    pub async fn iniciar_se_pareado(&self) {
        let _guarda = self.interno.operacao_pareamento.lock().await;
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
                estado.erro = None;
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
        self.parar_laco_interno().await;

        if !pastas_completas(&self.interno.pastas) || !self.isolamento_ok() {
            self.interno.pastas.preparar_base()?;
            self.interno.pastas.migrar_antiga();
            self.interno.pastas.criar_todas()?;
            let resultado_isolamento = isolamento::preparar(&self.interno.pastas);
            registrar_log_isolamento(&resultado_isolamento);
            self.definir_isolamento(resultado_isolamento);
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
            estado.erro = None;
        }

        crate::log_info!("motor: computador {computador_id} pareado; iniciando túnel");
        self.iniciar_laco_interno().await;
        Ok(())
    }

    /// Para o laço, encerra os processos, remove token/pareamento/perfis AppContainer e apaga processos, trabalho e plugins.
    pub async fn desparear(&self) -> Result<(), String> {
        let _guarda = self.interno.operacao_pareamento.lock().await;
        self.parar_laco_interno().await;
        self.matar_processos_ativos().await;

        let resultado = self.limpar_dados_e_pastas().await;
        {
            let mut estado = self.interno.estado.write().await;
            estado.pareado = false;
            estado.computador_id = None;
            estado.conectado = false;
            estado.claude = EstadoDoClaude::default();
            estado.processos = 0;
            estado.erro = None;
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

    async fn iniciar_laco_interno(&self) {
        self.parar_laco_interno().await;
        let (parar, parar_rx) = watch::channel(false);
        let motor_clone = self.clone();
        let tarefa = tokio::spawn(async move {
            tunel::executar_laco(motor_clone, parar_rx).await;
        });
        *self.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });
    }

    async fn parar_laco_interno(&self) {
        let controle = { self.interno.laco.lock().await.take() };
        if let Some(mut controle) = controle {
            let _ = controle.parar.send(true);
            match tokio::time::timeout(TIMEOUT_PARADA_LACO, &mut controle.tarefa).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    crate::log_warn!("motor: falha ao aguardar encerramento do túnel: {e}");
                }
                Err(_) => {
                    crate::log_warn!(
                        "motor: prazo de {} s esgotado ao parar túnel; abortando tarefa",
                        TIMEOUT_PARADA_LACO.as_secs()
                    );
                    controle.tarefa.abort();
                    let _ = controle.tarefa.await;
                }
            }
        }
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
        let mut estado = self.interno.estado.write().await;
        estado.claude = claude;
        if let Some(novo_erro) = erro {
            estado.erro = novo_erro;
        }
    }

    pub(crate) async fn reavaliar_claude_pronto(&self) {
        let pronto_geral = self.pronto_geral_ok();
        let mut estado = self.interno.estado.write().await;
        let claude_ok = estado
            .claude
            .versao
            .as_deref()
            .is_some_and(|v| claude::pronto(&self.interno.pastas, v));
        estado.claude.pronto = claude_ok && pronto_geral;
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

        let mut h_pwsh = Sha256::new();
        h_pwsh.update(pwsh_bytes);
        let sha_pwsh = format!("{:x}", h_pwsh.finalize());

        let mut h_gancho = Sha256::new();
        h_gancho.update(GANCHO_EMBUTIDO);
        let sha_gancho = format!("{:x}", h_gancho.finalize());

        let verificado = serde_json::json!({
            "versao": terminal::VERSAO,
            "pwsh": { "sha256": sha_pwsh, "size": pwsh_bytes.len() as u64 },
            "gancho": { "sha256": sha_gancho, "size": GANCHO_EMBUTIDO.len() as u64 }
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
}
