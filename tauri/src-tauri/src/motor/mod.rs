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
pub mod tunel;

use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, Wry};
use tokio::sync::{watch, Mutex as AsyncMutex, RwLock};

use pastas::Pastas;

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
    tarefa: tauri::async_runtime::JoinHandle<()>,
}

struct MotorInterno {
    app: AppHandle<Wry>,
    pastas: Pastas,
    isolamento: Arc<Result<isolamento::Isolamento, String>>,
    estado: RwLock<EstadoDoMotorNoApp>,
    claude_download: claude::CoordenadorDeDownload,
    laco: AsyncMutex<Option<ControleDoLaco>>,
    operacao_pareamento: AsyncMutex<()>,
}

/// Handle clonável do motor compartilhado entre o túnel, os comandos da ponte e os processos.
#[derive(Clone)]
pub struct Motor {
    interno: Arc<MotorInterno>,
}

impl Motor {
    /// Inicializa pastas, prepara o perfil AppContainer e carrega o estado inicial de pareamento sem abrir o túnel ainda.
    pub fn iniciar(app: AppHandle<Wry>) -> Result<Self, String> {
        let pastas = Pastas::do_app(&app)?;
        pastas.criar_todas()?;

        let resultado_isolamento = isolamento::preparar(&pastas);
        match &resultado_isolamento {
            Ok(iso) => {
                crate::log_info!(
                    "motor: isolamento AppContainer preparado (SID {})",
                    iso.sid_texto()
                );
            }
            Err(e) => {
                crate::log_warn!("motor: falha ao preparar isolamento AppContainer: {e}");
            }
        }
        let isolamento = Arc::new(resultado_isolamento);

        let pareamento = cofre::ler_pareamento(&pastas.base);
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
                app,
                pastas,
                isolamento,
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
                laco: AsyncMutex::new(None),
                operacao_pareamento: AsyncMutex::new(()),
            }),
        })
    }

    pub fn app(&self) -> &AppHandle<Wry> {
        &self.interno.app
    }

    pub fn pastas(&self) -> &Pastas {
        &self.interno.pastas
    }

    pub fn isolamento(&self) -> &Arc<Result<isolamento::Isolamento, String>> {
        &self.interno.isolamento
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

    pub async fn definir_claude(&self, claude: EstadoDoClaude) {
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

    /// Inicia o laço do túnel se houver pareamento e token salvos.
    pub async fn iniciar_se_pareado(&self) {
        let _guarda = self.interno.operacao_pareamento.lock().await;
        let pareamento = cofre::ler_pareamento(&self.interno.pastas.base);
        let tem_token = cofre::ler_token().is_some();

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

    /// Salva token no cofre e dados em `pareamento.json`, e (re)inicia o laço do túnel.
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
        let _ = tunel::url_do_tunel(&url)?;

        let _guarda = self.interno.operacao_pareamento.lock().await;
        self.parar_laco_interno().await;

        cofre::guardar_token(&token)?;
        let pareamento = cofre::Pareamento {
            computador_id: computador_id.clone(),
            url,
        };
        cofre::gravar_pareamento(&self.interno.pastas.base, &pareamento)?;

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

    /// Para o laço, encerra os processos, remove token/pareamento e apaga sessões, trabalho e plugins.
    pub async fn desparear(&self) -> Result<(), String> {
        let _guarda = self.interno.operacao_pareamento.lock().await;
        self.parar_laco_interno().await;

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
        let tarefa = tauri::async_runtime::spawn(async move {
            tunel::executar_laco(motor_clone, parar_rx).await;
        });
        *self.interno.laco.lock().await = Some(ControleDoLaco { parar, tarefa });
    }

    async fn parar_laco_interno(&self) {
        let controle = { self.interno.laco.lock().await.take() };
        if let Some(controle) = controle {
            let _ = controle.parar.send(true);
            if let Err(e) = controle.tarefa.await {
                crate::log_warn!("motor: falha ao aguardar encerramento do túnel: {e}");
            }
        }
    }

    async fn limpar_dados_e_pastas(&self) -> Result<(), String> {
        cofre::apagar_token()?;
        cofre::apagar_pareamento(&self.interno.pastas.base)?;

        for pasta in [
            &self.interno.pastas.sessoes,
            &self.interno.pastas.trabalho,
            &self.interno.pastas.plugins,
        ] {
            match tokio::fs::remove_dir_all(pasta).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "falha ao apagar pasta '{}': {e}",
                        pasta.display()
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn claude_coordenador(&self) -> &claude::CoordenadorDeDownload {
        &self.interno.claude_download
    }

    pub(crate) async fn atualizar_claude_e_erro(
        &self,
        claude: EstadoDoClaude,
        erro: Option<Option<String>>,
    ) {
        let mut estado = self.interno.estado.write().await;
        estado.claude = claude;
        if let Some(novo_erro) = erro {
            estado.erro = novo_erro;
        }
    }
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
}
