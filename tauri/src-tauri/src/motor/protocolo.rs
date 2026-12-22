//! Contrato JSON do túnel entre o app de Windows e o servidor do Flow.
//!
//! Espelha exatamente a seção "AGENTES NO COMPUTADOR" de
//! `src/lib/conversa-claude/protocolo.ts` no repositório do Flow.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Caminho WebSocket no servidor do Flow.
pub const CAMINHO_DO_TUNEL: &str = "/motor/tunel";
/// Versão atual do protocolo do túnel, conferida no `bemvindo`.
pub const PROTOCOLO_DO_TUNEL: u32 = 1;
/// Intervalo entre envios de `batida` para manter a presença viva.
pub const BATIDA_DO_TUNEL_MS: u64 = 15_000;

/// Sinal aceito pela mensagem `matar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SinalDeMorte {
    #[serde(rename = "SIGTERM")]
    Sigterm,
    #[serde(rename = "SIGKILL")]
    Sigkill,
}

/// Mensagens recebidas do servidor/runner pelo túnel (`MensagemParaOComputador` no TS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tipo", rename_all_fields = "camelCase")]
pub enum MensagemParaOComputador {
    #[serde(rename = "bemvindo")]
    Bemvindo {
        computador_id: String,
        protocolo: u32,
        versao_do_claude: Option<String>,
    },
    #[serde(rename = "arquivo")]
    Arquivo {
        processo_id: String,
        caminho: String,
        parte: u32,
        partes: u32,
        base64: String,
    },
    #[serde(rename = "plugin")]
    Plugin {
        hash: String,
        caminho: String,
        parte: u32,
        partes: u32,
        base64: String,
    },
    #[serde(rename = "plugin-pronto")]
    PluginPronto { hash: String },
    #[serde(rename = "abrir")]
    Abrir {
        processo_id: String,
        versao_do_claude: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: String,
    },
    #[serde(rename = "stdin")]
    Stdin { processo_id: String, dados: String },
    #[serde(rename = "fim-do-stdin")]
    FimDoStdin { processo_id: String },
    #[serde(rename = "matar")]
    Matar {
        processo_id: String,
        sinal: SinalDeMorte,
    },
}

/// Motivo pelo qual o app recusou ou falhou ao abrir um processo (`MotivoDaFalhaNoComputador` no TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MotivoDaFalhaNoComputador {
    #[serde(rename = "claude-ausente")]
    ClaudeAusente,
    #[serde(rename = "ocupado")]
    Ocupado,
    #[serde(rename = "politica")]
    Politica,
    #[serde(rename = "erro")]
    Erro,
}

/// Subestrutura `claude` dentro da mensagem `ola`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EstadoDoClaudeNoOla {
    pub versao: Option<String>,
    pub pronto: bool,
}

/// Mensagens enviadas pelo app ao servidor/runner pelo túnel (`MensagemDoComputador` no TS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tipo", rename_all_fields = "camelCase")]
pub enum MensagemDoComputador {
    #[serde(rename = "ola")]
    Ola {
        versao_do_app: String,
        nome_do_computador: String,
        claude: EstadoDoClaudeNoOla,
        max_processos: u32,
        plugins: Vec<String>,
    },
    #[serde(rename = "batida")]
    Batida,
    #[serde(rename = "aberto")]
    Aberto {
        processo_id: String,
        pid: u32,
        config_dir: String,
    },
    #[serde(rename = "stdout")]
    Stdout { processo_id: String, linha: String },
    #[serde(rename = "stderr")]
    Stderr { processo_id: String, linha: String },
    #[serde(rename = "saiu")]
    Saiu {
        processo_id: String,
        codigo: Option<i32>,
        sinal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        motivo: Option<String>,
    },
    #[serde(rename = "falha")]
    Falha {
        processo_id: String,
        motivo: MotivoDaFalhaNoComputador,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detalhe: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_para(literal: &str, esperado: &MensagemParaOComputador) {
        let decodificada: MensagemParaOComputador =
            serde_json::from_str(literal).expect("falha ao desserializar MensagemParaOComputador");
        assert_eq!(&decodificada, esperado);

        let reserializada = serde_json::to_value(&decodificada).expect("falha ao serializar");
        let esperado_json: serde_json::Value =
            serde_json::from_str(literal).expect("JSON literal inválido");
        assert_eq!(reserializada, esperado_json);
    }

    fn roundtrip_do(literal: &str, esperado: &MensagemDoComputador) {
        let reserializada = serde_json::to_value(esperado).expect("falha ao serializar");
        let esperado_json: serde_json::Value =
            serde_json::from_str(literal).expect("JSON literal inválido");
        assert_eq!(reserializada, esperado_json);

        let decodificada: MensagemDoComputador =
            serde_json::from_str(literal).expect("falha ao desserializar MensagemDoComputador");
        assert_eq!(&decodificada, esperado);
    }

    #[test]
    fn para_computador_bemvindo() {
        roundtrip_para(
            r#"{"tipo":"bemvindo","computadorId":"cmp_1","protocolo":1,"versaoDoClaude":"2.1.332"}"#,
            &MensagemParaOComputador::Bemvindo {
                computador_id: "cmp_1".into(),
                protocolo: 1,
                versao_do_claude: Some("2.1.332".into()),
            },
        );
        roundtrip_para(
            r#"{"tipo":"bemvindo","computadorId":"cmp_2","protocolo":1,"versaoDoClaude":null}"#,
            &MensagemParaOComputador::Bemvindo {
                computador_id: "cmp_2".into(),
                protocolo: 1,
                versao_do_claude: None,
            },
        );
    }

    #[test]
    fn para_computador_arquivo() {
        roundtrip_para(
            r#"{"tipo":"arquivo","processoId":"proc_1","caminho":"projects/chave/sess.jsonl","parte":0,"partes":2,"base64":"YWJj"}"#,
            &MensagemParaOComputador::Arquivo {
                processo_id: "proc_1".into(),
                caminho: "projects/chave/sess.jsonl".into(),
                parte: 0,
                partes: 2,
                base64: "YWJj".into(),
            },
        );
    }

    #[test]
    fn para_computador_plugin() {
        roundtrip_para(
            r#"{"tipo":"plugin","hash":"abc123","caminho":"manifest.json","parte":1,"partes":3,"base64":"e30="}"#,
            &MensagemParaOComputador::Plugin {
                hash: "abc123".into(),
                caminho: "manifest.json".into(),
                parte: 1,
                partes: 3,
                base64: "e30=".into(),
            },
        );
    }

    #[test]
    fn para_computador_plugin_pronto() {
        roundtrip_para(
            r#"{"tipo":"plugin-pronto","hash":"abc123"}"#,
            &MensagemParaOComputador::PluginPronto {
                hash: "abc123".into(),
            },
        );
    }

    #[test]
    fn para_computador_abrir() {
        let mut env = BTreeMap::new();
        env.insert("CLAUDE_CONFIG_DIR".into(), "{{CONFIG}}".into());
        roundtrip_para(
            r#"{"tipo":"abrir","processoId":"proc_1","versaoDoClaude":"2.1.332","args":["--plugin-dir","{{PLUGIN:abc}}"],"env":{"CLAUDE_CONFIG_DIR":"{{CONFIG}}"},"cwd":"ag1/cli1"}"#,
            &MensagemParaOComputador::Abrir {
                processo_id: "proc_1".into(),
                versao_do_claude: "2.1.332".into(),
                args: vec!["--plugin-dir".into(), "{{PLUGIN:abc}}".into()],
                env,
                cwd: "ag1/cli1".into(),
            },
        );
    }

    #[test]
    fn para_computador_stdin() {
        roundtrip_para(
            r#"{"tipo":"stdin","processoId":"proc_1","dados":"{\"type\":\"user\"}\n"}"#,
            &MensagemParaOComputador::Stdin {
                processo_id: "proc_1".into(),
                dados: "{\"type\":\"user\"}\n".into(),
            },
        );
    }

    #[test]
    fn para_computador_fim_do_stdin() {
        roundtrip_para(
            r#"{"tipo":"fim-do-stdin","processoId":"proc_1"}"#,
            &MensagemParaOComputador::FimDoStdin {
                processo_id: "proc_1".into(),
            },
        );
    }

    #[test]
    fn para_computador_matar() {
        roundtrip_para(
            r#"{"tipo":"matar","processoId":"proc_1","sinal":"SIGTERM"}"#,
            &MensagemParaOComputador::Matar {
                processo_id: "proc_1".into(),
                sinal: SinalDeMorte::Sigterm,
            },
        );
        roundtrip_para(
            r#"{"tipo":"matar","processoId":"proc_1","sinal":"SIGKILL"}"#,
            &MensagemParaOComputador::Matar {
                processo_id: "proc_1".into(),
                sinal: SinalDeMorte::Sigkill,
            },
        );
    }

    #[test]
    fn do_computador_ola() {
        roundtrip_do(
            r#"{"tipo":"ola","versaoDoApp":"0.2.5","nomeDoComputador":"PC-ESCRITORIO","claude":{"versao":"2.1.332","pronto":true},"maxProcessos":3,"plugins":["h1","h2"]}"#,
            &MensagemDoComputador::Ola {
                versao_do_app: "0.2.5".into(),
                nome_do_computador: "PC-ESCRITORIO".into(),
                claude: EstadoDoClaudeNoOla {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                },
                max_processos: 3,
                plugins: vec!["h1".into(), "h2".into()],
            },
        );
    }

    #[test]
    fn do_computador_batida() {
        roundtrip_do(r#"{"tipo":"batida"}"#, &MensagemDoComputador::Batida);
    }

    #[test]
    fn do_computador_aberto() {
        roundtrip_do(
            r#"{"tipo":"aberto","processoId":"proc_1","pid":4242,"configDir":"C:\\motor\\sessoes\\proc_1"}"#,
            &MensagemDoComputador::Aberto {
                processo_id: "proc_1".into(),
                pid: 4242,
                config_dir: r"C:\motor\sessoes\proc_1".into(),
            },
        );
    }

    #[test]
    fn do_computador_stdout() {
        roundtrip_do(
            r#"{"tipo":"stdout","processoId":"proc_1","linha":"{\"type\":\"system\"}"}"#,
            &MensagemDoComputador::Stdout {
                processo_id: "proc_1".into(),
                linha: r#"{"type":"system"}"#.into(),
            },
        );
    }

    #[test]
    fn do_computador_stderr() {
        roundtrip_do(
            r#"{"tipo":"stderr","processoId":"proc_1","linha":"erro leve"}"#,
            &MensagemDoComputador::Stderr {
                processo_id: "proc_1".into(),
                linha: "erro leve".into(),
            },
        );
    }

    #[test]
    fn do_computador_saiu() {
        roundtrip_do(
            r#"{"tipo":"saiu","processoId":"proc_1","codigo":0,"sinal":null}"#,
            &MensagemDoComputador::Saiu {
                processo_id: "proc_1".into(),
                codigo: Some(0),
                sinal: None,
                motivo: None,
            },
        );
        roundtrip_do(
            r#"{"tipo":"saiu","processoId":"proc_1","codigo":null,"sinal":"SIGTERM","motivo":"tunel-caiu"}"#,
            &MensagemDoComputador::Saiu {
                processo_id: "proc_1".into(),
                codigo: None,
                sinal: Some("SIGTERM".into()),
                motivo: Some("tunel-caiu".into()),
            },
        );
    }

    #[test]
    fn do_computador_falha() {
        roundtrip_do(
            r#"{"tipo":"falha","processoId":"proc_1","motivo":"claude-ausente"}"#,
            &MensagemDoComputador::Falha {
                processo_id: "proc_1".into(),
                motivo: MotivoDaFalhaNoComputador::ClaudeAusente,
                detalhe: None,
            },
        );
        roundtrip_do(
            r#"{"tipo":"falha","processoId":"proc_1","motivo":"ocupado"}"#,
            &MensagemDoComputador::Falha {
                processo_id: "proc_1".into(),
                motivo: MotivoDaFalhaNoComputador::Ocupado,
                detalhe: None,
            },
        );
        roundtrip_do(
            r#"{"tipo":"falha","processoId":"proc_1","motivo":"politica","detalhe":"arg proibido"}"#,
            &MensagemDoComputador::Falha {
                processo_id: "proc_1".into(),
                motivo: MotivoDaFalhaNoComputador::Politica,
                detalhe: Some("arg proibido".into()),
            },
        );
        roundtrip_do(
            r#"{"tipo":"falha","processoId":"proc_1","motivo":"erro","detalhe":"spawn falhou"}"#,
            &MensagemDoComputador::Falha {
                processo_id: "proc_1".into(),
                motivo: MotivoDaFalhaNoComputador::Erro,
                detalhe: Some("spawn falhou".into()),
            },
        );
    }
}
