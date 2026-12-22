//! Download e verificação criptográfica/Authenticode do binário oficial do Claude.
//!
//! Mantém sob `<motor>/claude/<versao>/` o `claude.exe` na mesma versão do runner na nuvem e
//! registra `verificado.json` para não recalcular o SHA-256 a cada arranque.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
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

const INTERVALO_NOVA_TENTATIVA: Duration = Duration::from_secs(5 * 60);
const TIMEOUT_MANIFESTO: Duration = Duration::from_secs(30);
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_PEDACO: Duration = Duration::from_secs(60);
const TIMEOUT_AUTHENTICODE: Duration = Duration::from_secs(30);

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

#[derive(Default)]
struct EstadoTentativas {
    versao_alvo: Option<String>,
    ultima_falha: Option<(String, Instant)>,
    agendada: Option<String>,
}

/// Serializa downloads e evita laço apertado de tentativas em falhas.
pub(crate) struct CoordenadorDeDownload {
    trava: AsyncMutex<()>,
    tentativas: Mutex<EstadoTentativas>,
}

impl Default for CoordenadorDeDownload {
    fn default() -> Self {
        Self {
            trava: AsyncMutex::new(()),
            tentativas: Mutex::new(EstadoTentativas::default()),
        }
    }
}

enum DecisaoExclusiva {
    JaPronto,
    EmEspera,
    Executado,
}

impl CoordenadorDeDownload {
    fn registrar_alvo(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            g.versao_alvo = Some(versao.to_string());
        }
    }

    fn em_espera_de_falha(&self, versao: &str) -> bool {
        let Ok(g) = self.tentativas.lock() else {
            return false;
        };
        match &g.ultima_falha {
            Some((v, instante)) if v == versao => instante.elapsed() < INTERVALO_NOVA_TENTATIVA,
            _ => false,
        }
    }

    fn registrar_falha_e_agendar(&self, versao: &str) -> bool {
        let Ok(mut g) = self.tentativas.lock() else {
            return false;
        };
        g.ultima_falha = Some((versao.to_string(), Instant::now()));
        if g.agendada.as_deref() == Some(versao) {
            return false;
        }
        g.agendada = Some(versao.to_string());
        true
    }

    fn limpar_falha(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            if g.ultima_falha.as_ref().is_some_and(|(v, _)| v == versao) {
                g.ultima_falha = None;
            }
        }
    }

    fn limpar_agendamento_se(&self, versao: &str) {
        if let Ok(mut g) = self.tentativas.lock() {
            if g.agendada.as_deref() == Some(versao) {
                g.agendada = None;
            }
        }
    }

    fn eh_versao_alvo(&self, versao: &str) -> bool {
        self.tentativas
            .lock()
            .map(|g| g.versao_alvo.as_deref() == Some(versao))
            .unwrap_or(false)
    }

    /// Executa `acao` sob trava exclusiva, pulando se já pronto ou em espera de falha.
    async fn executar_exclusivo<F, Fut>(
        &self,
        versao: &str,
        ja_pronto: impl Fn() -> bool,
        acao: F,
    ) -> DecisaoExclusiva
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        self.registrar_alvo(versao);
        let _guarda = self.trava.lock().await;
        if ja_pronto() {
            self.limpar_falha(versao);
            return DecisaoExclusiva::JaPronto;
        }
        if self.em_espera_de_falha(versao) {
            return DecisaoExclusiva::EmEspera;
        }
        acao().await;
        DecisaoExclusiva::Executado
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

/// Garante que a versão pedida do Claude está baixada, conferida e pronta para uso.
pub fn garantir_versao<'a>(
    motor: &'a Motor,
    versao: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
    let versao_limpa = versao.trim();
    if let Err(motivo) = pasta_da_versao(motor.pastas(), versao_limpa) {
        crate::log_warn!("motor/claude: {motivo}");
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

    let coord = motor.claude_coordenador();
    let decisao = coord
        .executar_exclusivo(
            versao_limpa,
            || pronto(motor.pastas(), versao_limpa),
            || async {
                motor
                    .atualizar_claude_e_erro(
                        EstadoDoClaude {
                            versao: Some(versao_limpa.to_string()),
                            pronto: false,
                            baixando: true,
                            progresso: Some(0.0),
                        },
                        Some(None),
                    )
                    .await;

                match baixar_e_verificar(motor, versao_limpa).await {
                    Ok(()) => {
                        coord.limpar_falha(versao_limpa);
                        motor
                            .atualizar_claude_e_erro(
                                EstadoDoClaude {
                                    versao: Some(versao_limpa.to_string()),
                                    pronto: true,
                                    baixando: false,
                                    progresso: None,
                                },
                                Some(None),
                            )
                            .await;
                        limpar_versoes_antigas(motor.pastas(), versao_limpa);
                        crate::log_info!("motor/claude: versão {versao_limpa} pronta");
                    }
                    Err(motivo) => {
                        if let Ok(dir) = pasta_da_versao(motor.pastas(), versao_limpa) {
                            let _ = tokio::fs::remove_file(dir.join(NOME_PARCIAL)).await;
                        }
                        crate::log_warn!(
                            "motor/claude: falha na versão {versao_limpa}: {motivo}"
                        );
                        motor
                            .atualizar_claude_e_erro(
                                EstadoDoClaude {
                                    versao: Some(versao_limpa.to_string()),
                                    pronto: false,
                                    baixando: false,
                                    progresso: None,
                                },
                                Some(Some(motivo)),
                            )
                            .await;

                        if coord.registrar_falha_e_agendar(versao_limpa) {
                            let motor_clone = motor.clone();
                            let versao_clone = versao_limpa.to_string();
                            tokio::spawn(async move {
                                tokio::time::sleep(INTERVALO_NOVA_TENTATIVA).await;
                                let c = motor_clone.claude_coordenador();
                                c.limpar_agendamento_se(&versao_clone);
                                c.limpar_falha(&versao_clone);
                                if c.eh_versao_alvo(&versao_clone)
                                    && !pronto(motor_clone.pastas(), &versao_clone)
                                {
                                    garantir_versao(&motor_clone, &versao_clone).await;
                                }
                            });
                        }
                    }
                }
            },
        )
        .await;

    if matches!(decisao, DecisaoExclusiva::JaPronto) {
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
    })
}

async fn baixar_e_verificar(motor: &Motor, versao: &str) -> Result<(), String> {
    let dir = pasta_da_versao(motor.pastas(), versao)?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("falha ao criar pasta da versão {versao}: {e}"))?;

    let parcial = dir.join(NOME_PARCIAL);
    let _ = tokio::fs::remove_file(&parcial).await;

    let resultado = async {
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
            .map_err(|e| format!("falha ao baixar manifesto do Claude: {e}"))?;
        if !resp_manifesto.status().is_success() {
            return Err(format!(
                "manifesto do Claude {versao} indisponível (HTTP {})",
                resp_manifesto.status().as_u16()
            ));
        }
        let texto_manifesto = resp_manifesto
            .text()
            .await
            .map_err(|e| format!("falha ao ler manifesto do Claude: {e}"))?;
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
            .map_err(|e| format!("falha ao mover claude.exe final: {e}"))?;

        let verificado = Verificado {
            sha256: sha256_calculado,
            size: plataforma.size,
        };
        let json_verificado = serde_json::to_string_pretty(&verificado)
            .map_err(|e| format!("falha ao serializar verificado.json: {e}"))?;
        tokio::fs::write(dir.join(ARQUIVO_VERIFICADO), json_verificado)
            .await
            .map_err(|e| format!("falha ao gravar verificado.json: {e}"))?;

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
        .map_err(|e| format!("falha ao iniciar download do Claude: {e}"))?;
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
            .map_err(|e| format!("falha ao criar arquivo parcial do Claude: {e}"))?;
        let mut escritor = BufWriter::with_capacity(256 * 1024, arquivo);

        loop {
            let proximo = tokio::time::timeout(TIMEOUT_PEDACO, stream.next())
                .await
                .map_err(|_| "tempo esgotado durante o download do Claude".to_string())?;
            let Some(item) = proximo else {
                break;
            };
            let pedaco = item.map_err(|e| format!("falha ao ler stream do Claude: {e}"))?;
            hasher.update(&pedaco);
            escritor
                .write_all(&pedaco)
                .await
                .map_err(|e| format!("falha ao gravar arquivo parcial do Claude: {e}"))?;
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
            .map_err(|e| format!("falha ao descarregar arquivo parcial do Claude: {e}"))?;
        escritor
            .shutdown()
            .await
            .map_err(|e| format!("falha ao fechar arquivo parcial do Claude: {e}"))?;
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
        let coord = Arc::new(CoordenadorDeDownload::default());
        let downloads = Arc::new(AtomicUsize::new(0));

        let c1 = coord.clone();
        let p1 = pastas.clone();
        let d1 = downloads.clone();

        let c2 = coord.clone();
        let p2 = pastas.clone();
        let d2 = downloads.clone();

        let t1 = tokio::spawn(async move {
            c1.executar_exclusivo(
                "2.1.332",
                || pronto(&p1, "2.1.332"),
                || async {
                    d1.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let dir = p1.claude.join("2.1.332");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("claude.exe"), b"ok").unwrap();
                    std::fs::write(dir.join("verificado.json"), r#"{"sha256":"abc","size":2}"#)
                        .unwrap();
                },
            )
            .await
        });

        let t2 = tokio::spawn(async move {
            c2.executar_exclusivo(
                "2.1.332",
                || pronto(&p2, "2.1.332"),
                || async {
                    d2.fetch_add(1, Ordering::SeqCst);
                },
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
}
