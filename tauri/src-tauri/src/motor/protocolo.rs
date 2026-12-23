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
/// Tamanho máximo (bytes antes do base64) de cada pedaço no túnel.
pub const PEDACO_DO_TUNEL_BYTES: usize = 512 * 1024;
/// Capacidade anunciada no `ola` para transferência e inventário do `cwd`.
pub const CAPACIDADE_CWD: &str = "cwd-v1";
/// Tamanho máximo de arquivo aceito em operações do `cwd` (32 MiB).
pub const LIMITE_ARQUIVO_CWD_BYTES: u64 = 32 * 1024 * 1024;
/// Máximo de itens retornados em `lista-cwd`.
pub const LIMITE_ITENS_CWD: usize = 2000;
/// Prazo de inatividade para expirar montagens parciais de `arquivo-do-cwd` (30 s).
pub const PRAZO_CWD_MS: u64 = 30_000;

/// Sinal aceito pela mensagem `matar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SinalDeMorte {
    #[serde(rename = "SIGTERM")]
    Sigterm,
    #[serde(rename = "SIGKILL")]
    Sigkill,
}

/// Modo de gravação aceito pela mensagem `arquivo-do-cwd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModoArquivoDoCwd {
    #[serde(rename = "anexo")]
    Anexo,
    #[serde(rename = "se-ausente")]
    SeAusente,
    #[serde(rename = "atualizar")]
    Atualizar,
}

/// Entrada inventariada do `cwd` retornada em `lista-cwd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemDoCwd {
    pub caminho: String,
    pub bytes: u64,
    pub mtime_ms: u64,
    pub sha256: String,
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
    #[serde(rename = "arquivo-do-cwd")]
    ArquivoDoCwd {
        processo_id: String,
        pedido_id: String,
        caminho: String,
        modo: ModoArquivoDoCwd,
        bytes: u64,
        sha256: String,
        #[serde(
            rename = "sha256Anterior",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        sha256_anterior: Option<String>,
        parte: u32,
        partes: u32,
        base64: String,
    },
    #[serde(rename = "listar-cwd")]
    ListarCwd {
        processo_id: String,
        pedido_id: String,
    },
    #[serde(rename = "ler-cwd")]
    LerCwd {
        processo_id: String,
        pedido_id: String,
        caminho: String,
        bytes: u64,
        sha256: String,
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capacidades: Vec<String>,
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
    #[serde(rename = "arquivo-do-cwd-ack")]
    ArquivoDoCwdAck {
        processo_id: String,
        pedido_id: String,
        gravado: bool,
    },
    #[serde(rename = "lista-cwd")]
    ListaCwd {
        processo_id: String,
        pedido_id: String,
        itens: Vec<ItemDoCwd>,
    },
    #[serde(rename = "pedaco-do-cwd")]
    PedacoDoCwd {
        processo_id: String,
        pedido_id: String,
        parte: u32,
        partes: u32,
        base64: String,
    },
    #[serde(rename = "erro-cwd")]
    ErroCwd {
        processo_id: String,
        pedido_id: String,
        erro: String,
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
                capacidades: vec![],
            },
        );

        roundtrip_do(
            r#"{"tipo":"ola","versaoDoApp":"0.2.5","nomeDoComputador":"PC-ESCRITORIO","claude":{"versao":"2.1.332","pronto":true},"maxProcessos":3,"plugins":["h1"],"capacidades":["cwd-v1"]}"#,
            &MensagemDoComputador::Ola {
                versao_do_app: "0.2.5".into(),
                nome_do_computador: "PC-ESCRITORIO".into(),
                claude: EstadoDoClaudeNoOla {
                    versao: Some("2.1.332".into()),
                    pronto: true,
                },
                max_processos: 3,
                plugins: vec!["h1".into()],
                capacidades: vec![CAPACIDADE_CWD.into()],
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

    #[test]
    fn para_computador_cwd() {
        roundtrip_para(
            r#"{"tipo":"arquivo-do-cwd","processoId":"proc_1","pedidoId":"ped_1","caminho":"anexos/foto.png","modo":"anexo","bytes":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","parte":0,"partes":1,"base64":"YWJj"}"#,
            &MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_1".into(),
                caminho: "anexos/foto.png".into(),
                modo: ModoArquivoDoCwd::Anexo,
                bytes: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
                sha256_anterior: None,
                parte: 0,
                partes: 1,
                base64: "YWJj".into(),
            },
        );
        roundtrip_para(
            r#"{"tipo":"arquivo-do-cwd","processoId":"proc_1","pedidoId":"ped_2","caminho":"src/a.txt","modo":"se-ausente","bytes":0,"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","parte":0,"partes":1,"base64":""}"#,
            &MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_2".into(),
                caminho: "src/a.txt".into(),
                modo: ModoArquivoDoCwd::SeAusente,
                bytes: 0,
                sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
                sha256_anterior: None,
                parte: 0,
                partes: 1,
                base64: "".into(),
            },
        );
        roundtrip_para(
            r#"{"tipo":"arquivo-do-cwd","processoId":"proc_1","pedidoId":"ped_atualizar","caminho":"src/a.txt","modo":"atualizar","bytes":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","sha256Anterior":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","parte":0,"partes":1,"base64":"YWJj"}"#,
            &MensagemParaOComputador::ArquivoDoCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_atualizar".into(),
                caminho: "src/a.txt".into(),
                modo: ModoArquivoDoCwd::Atualizar,
                bytes: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
                sha256_anterior: Some(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
                ),
                parte: 0,
                partes: 1,
                base64: "YWJj".into(),
            },
        );
        roundtrip_para(
            r#"{"tipo":"listar-cwd","processoId":"proc_1","pedidoId":"ped_3"}"#,
            &MensagemParaOComputador::ListarCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_3".into(),
            },
        );
        roundtrip_para(
            r#"{"tipo":"ler-cwd","processoId":"proc_1","pedidoId":"ped_4","caminho":"src/a.txt","bytes":12,"sha256":"abc"}"#,
            &MensagemParaOComputador::LerCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_4".into(),
                caminho: "src/a.txt".into(),
                bytes: 12,
                sha256: "abc".into(),
            },
        );
    }

    #[test]
    fn do_computador_cwd() {
        roundtrip_do(
            r#"{"tipo":"arquivo-do-cwd-ack","processoId":"proc_1","pedidoId":"ped_1","gravado":true}"#,
            &MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "proc_1".into(),
                pedido_id: "ped_1".into(),
                gravado: true,
            },
        );
        roundtrip_do(
            r#"{"tipo":"arquivo-do-cwd-ack","processoId":"proc_1","pedidoId":"ped_2","gravado":false}"#,
            &MensagemDoComputador::ArquivoDoCwdAck {
                processo_id: "proc_1".into(),
                pedido_id: "ped_2".into(),
                gravado: false,
            },
        );
        roundtrip_do(
            r#"{"tipo":"lista-cwd","processoId":"proc_1","pedidoId":"ped_3","itens":[{"caminho":"src/a.txt","bytes":12,"mtimeMs":1700000000123,"sha256":"abc"}]}"#,
            &MensagemDoComputador::ListaCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_3".into(),
                itens: vec![ItemDoCwd {
                    caminho: "src/a.txt".into(),
                    bytes: 12,
                    mtime_ms: 1_700_000_000_123,
                    sha256: "abc".into(),
                }],
            },
        );
        roundtrip_do(
            r#"{"tipo":"pedaco-do-cwd","processoId":"proc_1","pedidoId":"ped_4","parte":0,"partes":2,"base64":"YWJj"}"#,
            &MensagemDoComputador::PedacoDoCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_4".into(),
                parte: 0,
                partes: 2,
                base64: "YWJj".into(),
            },
        );
        roundtrip_do(
            r#"{"tipo":"erro-cwd","processoId":"proc_1","pedidoId":"ped_5","erro":"hash divergente"}"#,
            &MensagemDoComputador::ErroCwd {
                processo_id: "proc_1".into(),
                pedido_id: "ped_5".into(),
                erro: "hash divergente".into(),
            },
        );
    }
}
