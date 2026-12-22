//! Motor local do Claude no computador (túnel, processos, binário e cofre).
//!
//! Mantém o estado compartilhado exposto à tela do Flow (`EstadoDoMotorNoApp`) e a árvore
//! isolada de pastas sob `<app_local_data_dir>/motor`.

pub mod claude;
pub mod cofre;
pub mod pastas;
pub mod politica;
pub mod processos;
pub mod protocolo;

use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, Wry};
use tokio::sync::RwLock;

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

struct MotorInterno {
    app: AppHandle<Wry>,
    pastas: Pastas,
    estado: RwLock<EstadoDoMotorNoApp>,
    claude_download: claude::CoordenadorDeDownload,
}

/// Handle clonável do motor compartilhado entre o túnel, os comandos da ponte e os processos.
#[derive(Clone)]
pub struct Motor {
    interno: Arc<MotorInterno>,
}

impl Motor {
    /// Inicializa pastas e carrega o estado inicial de pareamento sem abrir o túnel ainda.
    pub fn iniciar(app: AppHandle<Wry>) -> Result<Self, String> {
        let pastas = Pastas::do_app(&app)?;
        pastas.criar_todas()?;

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
                estado: RwLock::new(estado),
                claude_download: claude::CoordenadorDeDownload::default(),
            }),
        })
    }

    pub fn app(&self) -> &AppHandle<Wry> {
        &self.interno.app
    }

    pub fn pastas(&self) -> &Pastas {
        &self.interno.pastas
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
