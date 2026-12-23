//! Download, verificação criptográfica/Authenticode e extração segura do PowerShell 7 portátil.
//!
//! Mantém sob `<base>/terminal/<VERSAO>/` o `pwsh.exe` oficial na versão fixa compatível com
//! o `gancho.dll` (`DOTNET_STARTUP_HOOKS`) e registra `verificado.json` com versão, hash e tamanho
//! de ambos os arquivos.

use std::fs::{self, File};
use std::future::Future;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;
use zip::ZipArchive;

use super::pastas::{self, Pastas};

/// Versão fixa do PowerShell 7 portátil compatível com o `gancho.dll`.
pub const VERSAO: &str = "7.6.11";

/// URL oficial do pacote zip portátil do PowerShell 7.6.11 (Windows x64).
pub const URL: &str =
    "https://github.com/PowerShell/PowerShell/releases/download/v7.6.11/PowerShell-7.6.11-win-x64.zip";

/// SHA-256 esperado do pacote zip oficial `PowerShell-7.6.11-win-x64.zip`.
pub const SHA256: &str =
    "6be9b24d7675e053209e4c7a388f01524d95c8eb083523b45ee40523d91a463a";

const NOME_PASTA_TERMINAL: &str = "terminal";
const NOME_BINARIO: &str = "pwsh.exe";
const NOME_GANCHO: &str = "gancho.dll";
const NOME_PARCIAL: &str = "PowerShell-7.6.11-win-x64.zip.parcial";
const ARQUIVO_VERIFICADO: &str = "verificado.json";
const ASSINANTE_ESPERADO: &str = "Microsoft Corporation";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const TETO_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
const TETO_EXTRAIDO_BYTES: u64 = 600 * 1024 * 1024;
const TAMANHO_BUFFER_LEITURA: usize = 64 * 1024;

const INTERVALO_NOVA_TENTATIVA: Duration = Duration::from_secs(5 * 60);
const TIMEOUT_CONEXAO: Duration = Duration::from_secs(30);
const TIMEOUT_PEDACO: Duration = Duration::from_secs(60);
const TIMEOUT_AUTHENTICODE: Duration = Duration::from_secs(30);

const GANCHO_EMBUTIDO: &[u8] = include_bytes!("../../recursos/gancho/gancho.dll");

static CONTADOR_TEMP: AtomicU64 = AtomicU64::new(1);
static COORDENADOR_GLOBAL: OnceLock<Coordenador> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ArquivoVerificado {
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Verificado {
    versao: String,
    pwsh: ArquivoVerificado,
    gancho: ArquivoVerificado,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RespostaAuthenticode {
    status: String,
    subject: Option<String>,
}

/// Serializa instalações do terminal e espaça novas tentativas após falha.
struct Coordenador {
    trava: AsyncMutex<()>,
    ultima_falha: Mutex<Option<(Instant, String)>>,
    intervalo_nova_tentativa: Duration,
}

impl Coordenador {
    fn new(intervalo_nova_tentativa: Duration) -> Self {
        Self {
            trava: AsyncMutex::new(()),
            ultima_falha: Mutex::new(None),
            intervalo_nova_tentativa,
        }
    }

    fn em_espera_de_falha(&self) -> Option<String> {
        let Ok(guarda) = self.ultima_falha.lock() else {
            return None;
        };
        match &*guarda {
            Some((instante, motivo)) if instante.elapsed() < self.intervalo_nova_tentativa => {
                Some(format!(
                    "aguardando intervalo para nova tentativa do terminal: {motivo}"
                ))
            }
            _ => None,
        }
    }

    fn registrar_falha(&self, motivo: String) {
        if let Ok(mut guarda) = self.ultima_falha.lock() {
            *guarda = Some((Instant::now(), motivo));
        }
    }

    fn limpar_falha(&self) {
        if let Ok(mut guarda) = self.ultima_falha.lock() {
            *guarda = None;
        }
    }

    async fn executar_exclusivo<F, Fut>(
        &self,
        ja_pronto: impl Fn() -> bool,
        acao: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let _guarda = self.trava.lock().await;
        if ja_pronto() {
            self.limpar_falha();
            return Ok(());
        }
        if let Some(motivo) = self.em_espera_de_falha() {
            return Err(motivo);
        }

        match acao().await {
            Ok(()) => {
                self.limpar_falha();
                Ok(())
            }
            Err(motivo) => {
                self.registrar_falha(motivo.clone());
                Err(motivo)
            }
        }
    }
}

impl Default for Coordenador {
    fn default() -> Self {
        Self::new(INTERVALO_NOVA_TENTATIVA)
    }
}

fn coordenador() -> &'static Coordenador {
    COORDENADOR_GLOBAL.get_or_init(Coordenador::default)
}

fn pasta_raiz(pastas: &Pastas) -> PathBuf {
    pastas.base.join(NOME_PASTA_TERMINAL)
}

/// Pasta da versão fixa do PowerShell 7 (`<base>/terminal/<VERSAO>`).
pub fn pasta(pastas: &Pastas) -> PathBuf {
    pasta_raiz(pastas).join(VERSAO)
}

/// Caminho de `terminal/<VERSAO>/pwsh.exe`.
pub fn caminho_do_pwsh(pastas: &Pastas) -> PathBuf {
    pasta(pastas).join(NOME_BINARIO)
}

/// Caminho de `terminal/<VERSAO>/gancho.dll`.
pub fn caminho_do_gancho(pastas: &Pastas) -> PathBuf {
    pasta(pastas).join(NOME_GANCHO)
}

/// Confere `verificado.json`, os tamanhos de `pwsh.exe` e `gancho.dll` e o SHA-256 do `gancho.dll` contra o embutido.
pub fn pronto(pastas: &Pastas) -> bool {
    let dir = pasta(pastas);
    let pwsh = dir.join(NOME_BINARIO);
    let Ok(meta_pwsh) = fs::metadata(&pwsh) else {
        return false;
    };
    if !meta_pwsh.is_file() {
        return false;
    }

    let gancho = dir.join(NOME_GANCHO);
    let Ok(meta_gancho) = fs::metadata(&gancho) else {
        return false;
    };
    if !meta_gancho.is_file() {
        return false;
    }

    let Ok(texto) = fs::read_to_string(dir.join(ARQUIVO_VERIFICADO)) else {
        return false;
    };
    let Ok(verificado) = serde_json::from_str::<Verificado>(&texto) else {
        return false;
    };
    if verificado.versao != VERSAO {
        return false;
    }
    if verificado.pwsh.sha256.trim().is_empty()
        || verificado.pwsh.size == 0
        || verificado.pwsh.size != meta_pwsh.len()
    {
        return false;
    }

    let sha_gancho_embutido = sha256_bytes(GANCHO_EMBUTIDO);
    let tamanho_gancho_embutido = GANCHO_EMBUTIDO.len() as u64;
    if verificado.gancho.size != tamanho_gancho_embutido
        || verificado.gancho.size != meta_gancho.len()
        || !verificado
            .gancho
            .sha256
            .eq_ignore_ascii_case(&sha_gancho_embutido)
    {
        return false;
    }

    let Ok((sha_gancho_disco, _)) = sha256_arquivo(&gancho) else {
        return false;
    };
    sha_gancho_disco.eq_ignore_ascii_case(&sha_gancho_embutido)
}

/// Garante que o PowerShell 7.6.11 portátil e o `gancho.dll` estão baixados, conferidos e prontos.
pub async fn garantir(pastas: &Pastas) -> Result<(), String> {
    coordenador()
        .executar_exclusivo(
            || pronto(pastas),
            || async { baixar_e_instalar(pastas).await },
        )
        .await
}

async fn baixar_e_instalar(pastas: &Pastas) -> Result<(), String> {
    let raiz = pasta_raiz(pastas);
    tokio::fs::create_dir_all(&raiz)
        .await
        .map_err(|e| format!("falha ao criar pasta do terminal: {e}"))?;

    let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
    let parcial = raiz.join(format!(".{NOME_PARCIAL}.{}.{seq}", std::process::id()));
    let _ = tokio::fs::remove_file(&parcial).await;

    let resultado = async {
        let cliente = reqwest::Client::builder()
            .connect_timeout(TIMEOUT_CONEXAO)
            .build()
            .map_err(|e| format!("falha ao preparar cliente HTTP do terminal: {e}"))?;

        let sha_zip = baixar_streaming_com_hash(&cliente, URL, &parcial, TETO_DOWNLOAD_BYTES).await?;
        if !sha_zip.eq_ignore_ascii_case(SHA256) {
            return Err(format!(
                "SHA-256 do PowerShell {VERSAO} não confere (esperado {SHA256}, obtido {sha_zip})"
            ));
        }

        instalar_de_arquivo_zip(pastas, &parcial, Some(&sha_zip)).await
    }
    .await;

    let _ = tokio::fs::remove_file(&parcial).await;
    if let Err(ref motivo) = resultado {
        crate::log_warn!("motor/terminal: falha na instalação do PowerShell {VERSAO}: {motivo}");
    } else {
        crate::log_info!("motor/terminal: PowerShell {VERSAO} pronto");
    }
    resultado
}

async fn baixar_streaming_com_hash(
    cliente: &reqwest::Client,
    url: &str,
    destino: &Path,
    teto_bytes: u64,
) -> Result<String, String> {
    let resp = cliente
        .get(url)
        .send()
        .await
        .map_err(|e| format!("falha ao iniciar download do PowerShell: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "download do PowerShell falhou (HTTP {})",
            resp.status().as_u16()
        ));
    }

    if let Some(content_length) = resp.content_length() {
        if content_length > teto_bytes {
            return Err(format!(
                "tamanho anunciado do PowerShell ({content_length} bytes) excede o teto de {teto_bytes} bytes"
            ));
        }
    }

    let stream = resp.bytes_stream();
    tokio::pin!(stream);
    let mut hasher = Sha256::new();
    let mut baixados: u64 = 0;

    {
        let arquivo = tokio::fs::File::create(destino)
            .await
            .map_err(|e| format!("falha ao criar arquivo parcial do PowerShell: {e}"))?;
        let mut escritor = BufWriter::with_capacity(256 * 1024, arquivo);

        loop {
            let proximo = tokio::time::timeout(TIMEOUT_PEDACO, stream.next())
                .await
                .map_err(|_| "tempo esgotado durante o download do PowerShell".to_string())?;
            let Some(item) = proximo else {
                break;
            };
            let pedaco = item.map_err(|e| format!("falha ao ler stream do PowerShell: {e}"))?;
            baixados = baixados
                .checked_add(pedaco.len() as u64)
                .ok_or_else(|| "estouro ao somar bytes baixados do PowerShell".to_string())?;
            if baixados > teto_bytes {
                return Err(format!(
                    "download do PowerShell excedeu o teto de {teto_bytes} bytes"
                ));
            }
            hasher.update(&pedaco);
            escritor
                .write_all(&pedaco)
                .await
                .map_err(|e| format!("falha ao gravar arquivo parcial do PowerShell: {e}"))?;
        }

        escritor
            .flush()
            .await
            .map_err(|e| format!("falha ao descarregar arquivo parcial do PowerShell: {e}"))?;
        escritor
            .shutdown()
            .await
            .map_err(|e| format!("falha ao fechar arquivo parcial do PowerShell: {e}"))?;
    }

    if baixados == 0 {
        return Err("download do PowerShell retornou arquivo vazio".into());
    }

    Ok(para_hex(&hasher.finalize()))
}

async fn instalar_de_arquivo_zip(
    pastas: &Pastas,
    caminho_zip: &Path,
    sha_ja_calculado: Option<&str>,
) -> Result<(), String> {
    instalar_de_arquivo_zip_com(
        pastas,
        caminho_zip,
        SHA256,
        sha_ja_calculado,
        TETO_EXTRAIDO_BYTES,
        |pwsh| async move { conferir_authenticode(&pwsh).await },
    )
    .await
}

async fn instalar_de_arquivo_zip_com<F, Fut>(
    pastas: &Pastas,
    caminho_zip: &Path,
    sha256_esperado: &str,
    sha_ja_calculado: Option<&str>,
    teto_extraido: u64,
    conferir_assinatura: F,
) -> Result<(), String>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let sha_zip = match sha_ja_calculado {
        Some(sha) => sha.to_string(),
        None => {
            let zip_path = caminho_zip.to_path_buf();
            tokio::task::spawn_blocking(move || sha256_arquivo(&zip_path).map(|(h, _)| h))
                .await
                .map_err(|e| format!("falha ao aguardar hash do zip: {e}"))??
        }
    };
    if !sha_zip.eq_ignore_ascii_case(sha256_esperado.trim()) {
        return Err(format!(
            "SHA-256 do pacote do PowerShell não confere (esperado {}, obtido {sha_zip})",
            sha256_esperado.trim()
        ));
    }

    let raiz = pasta_raiz(pastas);
    tokio::fs::create_dir_all(&raiz)
        .await
        .map_err(|e| format!("falha ao criar pasta raiz do terminal: {e}"))?;

    let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
    let pasta_temp = raiz.join(format!(".{VERSAO}.tmp-{}-{seq}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&pasta_temp).await;

    let resultado = async {
        tokio::fs::create_dir_all(&pasta_temp)
            .await
            .map_err(|e| format!("falha ao criar pasta temporária de extração: {e}"))?;

        let zip_origem = caminho_zip.to_path_buf();
        let destino_extracao = pasta_temp.clone();
        tokio::task::spawn_blocking(move || {
            extrair_zip_seguro(&zip_origem, &destino_extracao, teto_extraido)
        })
        .await
        .map_err(|e| format!("falha ao aguardar extração do zip: {e}"))??;

        let pwsh_temp = pasta_temp.join(NOME_BINARIO);
        let meta_pwsh = tokio::fs::metadata(&pwsh_temp)
            .await
            .map_err(|_| format!("pacote do PowerShell não contém {NOME_BINARIO}"))?;
        if !meta_pwsh.is_file() {
            return Err(format!("{NOME_BINARIO} extraído não é um arquivo regular"));
        }

        conferir_assinatura(pwsh_temp.clone()).await?;

        let pwsh_hash_path = pwsh_temp.clone();
        let (sha_pwsh, size_pwsh) = tokio::task::spawn_blocking(move || sha256_arquivo(&pwsh_hash_path))
            .await
            .map_err(|e| format!("falha ao aguardar hash de {NOME_BINARIO}: {e}"))??;

        let gancho_temp = pasta_temp.join(NOME_GANCHO);
        tokio::fs::write(&gancho_temp, GANCHO_EMBUTIDO)
            .await
            .map_err(|e| format!("falha ao gravar {NOME_GANCHO}: {e}"))?;

        let verificado = Verificado {
            versao: VERSAO.to_string(),
            pwsh: ArquivoVerificado {
                sha256: sha_pwsh,
                size: size_pwsh,
            },
            gancho: ArquivoVerificado {
                sha256: sha256_bytes(GANCHO_EMBUTIDO),
                size: GANCHO_EMBUTIDO.len() as u64,
            },
        };
        let json_verificado = serde_json::to_string_pretty(&verificado)
            .map_err(|e| format!("falha ao serializar {ARQUIVO_VERIFICADO}: {e}"))?;
        tokio::fs::write(pasta_temp.join(ARQUIVO_VERIFICADO), json_verificado)
            .await
            .map_err(|e| format!("falha ao gravar {ARQUIVO_VERIFICADO}: {e}"))?;

        let pasta_final = pasta(pastas);
        let pasta_temp_swap = pasta_temp.clone();
        let raiz_swap = raiz.clone();
        tokio::task::spawn_blocking(move || {
            renomear_pasta_atomicamente(&pasta_temp_swap, &pasta_final, &raiz_swap, seq)
        })
        .await
        .map_err(|e| format!("falha ao aguardar troca atômica da pasta do terminal: {e}"))??;

        limpar_versoes_antigas(pastas);
        Ok(())
    }
    .await;

    if resultado.is_err() {
        let _ = tokio::fs::remove_dir_all(&pasta_temp).await;
    }
    resultado
}

fn renomear_pasta_atomicamente(
    origem: &Path,
    destino: &Path,
    raiz: &Path,
    seq: u64,
) -> Result<(), String> {
    if !destino.exists() {
        return fs::rename(origem, destino)
            .map_err(|e| format!("falha ao mover pasta final do terminal: {e}"));
    }

    let backup = raiz.join(format!(".{VERSAO}.antiga-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&backup);
    fs::rename(destino, &backup)
        .map_err(|e| format!("falha ao afastar instalação anterior do terminal: {e}"))?;

    if let Err(erro) = fs::rename(origem, destino) {
        let _ = fs::rename(&backup, destino);
        return Err(format!("falha ao mover pasta final do terminal: {erro}"));
    }

    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

fn validar_caminho_entrada_zip<'a>(
    nome: &'a str,
    eh_dir: bool,
    eh_symlink: bool,
    unix_mode: Option<u32>,
) -> Result<&'a str, String> {
    if eh_symlink {
        return Err(format!("link simbólico recusado no zip: '{nome}'"));
    }
    if let Some(mode) = unix_mode {
        let tipo = mode & 0o170000;
        if tipo != 0 && tipo != 0o100000 && tipo != 0o040000 {
            return Err(format!(
                "entrada zip com tipo especial recusado ({tipo:#o}): '{nome}'"
            ));
        }
    }
    if nome.is_empty() {
        return Err("entrada zip com nome vazio recusada".into());
    }
    if nome.contains('\0') {
        return Err(format!("entrada zip com byte nulo recusada: '{nome}'"));
    }
    if nome.starts_with('/') || nome.starts_with('\\') {
        return Err(format!("caminho absoluto recusado no zip: '{nome}'"));
    }
    if nome.contains(':') {
        return Err(format!("caractere ':' recusado no zip: '{nome}'"));
    }

    let relativo = if eh_dir {
        nome.trim_end_matches(['/', '\\'])
    } else {
        nome
    };
    if relativo.is_empty() {
        return Err(format!("caminho relativo vazio recusado no zip: '{nome}'"));
    }
    for segmento in relativo.split(['/', '\\']) {
        if segmento.is_empty() {
            return Err(format!("segmento vazio recusado no zip: '{nome}'"));
        }
        if segmento == "." || segmento == ".." {
            return Err(format!("segmento '{segmento}' recusado no zip: '{nome}'"));
        }
    }

    Ok(relativo)
}

fn extrair_zip_seguro(
    caminho_zip: &Path,
    destino: &Path,
    teto_extraido: u64,
) -> Result<(), String> {
    let arquivo_zip =
        File::open(caminho_zip).map_err(|e| format!("falha ao abrir zip do terminal: {e}"))?;
    let mut arquivo = ZipArchive::new(BufReader::new(arquivo_zip))
        .map_err(|e| format!("arquivo zip do terminal inválido: {e}"))?;

    let mut total_extraido: u64 = 0;
    let mut buffer = vec![0u8; TAMANHO_BUFFER_LEITURA];

    for indice in 0..arquivo.len() {
        let mut entrada = arquivo
            .by_index(indice)
            .map_err(|e| format!("falha ao ler entrada {indice} do zip: {e}"))?;

        let eh_dir = entrada.is_dir();
        let eh_symlink = entrada.is_symlink();
        let unix_mode = entrada.unix_mode();
        let tamanho_declarado = entrada.size();
        let nome = entrada.name().to_string();

        let relativo = validar_caminho_entrada_zip(&nome, eh_dir, eh_symlink, unix_mode)?;
        let caminho_saida = pastas::juntar_seguro(destino, relativo)?;

        if eh_dir {
            fs::create_dir_all(&caminho_saida).map_err(|e| {
                format!(
                    "falha ao criar diretório '{}' do zip: {e}",
                    caminho_saida.display()
                )
            })?;
            continue;
        }

        let soma_prevista = total_extraido
            .checked_add(tamanho_declarado)
            .ok_or_else(|| "estouro ao somar tamanho declarado do zip".to_string())?;
        if soma_prevista > teto_extraido {
            return Err(format!(
                "conteúdo extraído do zip excede o teto de {teto_extraido} bytes"
            ));
        }

        if let Some(pai) = caminho_saida.parent() {
            fs::create_dir_all(pai).map_err(|e| {
                format!("falha ao criar pasta pai '{}': {e}", pai.display())
            })?;
        }

        let mut saida = File::create(&caminho_saida).map_err(|e| {
            format!(
                "falha ao criar arquivo '{}' do zip: {e}",
                caminho_saida.display()
            )
        })?;

        loop {
            let lidos = entrada
                .read(&mut buffer)
                .map_err(|e| format!("falha ao descompactar '{nome}': {e}"))?;
            if lidos == 0 {
                break;
            }
            total_extraido = total_extraido
                .checked_add(lidos as u64)
                .ok_or_else(|| "estouro ao somar bytes extraídos do zip".to_string())?;
            if total_extraido > teto_extraido {
                return Err(format!(
                    "conteúdo extraído do zip excedeu o teto de {teto_extraido} bytes"
                ));
            }
            saida.write_all(&buffer[..lidos]).map_err(|e| {
                format!(
                    "falha ao gravar arquivo '{}' do zip: {e}",
                    caminho_saida.display()
                )
            })?;
        }

        saida.flush().map_err(|e| {
            format!(
                "falha ao descarregar arquivo '{}' do zip: {e}",
                caminho_saida.display()
            )
        })?;
    }

    Ok(())
}

fn sha256_bytes(dados: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(dados);
    para_hex(&hasher.finalize())
}

fn sha256_arquivo(caminho: &Path) -> Result<(String, u64), String> {
    let arquivo = File::open(caminho)
        .map_err(|e| format!("falha ao abrir '{}' para SHA-256: {e}", caminho.display()))?;
    let mut leitor = BufReader::new(arquivo);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; TAMANHO_BUFFER_LEITURA];
    let mut total: u64 = 0;

    loop {
        let lidos = leitor
            .read(&mut buffer)
            .map_err(|e| format!("falha ao ler '{}' para SHA-256: {e}", caminho.display()))?;
        if lidos == 0 {
            break;
        }
        hasher.update(&buffer[..lidos]);
        total += lidos as u64;
    }

    Ok((para_hex(&hasher.finalize()), total))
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
        .map_err(|_| "tempo esgotado ao conferir assinatura Authenticode do pwsh".to_string())?
        .map_err(|e| format!("falha ao executar powershell para conferir assinatura: {e}"))?;

    if !saida.status.success() {
        let stderr = String::from_utf8_lossy(&saida.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "falha ao conferir assinatura Authenticode do pwsh (código {:?})",
                saida.status.code()
            )
        } else {
            format!("falha ao conferir assinatura Authenticode do pwsh: {stderr}")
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
            "assinatura Authenticode do pwsh inválida: {}",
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

/// Remove versões antigas e sobras temporárias sob `<base>/terminal`, preservando apenas `VERSAO`.
fn limpar_versoes_antigas(pastas: &Pastas) {
    let raiz = pasta_raiz(pastas);
    let Ok(leitura) = fs::read_dir(&raiz) else {
        return;
    };

    for entrada in leitura.flatten() {
        let nome = entrada.file_name().to_string_lossy().into_owned();
        if nome == VERSAO {
            continue;
        }
        let caminho = entrada.path();
        let resultado = if caminho.is_dir() {
            fs::remove_dir_all(&caminho)
        } else {
            fs::remove_file(&caminho)
        };
        if let Err(e) = resultado {
            crate::log_warn!(
                "motor/terminal: falha ao remover versão antiga '{}': {e}",
                caminho.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn pastas_de_teste(nome: &str) -> Pastas {
        let seq = CONTADOR_TEMP.fetch_add(1, Ordering::Relaxed);
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_terminal_teste_{nome}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&raiz);
        let pastas = Pastas::de_base(raiz);
        pastas.criar_todas().expect("criar_todas deve funcionar");
        pastas
    }

    fn criar_zip_em_arquivo(caminho: &Path, entradas: &[(&str, &[u8])]) {
        let arquivo = File::create(caminho).unwrap();
        let mut writer = ZipWriter::new(arquivo);
        let opcoes = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (nome, dados) in entradas {
            writer.start_file(*nome, opcoes).unwrap();
            writer.write_all(dados).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn constantes_de_versao_url_sha_e_caminhos_estao_fixas() {
        assert_eq!(VERSAO, "7.6.11");
        assert_eq!(
            URL,
            "https://github.com/PowerShell/PowerShell/releases/download/v7.6.11/PowerShell-7.6.11-win-x64.zip"
        );
        assert_eq!(
            SHA256,
            "6be9b24d7675e053209e4c7a388f01524d95c8eb083523b45ee40523d91a463a"
        );
        assert!(!GANCHO_EMBUTIDO.is_empty());

        let pastas = pastas_de_teste("constantes");
        assert_eq!(pasta(&pastas), pastas.base.join("terminal").join("7.6.11"));
        assert_eq!(
            caminho_do_gancho(&pastas),
            pastas
                .base
                .join("terminal")
                .join("7.6.11")
                .join("gancho.dll")
        );
        assert_eq!(
            caminho_do_pwsh(&pastas),
            pastas
                .base
                .join("terminal")
                .join("7.6.11")
                .join("pwsh.exe")
        );

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn zip_com_entrada_ponto_ponto_e_absoluta_sao_recusados() {
        let pastas = pastas_de_teste("zip_traversal");
        let destino = pastas.base.join("extracao");

        for nome_malicioso in [
            "../fora.txt",
            "sub/../../fora.txt",
            "/absoluto.txt",
            "\\absoluto.txt",
            "C:\\absoluto.txt",
            "C:relativo.txt",
            "sub/arq:ads.txt",
        ] {
            let _ = fs::remove_dir_all(&destino);
            fs::create_dir_all(&destino).unwrap();

            let zip_path = pastas.base.join("malicioso.zip");
            criar_zip_em_arquivo(&zip_path, &[(nome_malicioso, b"conteudo")]);

            let erro = extrair_zip_seguro(&zip_path, &destino, TETO_EXTRAIDO_BYTES)
                .expect_err(&format!("entrada '{nome_malicioso}' deveria ser recusada"));
            assert!(!erro.is_empty());
            assert!(!pastas.base.join("fora.txt").exists());
        }

        let _ = fs::remove_dir_all(&destino);
        fs::create_dir_all(&destino).unwrap();
        let zip_symlink = pastas.base.join("symlink.zip");
        {
            let arquivo = File::create(&zip_symlink).unwrap();
            let mut writer = ZipWriter::new(arquivo);
            writer
                .add_symlink("atalho", "pwsh.exe", SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }
        assert!(extrair_zip_seguro(&zip_symlink, &destino, TETO_EXTRAIDO_BYTES).is_err());

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[test]
    fn extrair_zip_recusa_teto_de_tamanho() {
        let pastas = pastas_de_teste("zip_teto");
        let destino = pastas.base.join("extracao");
        fs::create_dir_all(&destino).unwrap();

        let zip_path = pastas.base.join("grande.zip");
        criar_zip_em_arquivo(&zip_path, &[("pwsh.exe", b"0123456789abcdef")]);

        let erro = extrair_zip_seguro(&zip_path, &destino, 8)
            .expect_err("zip acima do teto deveria falhar");
        assert!(erro.contains("teto"));

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn hash_errado_nao_instala_e_nao_deixa_rastro() {
        let pastas = pastas_de_teste("hash_errado");
        let zip_path = pastas.base.join("pwsh.zip");
        criar_zip_em_arquivo(&zip_path, &[("pwsh.exe", b"pwsh-teste")]);

        let erro = instalar_de_arquivo_zip_com(
            &pastas,
            &zip_path,
            "0000000000000000000000000000000000000000000000000000000000000000",
            None,
            TETO_EXTRAIDO_BYTES,
            |_| async { Ok(()) },
        )
        .await
        .expect_err("hash errado precisa falhar");

        assert!(erro.contains("SHA-256"));
        assert!(!pasta(&pastas).exists());
        assert!(!caminho_do_gancho(&pastas).exists());
        assert!(!pronto(&pastas));

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn instalacao_valida_grava_gancho_verificado_e_pronto_rejeita_gancho_adulterado() {
        let pastas = pastas_de_teste("gancho_adulterado");
        let zip_path = pastas.base.join("pwsh_valido.zip");
        criar_zip_em_arquivo(
            &zip_path,
            &[("pwsh.exe", b"pwsh-simulado"), ("System.Management.Automation.dll", b"dll")],
        );
        let (sha_zip, _) = sha256_arquivo(&zip_path).unwrap();

        let dir_antiga = pasta_raiz(&pastas).join("7.6.10");
        fs::create_dir_all(&dir_antiga).unwrap();
        fs::write(dir_antiga.join("pwsh.exe"), b"antigo").unwrap();

        instalar_de_arquivo_zip_com(
            &pastas,
            &zip_path,
            &sha_zip,
            Some(&sha_zip),
            TETO_EXTRAIDO_BYTES,
            |_| async { Ok(()) },
        )
        .await
        .expect("instalação válida local deve concluir");

        assert!(pronto(&pastas));
        assert!(!dir_antiga.exists(), "versão antiga precisa ser removida");
        assert_eq!(
            fs::read(caminho_do_gancho(&pastas)).unwrap(),
            GANCHO_EMBUTIDO
        );

        let bruto_verificado = fs::read_to_string(pasta(&pastas).join(ARQUIVO_VERIFICADO)).unwrap();
        let v: Verificado = serde_json::from_str(&bruto_verificado).unwrap();
        assert_eq!(v.versao, VERSAO);
        assert_eq!(v.pwsh.size, b"pwsh-simulado".len() as u64);
        assert_eq!(v.gancho.size, GANCHO_EMBUTIDO.len() as u64);

        // Adulteração mantendo exatamente o mesmo tamanho precisa invalidar pronto().
        let mut adulterado = fs::read(caminho_do_gancho(&pastas)).unwrap();
        adulterado[0] ^= 0xff;
        fs::write(caminho_do_gancho(&pastas), &adulterado).unwrap();
        assert!(
            !pronto(&pastas),
            "pronto() deve ser falso quando gancho.dll for adulterado com mesmo tamanho"
        );

        // Restaurando o gancho original, pronto() volta a ser verdadeiro.
        fs::write(caminho_do_gancho(&pastas), GANCHO_EMBUTIDO).unwrap();
        assert!(pronto(&pastas));

        // Adulteração de tamanho diferente também invalida pronto().
        fs::write(caminho_do_gancho(&pastas), b"curto").unwrap();
        assert!(!pronto(&pastas));

        let _ = fs::remove_dir_all(&pastas.base);
    }

    #[tokio::test]
    async fn garantir_eh_idempotente_e_coordenador_serializa_com_nova_tentativa_espacada() {
        let pastas = Arc::new(pastas_de_teste("idempotencia"));
        let zip_path = pastas.base.join("pwsh.zip");
        criar_zip_em_arquivo(&zip_path, &[("pwsh.exe", b"pwsh-idempotente")]);
        let (sha_zip, _) = sha256_arquivo(&zip_path).unwrap();

        instalar_de_arquivo_zip_com(
            &pastas,
            &zip_path,
            &sha_zip,
            Some(&sha_zip),
            TETO_EXTRAIDO_BYTES,
            |_| async { Ok(()) },
        )
        .await
        .unwrap();
        assert!(pronto(&pastas));

        // Como já está pronto, garantir() retorna Ok sem tentar rede.
        garantir(&pastas)
            .await
            .expect("garantir deve ser idempotente quando já pronto");
        garantir(&pastas)
            .await
            .expect("segunda chamada a garantir deve continuar idempotente");

        // Coordenador executa uma vez quando duas chamadas concorrem.
        let coord = Arc::new(Coordenador::new(Duration::from_secs(60)));
        let pastas_ok = Arc::new(pastas_de_teste("concorrente"));
        let execucoes = Arc::new(AtomicUsize::new(0));

        let instalar_fake = |p: Arc<Pastas>, c: Arc<AtomicUsize>| async move {
            c.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            let dir = pasta(&p);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(NOME_BINARIO), b"pwsh").unwrap();
            fs::write(dir.join(NOME_GANCHO), GANCHO_EMBUTIDO).unwrap();
            let v = Verificado {
                versao: VERSAO.to_string(),
                pwsh: ArquivoVerificado {
                    sha256: sha256_bytes(b"pwsh"),
                    size: 4,
                },
                gancho: ArquivoVerificado {
                    sha256: sha256_bytes(GANCHO_EMBUTIDO),
                    size: GANCHO_EMBUTIDO.len() as u64,
                },
            };
            fs::write(
                dir.join(ARQUIVO_VERIFICADO),
                serde_json::to_string(&v).unwrap(),
            )
            .unwrap();
            Ok(())
        };

        let (r1, r2) = tokio::join!(
            coord.executar_exclusivo(
                || pronto(&pastas_ok),
                || instalar_fake(pastas_ok.clone(), execucoes.clone()),
            ),
            coord.executar_exclusivo(
                || pronto(&pastas_ok),
                || instalar_fake(pastas_ok.clone(), execucoes.clone()),
            )
        );
        assert!(r1.is_ok() && r2.is_ok());
        assert_eq!(execucoes.load(Ordering::SeqCst), 1);

        // Após falha, nova tentativa imediata é bloqueada pela espera espaçada.
        let coord_falha = Coordenador::new(Duration::from_secs(300));
        let tentativas = Arc::new(AtomicUsize::new(0));
        let t1 = tentativas.clone();
        let e1 = coord_falha
            .executar_exclusivo(
                || false,
                move || {
                    t1.fetch_add(1, Ordering::SeqCst);
                    async { Err("erro simulado".to_string()) }
                },
            )
            .await
            .unwrap_err();
        assert!(e1.contains("erro simulado"));

        let t2 = tentativas.clone();
        let e2 = coord_falha
            .executar_exclusivo(
                || false,
                move || {
                    t2.fetch_add(1, Ordering::SeqCst);
                    async { Err("nao deveria rodar".to_string()) }
                },
            )
            .await
            .unwrap_err();
        assert!(e2.contains("aguardando intervalo"));
        assert_eq!(tentativas.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&pastas.base);
        let _ = fs::remove_dir_all(&pastas_ok.base);
    }

    #[test]
    fn validar_assinatura_exige_status_valid_e_microsoft_corporation() {
        assert!(validar_assinatura_json(
            r#"{"Status":"Valid","Subject":"CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US"}"#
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
}
