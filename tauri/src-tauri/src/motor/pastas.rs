//! Estrutura de diretórios isolada do motor e junção segura de caminhos relativos.
//!
//! Os binários, perfis e dados acessíveis pelo agente ficam fora de `C:\Users` sob
//! `<unidade do sistema>\HaxysFlow-<hash>` (para funcionar com token enfraquecido), enquanto
//! `pareamento.json` e dados exclusivos do app permanecem em `<app_local_data_dir>/motor`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, Wry};

const PASTAS_VERSAO_ANTERIOR: [&str; 6] =
    ["claude", "perfil", "tmp", "sessoes", "trabalho", "plugins"];

/// Árvore de pastas do motor: `base` fora do perfil do usuário e `dados` em `<app_local_data_dir>/motor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pastas {
    pub base: PathBuf,
    pub dados: PathBuf,
    pub claude: PathBuf,
    pub terminal: PathBuf,
    pub perfil: PathBuf,
    pub tmp: PathBuf,
    pub processos: PathBuf,
    /// Mantido apontando para `processos` enquanto módulos externos ainda referenciam `sessoes`.
    pub sessoes: PathBuf,
    pub trabalho: PathBuf,
    pub plugins: PathBuf,
}

/// Árvore de pastas isoladas de um processo sob `Pastas.processos/<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastasDoProcesso {
    pub raiz: PathBuf,
    pub config: PathBuf,
    pub perfil: PathBuf,
    pub tmp: PathBuf,
}

impl PastasDoProcesso {
    /// Monta os caminhos isolados para `processo_id` sob `processos_dir`, recusando escapes e separadores.
    pub fn novo(processos_dir: &Path, processo_id: &str) -> Result<Self, String> {
        if processo_id.contains('/') || processo_id.contains('\\') {
            return Err(format!(
                "id de processo inválido para pasta isolada: '{processo_id}'"
            ));
        }
        let raiz = juntar_seguro(processos_dir, processo_id)?;
        Ok(Self {
            config: raiz.join("config"),
            perfil: raiz.join("perfil"),
            tmp: raiz.join("tmp"),
            raiz,
        })
    }

    /// Pasta `AppData/Roaming` dentro do perfil isolado do processo.
    pub fn appdata_roaming(&self) -> PathBuf {
        self.perfil.join("AppData").join("Roaming")
    }

    /// Pasta `AppData/Local` dentro do perfil isolado do processo.
    pub fn appdata_local(&self) -> PathBuf {
        self.perfil.join("AppData").join("Local")
    }

    /// Cria a raiz e as subpastas (`config`, `perfil`, `AppData`, `tmp`) do processo.
    pub fn criar(&self) -> Result<(), String> {
        let roaming = self.appdata_roaming();
        let local = self.appdata_local();
        let todas = [
            &self.raiz,
            &self.config,
            &self.perfil,
            &roaming,
            &local,
            &self.tmp,
        ];
        for pasta in todas {
            std::fs::create_dir_all(pasta)
                .map_err(|e| format!("falha ao criar pasta do processo '{}': {e}", pasta.display()))?;
        }
        Ok(())
    }

    /// Apaga a árvore inteira do processo sem seguir symlinks ou junctions.
    pub fn apagar(&self) -> Result<(), String> {
        remover_sem_seguir_links(&self.raiz)
    }
}

impl Pastas {
    /// Monta os caminhos com `dados` em `<app_local_data_dir>/motor` e `base` em
    /// `<unidade do sistema>\HaxysFlow-<8 hex do SHA-256 do SID do usuário>`.
    pub fn do_app(app: &AppHandle<Wry>) -> Result<Self, String> {
        let local = app
            .path()
            .app_local_data_dir()
            .map_err(|e| format!("falha ao obter app_local_data_dir: {e}"))?;
        let dados = local.join("motor");
        let base = os_impl::calcular_base_do_usuario(&dados)?;
        Ok(Self::com_base_e_dados(base, dados))
    }

    /// Monta os caminhos a partir de uma pasta base explícita (usado em testes), com `dados = base/dados`.
    pub fn de_base(base: PathBuf) -> Self {
        let dados = base.join("dados");
        Self::com_base_e_dados(base, dados)
    }

    fn com_base_e_dados(base: PathBuf, dados: PathBuf) -> Self {
        let processos = base.join("processos");
        Self {
            claude: base.join("claude"),
            terminal: base.join("terminal"),
            perfil: base.join("perfil"),
            tmp: base.join("tmp"),
            sessoes: processos.clone(),
            processos,
            trabalho: base.join("trabalho"),
            plugins: base.join("plugins"),
            base,
            dados,
        }
    }

    /// Monta a árvore isolada de um processo sob `self.processos/<processo_id>`.
    pub fn para_processo(&self, processo_id: &str) -> Result<PastasDoProcesso, String> {
        PastasDoProcesso::novo(&self.processos, processo_id)
    }

    /// Garante `self.base` fora de ataque de pasta pré-plantada: se ausente, cria com DACL protegida
    /// (FullControl apenas para o usuário atual e SYSTEM) e atributo oculto; se existir, valida
    /// que não é reparse point, o dono é o usuário (ou Administradores se membro), a DACL é protegida
    /// e só contém ACEs do usuário, SYSTEM, `S-1-15-2-*` ou `S-1-5-5-*`.
    pub fn preparar_base(&self) -> Result<(), String> {
        if self.base.as_os_str().is_empty() {
            return Err("pasta base do motor vazia".into());
        }
        os_impl::preparar_base_segura(&self.base)
    }

    /// Pasta `AppData/Roaming` dentro do perfil isolado do motor.
    pub fn appdata_roaming(&self) -> PathBuf {
        self.perfil.join("AppData").join("Roaming")
    }

    /// Pasta `AppData/Local` dentro do perfil isolado do motor.
    pub fn appdata_local(&self) -> PathBuf {
        self.perfil.join("AppData").join("Local")
    }

    /// Prepara `self.base` e cria todas as pastas do motor (incluindo `dados`, `terminal`, `processos` e `perfil/AppData`).
    pub fn criar_todas(&self) -> Result<(), String> {
        self.preparar_base()?;
        let roaming = self.appdata_roaming();
        let local = self.appdata_local();
        let todas = [
            &self.dados,
            &self.claude,
            &self.terminal,
            &self.perfil,
            &roaming,
            &local,
            &self.tmp,
            &self.processos,
            &self.trabalho,
            &self.plugins,
        ];
        for pasta in todas {
            std::fs::create_dir_all(pasta)
                .map_err(|e| format!("falha ao criar pasta '{}': {e}", pasta.display()))?;
        }
        Ok(())
    }

    /// Remove de `self.dados` (`<app_local_data_dir>/motor`) as pastas da versão anterior sem
    /// seguir links e sem tocar em `pareamento.json`; antes de apagar `trabalho`, move seu
    /// conteúdo para `self.trabalho` se este estiver vazio. Falhas vão apenas ao log.
    pub fn migrar_antiga(&self) {
        if self.dados.as_os_str().is_empty() || self.dados == self.base {
            return;
        }
        let meta_dados = match std::fs::symlink_metadata(&self.dados) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => {
                crate::log_warn!(
                    "motor/pastas: falha ao inspecionar pasta de dados '{}': {e}",
                    self.dados.display()
                );
                return;
            }
        };
        if eh_reparse_ou_symlink(&meta_dados) || !meta_dados.is_dir() {
            crate::log_warn!(
                "motor/pastas: pasta de dados '{}' ignorada na migração por não ser diretório regular",
                self.dados.display()
            );
            return;
        }

        let mut pode_apagar_trabalho = true;
        let trabalho_antigo = self.dados.join("trabalho");
        match std::fs::symlink_metadata(&trabalho_antigo) {
            Ok(meta_trab) => {
                if !eh_reparse_ou_symlink(&meta_trab) && meta_trab.is_dir() {
                    match pasta_vazia_ou_criar(&self.trabalho) {
                        Ok(true) => {
                            if let Err(e) =
                                mover_conteudo_sem_seguir_links(&trabalho_antigo, &self.trabalho)
                            {
                                crate::log_warn!(
                                    "motor/pastas: falha ao migrar conteúdo de '{}': {e}",
                                    trabalho_antigo.display()
                                );
                                pode_apagar_trabalho = false;
                            }
                        }
                        Ok(false) => {
                            if let Err(e) = mesclar_trabalho_antigo_sem_sobrescrever(
                                &trabalho_antigo,
                                &self.trabalho,
                            ) {
                                crate::log_warn!(
                                    "motor/pastas: falha ao retomar migração de '{}': {e}",
                                    trabalho_antigo.display()
                                );
                                pode_apagar_trabalho = false;
                            }
                        }
                        Err(e) => {
                            crate::log_warn!(
                                "motor/pastas: falha ao verificar novo trabalho '{}': {e}",
                                self.trabalho.display()
                            );
                            pode_apagar_trabalho = false;
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                crate::log_warn!(
                    "motor/pastas: falha ao inspecionar trabalho antigo '{}': {e}",
                    trabalho_antigo.display()
                );
                pode_apagar_trabalho = false;
            }
        }

        for nome in PASTAS_VERSAO_ANTERIOR {
            if nome == "trabalho" && !pode_apagar_trabalho {
                continue;
            }
            let pasta_antiga = self.dados.join(nome);
            if let Err(e) = remover_sem_seguir_links(&pasta_antiga) {
                crate::log_warn!(
                    "motor/pastas: falha ao remover pasta antiga '{}': {e}",
                    pasta_antiga.display()
                );
            }
        }
    }
}

fn eh_reparse_ou_symlink(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Link ou junction que aponta para PASTA. No Windows `is_dir()` é falso para links, e apagá-los
/// como arquivo dá "Acesso negado": vale o atributo de diretório do próprio link.
fn eh_atalho_de_pasta(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
        (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(super) fn remover_sem_seguir_links(caminho: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(caminho) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "falha ao inspecionar '{}': {e}",
                caminho.display()
            ));
        }
    };

    if eh_reparse_ou_symlink(&meta) {
        let res = if eh_atalho_de_pasta(&meta) {
            std::fs::remove_dir(caminho)
        } else {
            std::fs::remove_file(caminho)
        };
        return res.map_err(|e| format!("falha ao desvincular '{}': {e}", caminho.display()));
    }

    if meta.is_dir() {
        let entradas = std::fs::read_dir(caminho)
            .map_err(|e| format!("falha ao listar '{}': {e}", caminho.display()))?;
        for entrada in entradas {
            let entrada = entrada
                .map_err(|e| format!("falha ao ler entrada de '{}': {e}", caminho.display()))?;
            remover_sem_seguir_links(&entrada.path())?;
        }
        std::fs::remove_dir(caminho)
            .map_err(|e| format!("falha ao remover diretório '{}': {e}", caminho.display()))
    } else {
        std::fs::remove_file(caminho)
            .map_err(|e| format!("falha ao remover arquivo '{}': {e}", caminho.display()))
    }
}

fn pasta_vazia_ou_criar(destino: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(destino) {
        Ok(meta) => {
            if eh_reparse_ou_symlink(&meta) || !meta.is_dir() {
                return Err(format!(
                    "destino '{}' não é diretório regular",
                    destino.display()
                ));
            }
            let mut leitura = std::fs::read_dir(destino)
                .map_err(|e| format!("falha ao listar '{}': {e}", destino.display()))?;
            Ok(leitura.next().is_none())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            std::fs::create_dir_all(destino)
                .map_err(|err| format!("falha ao criar '{}': {err}", destino.display()))?;
            Ok(true)
        }
        Err(e) => Err(format!(
            "falha ao inspecionar '{}': {e}",
            destino.display()
        )),
    }
}

fn copiar_sem_seguir_links(origem: &Path, destino: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(origem)
        .map_err(|e| format!("falha ao inspecionar '{}': {e}", origem.display()))?;
    if eh_reparse_ou_symlink(&meta) {
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(destino)
            .map_err(|e| format!("falha ao criar '{}': {e}", destino.display()))?;
        let entradas = std::fs::read_dir(origem)
            .map_err(|e| format!("falha ao listar '{}': {e}", origem.display()))?;
        for entrada in entradas {
            let entrada = entrada
                .map_err(|e| format!("falha ao ler entrada de '{}': {e}", origem.display()))?;
            copiar_sem_seguir_links(&entrada.path(), &destino.join(entrada.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        std::fs::copy(origem, destino).map_err(|e| {
            format!(
                "falha ao copiar '{}' para '{}': {e}",
                origem.display(),
                destino.display()
            )
        })?;
        Ok(())
    } else {
        Ok(())
    }
}

fn mover_conteudo_sem_seguir_links(origem_dir: &Path, destino_dir: &Path) -> Result<(), String> {
    let entradas = std::fs::read_dir(origem_dir)
        .map_err(|e| format!("falha ao listar '{}': {e}", origem_dir.display()))?;
    for entrada in entradas {
        let entrada = entrada
            .map_err(|e| format!("falha ao ler entrada de '{}': {e}", origem_dir.display()))?;
        let origem = entrada.path();
        let meta = std::fs::symlink_metadata(&origem)
            .map_err(|e| format!("falha ao inspecionar '{}': {e}", origem.display()))?;
        if eh_reparse_ou_symlink(&meta) {
            continue;
        }
        let destino = destino_dir.join(entrada.file_name());
        if std::fs::rename(&origem, &destino).is_err() {
            // Fallback para quando <app_local_data_dir> e a unidade do sistema ficam em volumes distintos.
            copiar_sem_seguir_links(&origem, &destino)?;
            remover_sem_seguir_links(&origem)?;
        }
    }
    Ok(())
}

static MIGRACAO_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn sha256_arquivo(caminho: &Path) -> Result<[u8; 32], String> {
    let mut arquivo = File::open(caminho).map_err(|e| {
        format!(
            "falha ao abrir '{}' para conferir SHA-256: {e}",
            caminho.display()
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = arquivo.read(&mut buf).map_err(|e| {
            format!(
                "falha ao ler '{}' para conferir SHA-256: {e}",
                caminho.display()
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn arquivos_regulares_iguais(
    a: &Path,
    meta_a: &std::fs::Metadata,
    b: &Path,
    meta_b: &std::fs::Metadata,
) -> Result<bool, String> {
    if meta_a.len() != meta_b.len() {
        return Ok(false);
    }
    Ok(sha256_arquivo(a)? == sha256_arquivo(b)?)
}

fn proximo_caminho_antigo(dest_caminho: &Path) -> Result<PathBuf, String> {
    let nome_base = dest_caminho
        .file_name()
        .ok_or_else(|| format!("caminho sem nome de arquivo: '{}'", dest_caminho.display()))?;
    for n in 1u64..=10_000 {
        let mut nome = nome_base.to_os_string();
        nome.push(format!(".antigo-{n}"));
        let candidato = dest_caminho.with_file_name(nome);
        match std::fs::symlink_metadata(&candidato) {
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(candidato),
            Err(e) => {
                return Err(format!(
                    "falha ao inspecionar caminho de conflito '{}': {e}",
                    candidato.display()
                ));
            }
        }
    }
    Err(format!(
        "limite de sufixos .antigo-<n> atingido para '{}'",
        dest_caminho.display()
    ))
}

fn copiar_arquivo_exclusivo(origem: &Path, destino: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(destino) {
        Ok(_) => {
            return Err(format!(
                "destino '{}' já existe e não será sobrescrito",
                destino.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "falha ao inspecionar destino '{}': {e}",
                destino.display()
            ));
        }
    }

    let pai = destino.parent().ok_or_else(|| {
        format!(
            "destino '{}' não possui diretório pai",
            destino.display()
        )
    })?;
    let seq = MIGRACAO_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_caminho = pai.join(format!(".haxys-migrar-{}-{seq}.tmp", std::process::id()));

    let copia_res = (|| -> Result<(), String> {
        let mut src = File::open(origem)
            .map_err(|e| format!("falha ao abrir origem '{}': {e}", origem.display()))?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_caminho)
            .map_err(|e| {
                format!(
                    "falha ao criar temporário '{}': {e}",
                    tmp_caminho.display()
                )
            })?;
        std::io::copy(&mut src, &mut dst).map_err(|e| {
            format!(
                "falha ao copiar '{}' para '{}': {e}",
                origem.display(),
                destino.display()
            )
        })?;
        dst.flush().map_err(|e| {
            format!(
                "falha ao gravar temporário '{}': {e}",
                tmp_caminho.display()
            )
        })?;
        Ok(())
    })();

    if let Err(e) = copia_res {
        let _ = std::fs::remove_file(&tmp_caminho);
        return Err(e);
    }

    match std::fs::symlink_metadata(destino) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&tmp_caminho);
            return Err(format!(
                "destino '{}' surgiu durante a cópia e não será sobrescrito",
                destino.display()
            ));
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_caminho);
            return Err(format!(
                "falha ao conferir destino '{}': {e}",
                destino.display()
            ));
        }
    }

    if let Err(e) = std::fs::rename(&tmp_caminho, destino) {
        let _ = std::fs::remove_file(&tmp_caminho);
        return Err(format!(
            "falha ao concluir gravação de '{}': {e}",
            destino.display()
        ));
    }

    Ok(())
}

fn mesclar_dir_sem_sobrescrever(
    origem_dir: &Path,
    destino_dir: &Path,
    rel_dir: &Path,
    destinos_divergentes: &mut HashMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    let entradas = std::fs::read_dir(origem_dir)
        .map_err(|e| format!("falha ao listar '{}': {e}", origem_dir.display()))?;
    for entrada in entradas {
        let entrada = entrada
            .map_err(|e| format!("falha ao ler entrada de '{}': {e}", origem_dir.display()))?;
        let nome = entrada.file_name();
        let orig_caminho = entrada.path();
        let orig_meta = std::fs::symlink_metadata(&orig_caminho)
            .map_err(|e| format!("falha ao inspecionar '{}': {e}", orig_caminho.display()))?;
        if eh_reparse_ou_symlink(&orig_meta) {
            continue;
        }

        let rel_caminho = rel_dir.join(&nome);
        let dest_caminho = destino_dir.join(&nome);

        if orig_meta.is_dir() {
            match std::fs::symlink_metadata(&dest_caminho) {
                Ok(dest_meta) => {
                    if eh_reparse_ou_symlink(&dest_meta) || !dest_meta.is_dir() {
                        return Err(format!(
                            "conflito na migração: destino '{}' já existe e não é diretório regular",
                            dest_caminho.display()
                        ));
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    std::fs::create_dir(&dest_caminho)
                        .map_err(|err| format!("falha ao criar '{}': {err}", dest_caminho.display()))?;
                }
                Err(e) => {
                    return Err(format!(
                        "falha ao inspecionar destino '{}': {e}",
                        dest_caminho.display()
                    ));
                }
            }
            mesclar_dir_sem_sobrescrever(
                &orig_caminho,
                &dest_caminho,
                &rel_caminho,
                destinos_divergentes,
            )?;
        } else if orig_meta.is_file() {
            match std::fs::symlink_metadata(&dest_caminho) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    copiar_arquivo_exclusivo(&orig_caminho, &dest_caminho)?;
                }
                Ok(dest_meta) => {
                    if eh_reparse_ou_symlink(&dest_meta) {
                        return Err(format!(
                            "conflito na migração: destino '{}' é link ou reparse point",
                            dest_caminho.display()
                        ));
                    }
                    if dest_meta.is_file()
                        && arquivos_regulares_iguais(
                            &orig_caminho,
                            &orig_meta,
                            &dest_caminho,
                            &dest_meta,
                        )?
                    {
                        continue;
                    }
                    let dest_antigo = proximo_caminho_antigo(&dest_caminho)?;
                    copiar_arquivo_exclusivo(&orig_caminho, &dest_antigo)?;
                    destinos_divergentes.insert(rel_caminho, dest_antigo);
                }
                Err(e) => {
                    return Err(format!(
                        "falha ao inspecionar destino '{}': {e}",
                        dest_caminho.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn verificar_arquivos_regulares_migrados(
    origem_dir: &Path,
    destino_raiz: &Path,
    rel_dir: &Path,
    destinos_divergentes: &HashMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    let entradas = std::fs::read_dir(origem_dir)
        .map_err(|e| format!("falha ao listar '{}' na verificação: {e}", origem_dir.display()))?;
    for entrada in entradas {
        let entrada = entrada.map_err(|e| {
            format!(
                "falha ao ler entrada de '{}' na verificação: {e}",
                origem_dir.display()
            )
        })?;
        let nome = entrada.file_name();
        let orig_caminho = entrada.path();
        let orig_meta = std::fs::symlink_metadata(&orig_caminho)
            .map_err(|e| format!("falha ao inspecionar '{}': {e}", orig_caminho.display()))?;
        if eh_reparse_ou_symlink(&orig_meta) {
            continue;
        }

        let rel_caminho = rel_dir.join(&nome);
        if orig_meta.is_dir() {
            verificar_arquivos_regulares_migrados(
                &orig_caminho,
                destino_raiz,
                &rel_caminho,
                destinos_divergentes,
            )?;
        } else if orig_meta.is_file() {
            let dest_esperado = destinos_divergentes
                .get(&rel_caminho)
                .cloned()
                .unwrap_or_else(|| destino_raiz.join(&rel_caminho));
            let dest_meta = std::fs::symlink_metadata(&dest_esperado).map_err(|e| {
                format!(
                    "arquivo '{}' ausente ou inacessível no destino '{}' após migração: {e}",
                    orig_caminho.display(),
                    dest_esperado.display()
                )
            })?;
            if eh_reparse_ou_symlink(&dest_meta) || !dest_meta.is_file() {
                return Err(format!(
                    "destino '{}' não é arquivo regular após migração",
                    dest_esperado.display()
                ));
            }
            if !arquivos_regulares_iguais(&orig_caminho, &orig_meta, &dest_esperado, &dest_meta)? {
                return Err(format!(
                    "divergência de tamanho ou SHA-256 entre '{}' e '{}'",
                    orig_caminho.display(),
                    dest_esperado.display()
                ));
            }
        }
    }
    Ok(())
}

/// Mescla o `trabalho` antigo em `destino_raiz` quando o destino já tem conteúdo: copia apenas o
/// que falta, preserva arquivos divergentes em `<caminho>.antigo-<n>` e só retorna `Ok` depois de
/// conferir que todo arquivo regular da origem existe no destino com mesmo tamanho e SHA-256.
fn mesclar_trabalho_antigo_sem_sobrescrever(
    origem_raiz: &Path,
    destino_raiz: &Path,
) -> Result<(), String> {
    let mut destinos_divergentes: HashMap<PathBuf, PathBuf> = HashMap::new();
    mesclar_dir_sem_sobrescrever(
        origem_raiz,
        destino_raiz,
        Path::new(""),
        &mut destinos_divergentes,
    )?;
    verificar_arquivos_regulares_migrados(
        origem_raiz,
        destino_raiz,
        Path::new(""),
        &destinos_divergentes,
    )
}

fn hash8_sha256_texto(texto: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(texto.as_bytes());
    let digest = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Junta um caminho relativo (com `/` ou `\`) a `base` recusando qualquer tentativa de escape.
///
/// Recusa vazio, caminho absoluto ou UNC, letra de unidade (`C:...` ou `:`), byte nulo,
/// segmentos vazios e segmentos `.` ou `..`.
pub fn juntar_seguro(base: &Path, relativo: &str) -> Result<PathBuf, String> {
    if relativo.is_empty() {
        return Err("caminho relativo vazio".into());
    }
    if relativo.contains('\0') {
        return Err("caminho relativo contém byte nulo".into());
    }
    if relativo.starts_with('/') || relativo.starts_with('\\') {
        return Err(format!("caminho absoluto recusado: '{relativo}'"));
    }

    let bytes = relativo.as_bytes();
    if (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || relativo.contains(':')
    {
        return Err(format!("letra de unidade ou ':' recusada: '{relativo}'"));
    }

    let mut resultado = base.to_path_buf();
    for segmento in relativo.split(['/', '\\']) {
        if segmento.is_empty() {
            return Err(format!("segmento vazio em caminho relativo: '{relativo}'"));
        }
        if segmento == "." || segmento == ".." {
            return Err(format!("segmento '{segmento}' recusado em '{relativo}'"));
        }
        resultado.push(segmento);
    }

    Ok(resultado)
}

static CONTADOR_TEMP_CWD: AtomicU64 = AtomicU64::new(1);

const NOMES_DISPOSITIVO_WINDOWS: [&str; 24] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
    "LPT8", "LPT9",
];

fn eh_nome_dispositivo_windows(componente: &str) -> bool {
    let base = componente.split('.').next().unwrap_or(componente);
    NOMES_DISPOSITIVO_WINDOWS
        .iter()
        .any(|reservado| base.eq_ignore_ascii_case(reservado))
}

fn validar_caminho_relativo_cwd(caminho: &str) -> Result<Vec<&str>, String> {
    if caminho.is_empty() {
        return Err("caminho relativo vazio".into());
    }
    if caminho.chars().any(|c| c.is_control()) {
        return Err(format!(
            "caminho relativo contém caractere de controle: '{caminho}'"
        ));
    }
    if caminho.starts_with('/') {
        return Err(format!("caminho absoluto recusado: '{caminho}'"));
    }
    if caminho.contains('\\') {
        return Err(format!("separador '\\' recusado em '{caminho}'"));
    }
    if caminho.contains(':') {
        return Err(format!("caractere ':' recusado em '{caminho}'"));
    }

    let mut componentes = Vec::new();
    for componente in caminho.split('/') {
        if componente.is_empty() {
            return Err(format!("componente vazio em caminho relativo: '{caminho}'"));
        }
        if componente == "." || componente == ".." {
            return Err(format!("componente '{componente}' recusado em '{caminho}'"));
        }
        if componente.ends_with('.') || componente.ends_with(' ') {
            return Err(format!(
                "sufixo de ponto ou espaço recusado em '{componente}'"
            ));
        }
        if eh_nome_dispositivo_windows(componente) {
            return Err(format!(
                "nome de dispositivo Windows recusado: '{componente}'"
            ));
        }
        componentes.push(componente);
    }

    Ok(componentes)
}

#[cfg(windows)]
mod os_impl {
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io::ErrorKind;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Component, Path, PathBuf};

    use windows::core::{BOOL, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DISK_FULL,
        ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HLOCAL,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W,
        NO_MULTIPLE_TRUSTEE, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
        TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    use windows::Win32::Security::{
        AclSizeInformation, CheckTokenMembership, CreateWellKnownSid, EqualSid, GetAce,
        GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetTokenInformation, IsValidSid, TokenGroups, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED, TOKEN_GROUPS,
        TOKEN_QUERY, TOKEN_USER, WELL_KNOWN_SID_TYPE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateDirectoryW, GetFileAttributesW, GetFileInformationByHandle, GetFileType,
        GetFinalPathNameByHandleW, SetFileAttributesW, SetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_HIDDEN,
        FILE_DISPOSITION_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_WRITE,
        FILE_NAME_NORMALIZED, FILE_RENAME_INFO, FILE_TYPE_DISK, FileDispositionInfo,
        FileRenameInfo, GETFINALPATHNAMEBYHANDLE_FLAGS, INVALID_FILE_ATTRIBUTES, VOLUME_NAME_DOS,
    };
    use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
    use windows::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// `WinBase.h`: abre o próprio reparse point sem seguir o alvo.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    /// `WinBase.h`: necessário para abrir handle de diretório via `CreateFileW`.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    /// `winnt.h`: entrada possui atributo de diretório.
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    /// `winnt.h`: entrada é um reparse point (symlink, junction etc.).
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    /// `winnt.h`: permite leitores concorrentes enquanto a guarda está aberta.
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    /// `winnt.h`: permite criação/substituição de filhos no diretório guardado (sem `FILE_SHARE_DELETE`).
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    /// `winnt.h`: acesso mínimo para consultar atributos e metadados do handle.
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    /// `winnt.h`: listar o diretório. Com apenas `FILE_READ_ATTRIBUTES` o NTFS não confronta o
    /// compartilhamento do handle com um `DELETE`/renomeação; este acesso faz a guarda valer.
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = HANDLE::default();
            }
        }
    }

    struct LocalMemGuard(HLOCAL);

    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = LocalFree(Some(self.0));
                }
                self.0 = HLOCAL::default();
            }
        }
    }

    struct UsuarioAtual {
        user_buf: Vec<u8>,
        sid_texto: String,
        eh_admin: bool,
    }

    impl UsuarioAtual {
        fn sid(&self) -> PSID {
            unsafe { (*(self.user_buf.as_ptr() as *const TOKEN_USER)).User.Sid }
        }
    }

    fn caminho_para_utf16_nulo(p: &Path) -> Result<Vec<u16>, String> {
        let mut v: Vec<u16> = p.as_os_str().encode_wide().collect();
        if v.contains(&0) {
            return Err(format!("caminho contém byte nulo: '{}'", p.display()));
        }
        v.push(0);
        Ok(v)
    }

    fn para_utf16_nulo(s: &str) -> Result<Vec<u16>, String> {
        if s.contains('\0') {
            return Err("string contém byte nulo inesperado".into());
        }
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        Ok(v)
    }

    fn sid_para_texto(sid: PSID) -> Result<String, String> {
        let mut pwstr = PWSTR::null();
        unsafe {
            ConvertSidToStringSidW(sid, &mut pwstr)
                .map_err(|e| format!("ConvertSidToStringSidW falhou: {e}"))?;
        }
        let _guard = LocalMemGuard(HLOCAL(pwstr.0.cast()));
        unsafe {
            pwstr
                .to_string()
                .map_err(|e| format!("SID em UTF-16 inválido: {e}"))
        }
    }

    fn criar_sid_conhecido(tipo: WELL_KNOWN_SID_TYPE) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = buf.len() as u32;
        unsafe {
            CreateWellKnownSid(
                tipo,
                None,
                Some(PSID(buf.as_mut_ptr().cast())),
                &mut size,
            )
        }
        .map_err(|e| format!("CreateWellKnownSid falhou: {e}"))?;
        Ok(buf)
    }

    fn ler_token_info(
        token: HANDLE,
        classe: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
    ) -> Result<Vec<u8>, String> {
        let mut necessario = 0u32;
        let res = unsafe { GetTokenInformation(token, classe, None, 0, &mut necessario) };
        if let Err(err) = res {
            if err.code() != HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
                return Err(format!("GetTokenInformation(tamanho) falhou: {err}"));
            }
        }
        if necessario == 0 {
            return Err("GetTokenInformation retornou tamanho zero".into());
        }
        let mut buf = vec![0u8; necessario as usize];
        unsafe {
            GetTokenInformation(
                token,
                classe,
                Some(buf.as_mut_ptr().cast()),
                necessario,
                &mut necessario,
            )
        }
        .map_err(|e| format!("GetTokenInformation falhou: {e}"))?;
        Ok(buf)
    }

    fn usuario_eh_membro_administradores(token: HANDLE, admins_sid: PSID) -> Result<bool, String> {
        let mut membro = BOOL::default();
        if unsafe { CheckTokenMembership(None, admins_sid, &mut membro) }.is_ok()
            && membro.as_bool()
        {
            return Ok(true);
        }
        // Em UAC filtrado (processo não elevado de usuário admin), Administradores aparece em
        // TokenGroups como deny-only; usuário padrão não possui o SID em TokenGroups.
        let groups_buf = ler_token_info(token, TokenGroups)?;
        let groups = unsafe { &*(groups_buf.as_ptr() as *const TOKEN_GROUPS) };
        let slice = unsafe {
            std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
        };
        Ok(slice
            .iter()
            .any(|g| unsafe { EqualSid(g.Sid, admins_sid) }.is_ok()))
    }

    fn obter_usuario_atual() -> Result<UsuarioAtual, String> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|e| format!("OpenProcessToken falhou: {e}"))?;
        let _token_guard = HandleGuard(token);

        let user_buf = ler_token_info(token, TokenUser)?;
        let user_sid = unsafe { (*(user_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let sid_texto = sid_para_texto(user_sid)?;

        let mut admins_buf = criar_sid_conhecido(WinBuiltinAdministratorsSid)?;
        let admins_sid = PSID(admins_buf.as_mut_ptr().cast());
        let eh_admin = usuario_eh_membro_administradores(token, admins_sid)?;

        Ok(UsuarioAtual {
            user_buf,
            sid_texto,
            eh_admin,
        })
    }

    fn unidade_do_sistema() -> PathBuf {
        let mut buf = vec![0u16; 260];
        let len = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
        let win_dir = if len > 0 && len < buf.len() {
            Some(PathBuf::from(OsString::from_wide(&buf[..len])))
        } else if len >= buf.len() {
            let mut maior = vec![0u16; len + 1];
            let len2 = unsafe { GetWindowsDirectoryW(Some(&mut maior)) } as usize;
            if len2 > 0 && len2 < maior.len() {
                Some(PathBuf::from(OsString::from_wide(&maior[..len2])))
            } else {
                None
            }
        } else {
            None
        };

        if let Some(dir) = win_dir {
            if let Some(Component::Prefix(prefixo)) = dir.components().next() {
                let mut raiz = PathBuf::from(prefixo.as_os_str());
                raiz.push(std::path::MAIN_SEPARATOR_STR);
                return raiz;
            }
        }

        if let Some(drive) = std::env::var_os("SystemDrive") {
            let s = drive.to_string_lossy();
            let limpo = s.trim_end_matches(['\\', '/']);
            if !limpo.is_empty() {
                return PathBuf::from(format!("{limpo}\\"));
            }
        }

        PathBuf::from(r"C:\")
    }

    pub fn calcular_base_do_usuario(_dados: &Path) -> Result<PathBuf, String> {
        let usuario = obter_usuario_atual()?;
        let hash8 = super::hash8_sha256_texto(&usuario.sid_texto);
        Ok(unidade_do_sistema().join(format!("HaxysFlow-{hash8}")))
    }

    const WIN32_ERROR_HANDLE_DISK_FULL: u32 = 39;

    fn extrair_unidade(caminho: &Path) -> String {
        use std::path::Prefix;
        match caminho.components().next() {
            Some(Component::Prefix(pref)) => match pref.kind() {
                Prefix::Disk(letra) | Prefix::VerbatimDisk(letra) => {
                    format!("{}:\\", (letra as char).to_ascii_uppercase())
                }
                _ => {
                    let s = pref.as_os_str().to_string_lossy();
                    if s.ends_with('\\') {
                        s.into_owned()
                    } else {
                        format!("{s}\\")
                    }
                }
            },
            _ => caminho
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| caminho.display().to_string()),
        }
    }

    pub(super) fn msg_pasta_outro_usuario(
        base: &Path,
        dono_sid: Option<&str>,
        detalhe: &str,
    ) -> String {
        match dono_sid {
            Some(sid) => format!(
                "A pasta '{}' pertence a outro usuário ({sid}) e não pode ser usada pelo Haxys Flow. Remova ou renomeie a pasta com um administrador e tente novamente.",
                base.display()
            ),
            None => format!(
                "Não foi possível acessar a pasta '{}': ela pertence a outro usuário ou está sem permissão de acesso ({detalhe}).",
                base.display()
            ),
        }
    }

    pub(super) fn msg_sem_permissao_criar_base(base: &Path, detalhe: &str) -> String {
        let unidade = extrair_unidade(base);
        format!(
            "Sem permissão para criar em {unidade} (pasta '{}'). Execute como administrador ou libere permissão de escrita em {unidade} ({detalhe}).",
            base.display()
        )
    }

    pub(super) fn msg_disco_cheio_base(base: &Path, detalhe: &str) -> String {
        let unidade = extrair_unidade(base);
        format!(
            "Disco cheio em {unidade} ao preparar a pasta '{}'. Libere espaço em disco e tente novamente ({detalhe}).",
            base.display()
        )
    }

    pub(super) fn traduzir_erro_win32_criacao_base(
        base: &Path,
        codigo_win32: u32,
        detalhe: &str,
    ) -> String {
        if codigo_win32 == ERROR_ACCESS_DENIED.0 {
            msg_sem_permissao_criar_base(base, detalhe)
        } else if codigo_win32 == ERROR_DISK_FULL.0 || codigo_win32 == WIN32_ERROR_HANDLE_DISK_FULL
        {
            msg_disco_cheio_base(base, detalhe)
        } else {
            format!("falha ao criar pasta base '{}': {detalhe}", base.display())
        }
    }

    fn traduzir_erro_hresult_criacao_base(base: &Path, code: HRESULT, detalhe: &str) -> String {
        if code == HRESULT::from_win32(ERROR_ACCESS_DENIED.0) {
            traduzir_erro_win32_criacao_base(base, ERROR_ACCESS_DENIED.0, detalhe)
        } else if code == HRESULT::from_win32(ERROR_DISK_FULL.0) {
            traduzir_erro_win32_criacao_base(base, ERROR_DISK_FULL.0, detalhe)
        } else if code == HRESULT::from_win32(WIN32_ERROR_HANDLE_DISK_FULL) {
            traduzir_erro_win32_criacao_base(base, WIN32_ERROR_HANDLE_DISK_FULL, detalhe)
        } else {
            format!("falha ao criar pasta base '{}': {detalhe}", base.display())
        }
    }

    fn traduzir_erro_io_base(base: &Path, err: &std::io::Error, existente: bool) -> String {
        let detalhe = err.to_string();
        if let Some(codigo) = err.raw_os_error().map(|c| c as u32) {
            if codigo == ERROR_DISK_FULL.0 || codigo == WIN32_ERROR_HANDLE_DISK_FULL {
                return msg_disco_cheio_base(base, &detalhe);
            }
            if codigo == ERROR_ACCESS_DENIED.0 {
                return if existente {
                    msg_pasta_outro_usuario(base, None, &detalhe)
                } else {
                    msg_sem_permissao_criar_base(base, &detalhe)
                };
            }
        }
        if err.kind() == ErrorKind::PermissionDenied {
            return if existente {
                msg_pasta_outro_usuario(base, None, &detalhe)
            } else {
                msg_sem_permissao_criar_base(base, &detalhe)
            };
        }
        if existente {
            format!("falha ao abrir pasta base '{}': {detalhe}", base.display())
        } else {
            format!(
                "falha ao preparar pasta base '{}': {detalhe}",
                base.display()
            )
        }
    }

    pub fn preparar_base_segura(base: &Path) -> Result<(), String> {
        match std::fs::symlink_metadata(base) {
            Ok(_) => validar_base_existente(base),
            Err(e) if e.kind() == ErrorKind::NotFound => criar_base_protegida(base),
            Err(e) => Err(traduzir_erro_io_base(base, &e, false)),
        }
    }

    fn criar_base_protegida(base: &Path) -> Result<(), String> {
        if let Some(pai) = base.parent() {
            if !pai.as_os_str().is_empty() {
                std::fs::create_dir_all(pai)
                    .map_err(|e| traduzir_erro_io_base(base, &e, false))?;
            }
        }

        let usuario = obter_usuario_atual()?;
        let mut system_buf = criar_sid_conhecido(WinLocalSystemSid)?;
        let system_sid = PSID(system_buf.as_mut_ptr().cast());
        let base_w = caminho_para_utf16_nulo(base)?;

        // Cria já com DACL protegida no SecurityDescriptor para evitar janela entre criação e ACL.
        let sddl = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{})", usuario.sid_texto);
        let sddl_w = para_utf16_nulo(&sddl)?;
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| format!("falha ao montar descritor de segurança da base: {e}"))?;
        let _sd_guard = LocalMemGuard(HLOCAL(sd.0));

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };

        let ja_existe = HRESULT::from_win32(ERROR_ALREADY_EXISTS.0);
        match unsafe { CreateDirectoryW(PCWSTR(base_w.as_ptr()), Some(&sa as *const _)) } {
            Ok(()) => {}
            Err(e) if e.code() == ja_existe => return validar_base_existente(base),
            Err(e) => {
                return Err(traduzir_erro_hresult_criacao_base(
                    base,
                    e.code(),
                    &e.to_string(),
                ));
            }
        }

        let entries = [
            EXPLICIT_ACCESS_W {
                grfAccessPermissions: FILE_ALL_ACCESS.0,
                grfAccessMode: SET_ACCESS,
                grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_USER,
                    ptstrName: PWSTR(usuario.sid().0.cast()),
                },
            },
            EXPLICIT_ACCESS_W {
                grfAccessPermissions: FILE_ALL_ACCESS.0,
                grfAccessMode: SET_ACCESS,
                grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                    ptstrName: PWSTR(system_sid.0.cast()),
                },
            },
        ];

        let mut nova_dacl: *mut ACL = std::ptr::null_mut();
        let err_acl = unsafe { SetEntriesInAclW(Some(entries.as_slice()), None, &mut nova_dacl) };
        if err_acl != ERROR_SUCCESS {
            return Err(format!(
                "SetEntriesInAclW falhou para '{}': {:?}",
                base.display(),
                err_acl
            ));
        }
        let _acl_guard = LocalMemGuard(HLOCAL(nova_dacl.cast()));

        let err_sec = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(base_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(nova_dacl.cast_const()),
                None,
            )
        };
        if err_sec != ERROR_SUCCESS {
            return Err(traduzir_erro_win32_criacao_base(
                base,
                err_sec.0,
                &format!("SetNamedSecurityInfoW: {err_sec:?}"),
            ));
        }

        let attrs = unsafe { GetFileAttributesW(PCWSTR(base_w.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(format!(
                "GetFileAttributesW falhou para '{}': {}",
                base.display(),
                std::io::Error::last_os_error()
            ));
        }
        unsafe {
            SetFileAttributesW(
                PCWSTR(base_w.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(attrs | FILE_ATTRIBUTE_HIDDEN.0),
            )
        }
        .map_err(|e| traduzir_erro_hresult_criacao_base(base, e.code(), &e.to_string()))?;

        Ok(())
    }

    fn validar_base_existente(base: &Path) -> Result<(), String> {
        let _guarda = abrir_diretorio_guarda_base(base)?;
        let base_w = caminho_para_utf16_nulo(base)?;

        let mut owner_sid = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let err = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(base_w.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner_sid as *mut _),
                None,
                Some(&mut dacl as *mut _),
                None,
                &mut sd,
            )
        };
        if err == ERROR_ACCESS_DENIED {
            return Err(msg_pasta_outro_usuario(
                base,
                None,
                &format!("GetNamedSecurityInfoW: {err:?}"),
            ));
        }
        if err != ERROR_SUCCESS {
            return Err(format!(
                "GetNamedSecurityInfoW falhou para '{}': {:?}",
                base.display(),
                err
            ));
        }
        let _sd_guard = LocalMemGuard(HLOCAL(sd.0));

        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }.map_err(|e| {
            format!(
                "GetSecurityDescriptorControl falhou para '{}': {e}",
                base.display()
            )
        })?;

        let mut dacl_presente = BOOL::default();
        let mut dacl_padrao = BOOL::default();
        let mut dacl_sd: *mut ACL = std::ptr::null_mut();
        unsafe {
            GetSecurityDescriptorDacl(sd, &mut dacl_presente, &mut dacl_sd, &mut dacl_padrao)
        }
        .map_err(|e| {
            format!(
                "GetSecurityDescriptorDacl falhou para '{}': {e}",
                base.display()
            )
        })?;
        if !dacl_presente.as_bool() || dacl_sd.is_null() {
            return Err(format!(
                "pasta base '{}' possui DACL ausente ou nula",
                base.display()
            ));
        }

        let usuario = obter_usuario_atual()?;
        let mut admins_buf = criar_sid_conhecido(WinBuiltinAdministratorsSid)?;
        let admins_sid = PSID(admins_buf.as_mut_ptr().cast());
        let mut system_buf = criar_sid_conhecido(WinLocalSystemSid)?;
        let system_sid = PSID(system_buf.as_mut_ptr().cast());

        validar_seguranca_descritor(
            base,
            owner_sid,
            control,
            dacl_sd,
            usuario.sid(),
            admins_sid,
            system_sid,
            usuario.eh_admin,
        )
    }

    pub(super) fn validar_seguranca_descritor(
        base: &Path,
        owner_sid: PSID,
        control: u16,
        dacl: *const ACL,
        user_sid: PSID,
        admins_sid: PSID,
        system_sid: PSID,
        eh_admin: bool,
    ) -> Result<(), String> {
        if owner_sid.is_invalid() || !unsafe { IsValidSid(owner_sid) }.as_bool() {
            return Err(format!(
                "pasta base '{}' possui SID de dono inválido",
                base.display()
            ));
        }

        let dono_usuario = unsafe { EqualSid(owner_sid, user_sid) }.is_ok();
        let dono_admin = eh_admin && unsafe { EqualSid(owner_sid, admins_sid) }.is_ok();
        if !dono_usuario && !dono_admin {
            let dono_texto = sid_para_texto(owner_sid).unwrap_or_else(|_| "<desconhecido>".into());
            return Err(msg_pasta_outro_usuario(base, Some(&dono_texto), ""));
        }

        if (control & SE_DACL_PROTECTED.0) == 0 {
            return Err(format!(
                "DACL da pasta base '{}' não está protegida contra herança",
                base.display()
            ));
        }
        if dacl.is_null() {
            return Err(format!(
                "pasta base '{}' possui DACL nula",
                base.display()
            ));
        }

        let mut size_info = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                dacl,
                (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .map_err(|e| {
            format!(
                "GetAclInformation falhou para '{}': {e}",
                base.display()
            )
        })?;

        for idx in 0..size_info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl, idx, &mut ace_ptr) }.map_err(|e| {
                format!("GetAce({idx}) falhou para '{}': {e}", base.display())
            })?;
            let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
                return Err(format!(
                    "pasta base '{}' contém ACE de tipo não permitido ({})",
                    base.display(),
                    header.AceType
                ));
            }
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
            if !unsafe { IsValidSid(ace_sid) }.as_bool() {
                return Err(format!(
                    "pasta base '{}' contém SID inválido na DACL",
                    base.display()
                ));
            }

            let permitido = unsafe { EqualSid(ace_sid, user_sid) }.is_ok()
                || unsafe { EqualSid(ace_sid, system_sid) }.is_ok()
                || {
                    let s = sid_para_texto(ace_sid)?;
                    s.starts_with("S-1-15-2-") || s.starts_with("S-1-5-5-")
                };
            if !permitido {
                let s = sid_para_texto(ace_sid).unwrap_or_else(|_| "<desconhecido>".into());
                return Err(format!(
                    "pasta base '{}' contém ACE de principal não permitido: {s}",
                    base.display()
                ));
            }
        }

        Ok(())
    }

    fn abrir_diretorio_guarda_base(caminho: &Path) -> Result<File, String> {
        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
            .map_err(|e| traduzir_erro_io_base(caminho, &e, true))?;
        validar_handle_diretorio_guarda(caminho, dir)
    }

    pub fn abrir_diretorio_guarda(caminho: &Path) -> Result<File, String> {
        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))?;
        validar_handle_diretorio_guarda(caminho, dir)
    }

    fn validar_handle_diretorio_guarda(caminho: &Path, dir: File) -> Result<File, String> {

        let meta = dir
            .metadata()
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        let attrs = meta.file_attributes();

        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado no caminho '{}'",
                caminho.display()
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || !meta.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        Ok(dir)
    }

    pub fn caminho_final_do_handle(arquivo: &File, contexto: &Path) -> Result<PathBuf, String> {
        let handle = HANDLE(arquivo.as_raw_handle());
        let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0);
        let mut buf = vec![0u16; 260];
        let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) };
        if len == 0 {
            return Err(format!(
                "GetFinalPathNameByHandleW falhou para '{}': {}",
                contexto.display(),
                std::io::Error::last_os_error()
            ));
        }
        let len_usize = len as usize;
        let slice = if len_usize >= buf.len() {
            buf.resize(len_usize + 1, 0);
            let len2 = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) };
            if len2 == 0 || (len2 as usize) >= buf.len() {
                return Err(format!(
                    "GetFinalPathNameByHandleW falhou ao redimensionar para '{}': {}",
                    contexto.display(),
                    std::io::Error::last_os_error()
                ));
            }
            &buf[..len2 as usize]
        } else {
            &buf[..len_usize]
        };
        Ok(PathBuf::from(OsString::from_wide(slice)))
    }

    fn componente_igual(a: Component<'_>, b: Component<'_>) -> bool {
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => {
                pa.as_os_str().to_string_lossy().to_lowercase()
                    == pb.as_os_str().to_string_lossy().to_lowercase()
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(na), Component::Normal(nb)) => {
                na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
            }
            _ => false,
        }
    }

    pub fn caminhos_iguais(a: &Path, b: &Path) -> bool {
        let ca: Vec<_> = a.components().collect();
        let cb: Vec<_> = b.components().collect();
        ca.len() == cb.len()
            && ca
                .into_iter()
                .zip(cb)
                .all(|(x, y)| componente_igual(x, y))
    }

    pub fn caminho_eh_descendente(filho: &Path, raiz: &Path) -> bool {
        let cf: Vec<_> = filho.components().collect();
        let cr: Vec<_> = raiz.components().collect();
        cf.len() > cr.len()
            && cf
                .into_iter()
                .zip(cr)
                .all(|(x, y)| componente_igual(x, y))
    }

    pub fn conferir_diretorio_igual(
        dir: &File,
        esperado_final: &Path,
        contexto: &Path,
    ) -> Result<(), String> {
        let atual_final = caminho_final_do_handle(dir, contexto)?;
        if !caminhos_iguais(&atual_final, esperado_final) {
            return Err(format!(
                "diretório '{}' resolveu fora da raiz esperada ('{}' != '{}')",
                contexto.display(),
                atual_final.display(),
                esperado_final.display()
            ));
        }
        Ok(())
    }

    pub fn conferir_diretorio_sob_raiz(
        dir: &File,
        raiz_final: &Path,
        contexto: &Path,
    ) -> Result<PathBuf, String> {
        let atual_final = caminho_final_do_handle(dir, contexto)?;
        if !caminho_eh_descendente(&atual_final, raiz_final) {
            return Err(format!(
                "diretório '{}' resolveu fora da raiz '{}' ('{}')",
                contexto.display(),
                raiz_final.display(),
                atual_final.display()
            ));
        }
        Ok(atual_final)
    }

    pub fn conferir_handle_sob_raiz(
        arquivo: &File,
        raiz_final: &Path,
        pai_final: &Path,
        contexto: &Path,
    ) -> Result<PathBuf, String> {
        let arquivo_final = caminho_final_do_handle(arquivo, contexto)?;
        let pai_ok = arquivo_final
            .parent()
            .is_some_and(|p| caminhos_iguais(p, pai_final));
        if !caminho_eh_descendente(&arquivo_final, raiz_final) || !pai_ok {
            return Err(format!(
                "handle '{}' resolveu fora da raiz segura ('{}' fora de '{}')",
                contexto.display(),
                arquivo_final.display(),
                raiz_final.display()
            ));
        }
        Ok(arquivo_final)
    }

    pub fn abrir_folha_leitura(
        caminho: &Path,
        raiz_final: &Path,
        pai_final: &Path,
    ) -> Result<File, String> {
        let arquivo = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(caminho)
            .map_err(|e| {
                format!(
                    "falha ao abrir arquivo '{}' para leitura: {e}",
                    caminho.display()
                )
            })?;

        verificar_arquivo_regular_no_handle(&arquivo, caminho)?;
        conferir_handle_sob_raiz(&arquivo, raiz_final, pai_final, caminho)?;
        Ok(arquivo)
    }

    pub fn criar_temporario_exclusivo(caminho: &Path) -> std::io::Result<File> {
        // Inclui DELETE e FILE_READ_ATTRIBUTES para inspecionar e renomear diretamente pelo handle.
        OpenOptions::new()
            .access_mode(FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES | DELETE.0)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(caminho)
    }

    pub fn inspecionar_folha_se_existir_sob_raiz(
        caminho: &Path,
        raiz_final: &Path,
        pai_final: &Path,
    ) -> Result<(), String> {
        let arquivo = match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "falha ao inspecionar folha '{}': {e}",
                    caminho.display()
                ));
            }
        };

        verificar_arquivo_regular_no_handle(&arquivo, caminho)?;
        conferir_handle_sob_raiz(&arquivo, raiz_final, pai_final, caminho)?;
        Ok(())
    }

    pub fn descartar_temporario(arquivo: File, _caminho: &Path) {
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        let handle = HANDLE(arquivo.as_raw_handle());
        unsafe {
            let _ = SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            );
        }
        drop(arquivo);
    }

    pub fn renomear_pelo_handle(
        arquivo: &File,
        _caminho_temp: &Path,
        pai_final: &Path,
        destino_caminho: &Path,
    ) -> Result<(), String> {
        let nome_folha = destino_caminho.file_name().ok_or_else(|| {
            format!(
                "destino sem nome de arquivo: '{}'",
                destino_caminho.display()
            )
        })?;
        let destino_final = pai_final.join(nome_folha);
        let destino_w: Vec<u16> = destino_final.as_os_str().encode_wide().collect();
        if destino_w.is_empty() || destino_w.contains(&0) {
            return Err(format!(
                "caminho final inválido para renomeação: '{}'",
                destino_final.display()
            ));
        }

        let nome_bytes = destino_w
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "caminho final excede limite de FileRenameInfo".to_string())?;

        let header_size = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let total_bytes = (header_size + destino_w.len() * 2 + 2)
            .max(std::mem::size_of::<FILE_RENAME_INFO>());
        let mut buffer = vec![0u64; (total_bytes + 7) / 8];

        unsafe {
            let info = &mut *(buffer.as_mut_ptr() as *mut FILE_RENAME_INFO);
            info.Anonymous.ReplaceIfExists = true;
            info.RootDirectory = HANDLE::default();
            info.FileNameLength = nome_bytes;
            let dst =
                std::slice::from_raw_parts_mut(info.FileName.as_mut_ptr(), destino_w.len() + 1);
            dst[..destino_w.len()].copy_from_slice(&destino_w);
            dst[destino_w.len()] = 0;

            let handle = HANDLE(arquivo.as_raw_handle());
            SetFileInformationByHandle(
                handle,
                FileRenameInfo,
                buffer.as_ptr().cast(),
                total_bytes as u32,
            )
            .map_err(|e| {
                format!(
                    "falha ao renomear pelo handle para '{}': {e}",
                    destino_caminho.display()
                )
            })?;
        }
        Ok(())
    }

    pub fn verificar_arquivo_regular_no_handle(
        arquivo: &File,
        caminho: &Path,
    ) -> Result<(), String> {
        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        let attrs_meta = meta.file_attributes();

        if (attrs_meta & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("reparse point recusado em '{}'", caminho.display()));
        }
        if (attrs_meta & FILE_ATTRIBUTE_DIRECTORY) != 0 || !meta.is_file() {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }

        let handle = HANDLE(arquivo.as_raw_handle());
        let tipo = unsafe { GetFileType(handle) };
        if tipo != FILE_TYPE_DISK {
            return Err(format!(
                "folha '{}' não é arquivo em disco",
                caminho.display()
            ));
        }

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|e| {
            format!(
                "falha ao consultar informações de handle de '{}': {e}",
                caminho.display()
            )
        })?;

        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!("reparse point recusado em '{}'", caminho.display()));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }
        if info.nNumberOfLinks > 1 {
            return Err(format!(
                "arquivo '{}' possui múltiplos hard links ({})",
                caminho.display(),
                info.nNumberOfLinks
            ));
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod os_impl {
    use std::fs::{File, OpenOptions};
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    pub fn calcular_base_do_usuario(dados: &Path) -> Result<PathBuf, String> {
        Ok(dados.to_path_buf())
    }

    pub fn preparar_base_segura(base: &Path) -> Result<(), String> {
        match std::fs::symlink_metadata(base) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("symlink recusado na base '{}'", base.display()));
                }
                if !meta.file_type().is_dir() {
                    return Err(format!("base '{}' não é um diretório", base.display()));
                }
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => std::fs::create_dir_all(base)
                .map_err(|err| format!("falha ao criar base '{}': {err}", base.display())),
            Err(e) => Err(format!(
                "falha ao inspecionar base '{}': {e}",
                base.display()
            )),
        }
    }

    pub fn abrir_diretorio_guarda(caminho: &Path) -> Result<File, String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "symlink recusado no caminho '{}'",
                caminho.display()
            ));
        }
        if !meta.file_type().is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        let dir = File::open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))?;
        let meta_handle = dir
            .metadata()
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        if !meta_handle.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }
        Ok(dir)
    }

    pub fn caminho_final_do_handle(_arquivo: &File, caminho: &Path) -> Result<PathBuf, String> {
        caminho
            .canonicalize()
            .map_err(|e| format!("falha ao canonicalizar '{}': {e}", caminho.display()))
    }

    pub fn conferir_diretorio_igual(
        _dir: &File,
        esperado_final: &Path,
        contexto: &Path,
    ) -> Result<(), String> {
        let atual = contexto
            .canonicalize()
            .map_err(|e| format!("falha ao canonicalizar '{}': {e}", contexto.display()))?;
        if atual != esperado_final {
            return Err(format!(
                "diretório '{}' resolveu fora da raiz esperada",
                contexto.display()
            ));
        }
        Ok(())
    }

    pub fn conferir_diretorio_sob_raiz(
        _dir: &File,
        raiz_final: &Path,
        contexto: &Path,
    ) -> Result<PathBuf, String> {
        let atual = contexto
            .canonicalize()
            .map_err(|e| format!("falha ao canonicalizar '{}': {e}", contexto.display()))?;
        if !atual.starts_with(raiz_final) || atual == raiz_final {
            return Err(format!(
                "diretório '{}' resolveu fora da raiz '{}'",
                contexto.display(),
                raiz_final.display()
            ));
        }
        Ok(atual)
    }

    pub fn conferir_handle_sob_raiz(
        _arquivo: &File,
        _raiz_final: &Path,
        _pai_final: &Path,
        caminho: &Path,
    ) -> Result<PathBuf, String> {
        Ok(caminho.to_path_buf())
    }

    pub fn abrir_folha_leitura(
        caminho: &Path,
        _raiz_final: &Path,
        _pai_final: &Path,
    ) -> Result<File, String> {
        inspecionar_folha_existente(caminho)?;
        let arquivo = File::open(caminho).map_err(|e| {
            format!(
                "falha ao abrir arquivo '{}' para leitura: {e}",
                caminho.display()
            )
        })?;
        verificar_arquivo_regular_no_handle(&arquivo, caminho)?;
        Ok(arquivo)
    }

    pub fn criar_temporario_exclusivo(caminho: &Path) -> std::io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(caminho)
    }

    pub fn inspecionar_folha_se_existir_sob_raiz(
        caminho: &Path,
        _raiz_final: &Path,
        _pai_final: &Path,
    ) -> Result<(), String> {
        match std::fs::symlink_metadata(caminho) {
            Ok(_) => inspecionar_folha_existente(caminho),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "falha ao inspecionar folha '{}': {e}",
                caminho.display()
            )),
        }
    }

    pub fn descartar_temporario(arquivo: File, caminho: &Path) {
        drop(arquivo);
        let _ = std::fs::remove_file(caminho);
    }

    pub fn renomear_pelo_handle(
        _arquivo: &File,
        caminho_temp: &Path,
        _pai_final: &Path,
        destino_caminho: &Path,
    ) -> Result<(), String> {
        std::fs::rename(caminho_temp, destino_caminho).map_err(|e| {
            format!(
                "falha ao renomear '{}' para '{}': {e}",
                caminho_temp.display(),
                destino_caminho.display()
            )
        })
    }

    fn inspecionar_folha_existente(caminho: &Path) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(caminho)
            .map_err(|e| format!("falha ao inspecionar folha '{}': {e}", caminho.display()))?;
        verificar_metadata_regular(&meta, caminho)
    }

    pub fn verificar_arquivo_regular_no_handle(
        arquivo: &File,
        caminho: &Path,
    ) -> Result<(), String> {
        let meta = arquivo
            .metadata()
            .map_err(|e| format!("falha ao obter metadados de '{}': {e}", caminho.display()))?;
        verificar_metadata_regular(&meta, caminho)
    }

    fn verificar_metadata_regular(meta: &std::fs::Metadata, caminho: &Path) -> Result<(), String> {
        if meta.file_type().is_symlink() {
            return Err(format!("symlink recusado em '{}'", caminho.display()));
        }
        if !meta.file_type().is_file() {
            return Err(format!(
                "folha '{}' não é arquivo regular",
                caminho.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Err(format!(
                    "arquivo '{}' possui múltiplos hard links ({})",
                    caminho.display(),
                    meta.nlink()
                ));
            }
        }
        Ok(())
    }
}

fn abrir_ou_criar_base_trabalho(base_trabalho: &Path) -> Result<File, String> {
    if base_trabalho.as_os_str().is_empty() {
        return Err("pasta base de trabalho vazia".into());
    }
    match std::fs::symlink_metadata(base_trabalho) {
        Ok(_) => os_impl::abrir_diretorio_guarda(base_trabalho),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Err(err_criar) = std::fs::create_dir_all(base_trabalho) {
                if err_criar.kind() != ErrorKind::AlreadyExists {
                    return Err(format!(
                        "falha ao criar pasta base de trabalho '{}': {err_criar}",
                        base_trabalho.display()
                    ));
                }
            }
            os_impl::abrir_diretorio_guarda(base_trabalho)
        }
        Err(e) => Err(format!(
            "falha ao inspecionar pasta base de trabalho '{}': {e}",
            base_trabalho.display()
        )),
    }
}

fn garantir_e_abrir_subdiretorio(caminho: &Path) -> Result<File, String> {
    if let Err(e) = std::fs::create_dir(caminho) {
        if e.kind() != ErrorKind::AlreadyExists {
            return Err(format!(
                "falha ao criar diretório '{}': {e}",
                caminho.display()
            ));
        }
    }
    os_impl::abrir_diretorio_guarda(caminho)
}

fn criar_arquivo_temporario_no_pai(pai: &Path) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = CONTADOR_TEMP_CWD.fetch_add(1, Ordering::Relaxed);
        let caminho_temp = pai.join(format!(".haxys-tmp-{pid}-{seq}"));
        match os_impl::criar_temporario_exclusivo(&caminho_temp) {
            Ok(arquivo) => return Ok((caminho_temp, arquivo)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "falha ao criar arquivo temporário em '{}': {e}",
                    pai.display()
                ));
            }
        }
    }
    Err(format!(
        "não foi possível alocar arquivo temporário único em '{}'",
        pai.display()
    ))
}

/// Raiz de trabalho (`cwd`) validada a partir de `Pastas.trabalho` (ou `config` do processo)
/// sem seguir reparse points.
#[derive(Debug)]
pub struct CwdSeguro {
    base_trabalho: PathBuf,
    cwd_componentes: Vec<String>,
    raiz: PathBuf,
    raiz_final: PathBuf,
    _guardas: Vec<File>,
}

impl CwdSeguro {
    /// Abre e valida a raiz `cwd_relativo` sob `base_trabalho`, criando um componente por vez
    /// e mantendo guardas sem compartilhamento de exclusão contra substituição por reparse points.
    pub fn abrir(base_trabalho: &Path, cwd_relativo: &str) -> Result<CwdSeguro, String> {
        let componentes = validar_caminho_relativo_cwd(cwd_relativo)?;
        let mut guardas = Vec::with_capacity(1 + componentes.len());
        let base_guarda = abrir_ou_criar_base_trabalho(base_trabalho)?;
        let base_final = os_impl::caminho_final_do_handle(&base_guarda, base_trabalho)?;
        guardas.push(base_guarda);

        let mut atual = base_trabalho.to_path_buf();
        let mut cwd_componentes = Vec::with_capacity(componentes.len());
        for componente in componentes {
            atual.push(componente);
            let guarda = garantir_e_abrir_subdiretorio(&atual)?;
            os_impl::conferir_diretorio_sob_raiz(&guarda, &base_final, &atual)?;
            guardas.push(guarda);
            cwd_componentes.push(componente.to_string());
        }

        let raiz_final = os_impl::caminho_final_do_handle(
            guardas.last().expect("guarda da raiz sempre presente"),
            &atual,
        )?;

        Ok(Self {
            base_trabalho: base_trabalho.to_path_buf(),
            cwd_componentes,
            raiz: atual,
            raiz_final,
            _guardas: guardas,
        })
    }

    /// Abre e valida diretamente uma raiz absoluta confiável (como `PastasDoProcesso.config`).
    pub fn abrir_em(raiz_absoluta_confiavel: &Path) -> Result<CwdSeguro, String> {
        if raiz_absoluta_confiavel.as_os_str().is_empty()
            || !raiz_absoluta_confiavel.is_absolute()
            || raiz_absoluta_confiavel
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(format!(
                "raiz absoluta confiável inválida: '{}'",
                raiz_absoluta_confiavel.display()
            ));
        }

        let guarda = abrir_ou_criar_base_trabalho(raiz_absoluta_confiavel)?;
        let raiz_final = os_impl::caminho_final_do_handle(&guarda, raiz_absoluta_confiavel)?;

        Ok(Self {
            base_trabalho: raiz_absoluta_confiavel.to_path_buf(),
            cwd_componentes: Vec::new(),
            raiz: raiz_absoluta_confiavel.to_path_buf(),
            raiz_final,
            _guardas: vec![guarda],
        })
    }

    /// Caminho completo da raiz do `cwd` validado.
    pub fn raiz(&self) -> &Path {
        &self.raiz
    }

    /// Valida `caminho` dentro deste `cwd`, abre e guarda todos os diretórios pais
    /// (criando-os um a um se `criar_pais` for verdadeiro) e recusa folhas existentes
    /// não regulares, reparse points ou múltiplos hard links.
    pub fn proteger(&self, caminho: &str, criar_pais: bool) -> Result<CaminhoCwdSeguro, String> {
        let componentes = validar_caminho_relativo_cwd(caminho)?;
        let (pais, folha) = componentes.split_at(componentes.len() - 1);
        let folha = folha[0];

        let mut guardas = Vec::with_capacity(1 + self.cwd_componentes.len() + pais.len());
        let mut atual = self.base_trabalho.clone();
        guardas.push(os_impl::abrir_diretorio_guarda(&atual)?);

        for componente in &self.cwd_componentes {
            atual.push(componente);
            guardas.push(os_impl::abrir_diretorio_guarda(&atual)?);
        }

        os_impl::conferir_diretorio_igual(
            guardas.last().expect("guarda da raiz sempre presente"),
            &self.raiz_final,
            &atual,
        )?;

        for componente in pais {
            atual.push(componente);
            let guarda = if criar_pais {
                garantir_e_abrir_subdiretorio(&atual)?
            } else {
                os_impl::abrir_diretorio_guarda(&atual)?
            };
            os_impl::conferir_diretorio_sob_raiz(&guarda, &self.raiz_final, &atual)?;
            guardas.push(guarda);
        }

        let pai = atual.clone();
        let pai_final = os_impl::caminho_final_do_handle(
            guardas.last().expect("guarda do pai sempre presente"),
            &pai,
        )?;
        atual.push(folha);
        os_impl::inspecionar_folha_se_existir_sob_raiz(&atual, &self.raiz_final, &pai_final)?;

        Ok(CaminhoCwdSeguro {
            caminho: atual,
            pai,
            raiz_final: self.raiz_final.clone(),
            pai_final,
            _guardas: guardas,
        })
    }
}

/// Caminho de arquivo regular protegido sob um `CwdSeguro`, mantendo abertas as guardas dos pais.
#[derive(Debug)]
pub struct CaminhoCwdSeguro {
    caminho: PathBuf,
    pai: PathBuf,
    raiz_final: PathBuf,
    pai_final: PathBuf,
    _guardas: Vec<File>,
}

impl CaminhoCwdSeguro {
    /// Caminho final do arquivo protegido dentro do `cwd`.
    pub fn caminho(&self) -> &Path {
        &self.caminho
    }

    /// Abre o arquivo existente para leitura com `FILE_FLAG_OPEN_REPARSE_POINT` e verifica no
    /// handle que é arquivo regular em disco, sem reparse point, sem múltiplos hard links e sob a raiz.
    pub fn abrir_leitura(&self) -> Result<File, String> {
        os_impl::abrir_folha_leitura(&self.caminho, &self.raiz_final, &self.pai_final)
    }

    /// Grava `conteudo` criando um arquivo temporário exclusivo no diretório pai protegido e
    /// renomeando para o destino pelo handle, sem abrir um destino existente para escrita.
    pub fn gravar(&self, conteudo: &[u8]) -> Result<(), String> {
        let mut gravacao = self.iniciar_gravacao()?;
        gravacao
            .arquivo_mut()?
            .write_all(conteudo)
            .map_err(|e| format!("falha ao gravar '{}': {e}", self.caminho.display()))?;
        gravacao.concluir()
    }

    /// Inicia uma gravação em arquivo temporário dentro do diretório pai protegido e confere
    /// pelo handle (`GetFinalPathNameByHandleW`) que ele não escapou da raiz por junction.
    pub fn iniciar_gravacao(&self) -> Result<GravacaoCwdSeguro<'_>, String> {
        os_impl::inspecionar_folha_se_existir_sob_raiz(
            &self.caminho,
            &self.raiz_final,
            &self.pai_final,
        )?;
        let (caminho_temp, arquivo) = criar_arquivo_temporario_no_pai(&self.pai)?;
        if let Err(e) = os_impl::verificar_arquivo_regular_no_handle(&arquivo, &caminho_temp)
            .and_then(|()| {
                os_impl::conferir_handle_sob_raiz(
                    &arquivo,
                    &self.raiz_final,
                    &self.pai_final,
                    &caminho_temp,
                )
                .map(|_| ())
            })
        {
            os_impl::descartar_temporario(arquivo, &caminho_temp);
            return Err(e);
        }
        Ok(GravacaoCwdSeguro {
            destino: self,
            caminho_temp,
            arquivo: Some(arquivo),
            concluido: false,
        })
    }
}

/// Gravação em andamento em arquivo temporário dentro do pai protegido de `CaminhoCwdSeguro`.
pub struct GravacaoCwdSeguro<'a> {
    destino: &'a CaminhoCwdSeguro,
    caminho_temp: PathBuf,
    arquivo: Option<File>,
    concluido: bool,
}

impl GravacaoCwdSeguro<'_> {
    /// Handle gravável do arquivo temporário.
    pub fn arquivo_mut(&mut self) -> Result<&mut File, String> {
        self.arquivo
            .as_mut()
            .ok_or_else(|| "arquivo temporário já encerrado".to_string())
    }

    /// Descarrega o temporário, confere destino e handle sob a raiz e renomeia pelo handle (`FileRenameInfo`).
    pub fn concluir(mut self) -> Result<(), String> {
        let mut arquivo = self
            .arquivo
            .take()
            .ok_or_else(|| "arquivo temporário já encerrado".to_string())?;

        if let Err(e) = arquivo.flush() {
            self.arquivo = Some(arquivo);
            return Err(format!(
                "falha ao descarregar arquivo temporário '{}': {e}",
                self.caminho_temp.display()
            ));
        }

        if let Err(e) = os_impl::inspecionar_folha_se_existir_sob_raiz(
            &self.destino.caminho,
            &self.destino.raiz_final,
            &self.destino.pai_final,
        ) {
            self.arquivo = Some(arquivo);
            return Err(e);
        }

        if let Err(e) = os_impl::conferir_handle_sob_raiz(
            &arquivo,
            &self.destino.raiz_final,
            &self.destino.pai_final,
            &self.caminho_temp,
        ) {
            self.arquivo = Some(arquivo);
            return Err(e);
        }

        if let Err(e) = os_impl::renomear_pelo_handle(
            &arquivo,
            &self.caminho_temp,
            &self.destino.pai_final,
            &self.destino.caminho,
        ) {
            self.arquivo = Some(arquivo);
            return Err(e);
        }

        drop(arquivo);
        self.concluido = true;
        Ok(())
    }
}

impl Drop for GravacaoCwdSeguro<'_> {
    fn drop(&mut self) {
        if !self.concluido {
            if let Some(arquivo) = self.arquivo.take() {
                os_impl::descartar_temporario(arquivo, &self.caminho_temp);
            } else {
                let _ = std::fs::remove_file(&self.caminho_temp);
            }
        } else {
            self.arquivo.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn criar_todas_cria_arvore_completa() {
        let raiz = std::env::temp_dir().join(format!(
            "haxys_motor_pastas_teste_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&raiz);

        let pastas = Pastas::de_base(raiz.clone());
        pastas.criar_todas().expect("criar_todas deve ter sucesso");

        assert!(pastas.base.is_dir());
        assert!(pastas.dados.is_dir());
        assert!(pastas.claude.is_dir());
        assert!(pastas.terminal.is_dir());
        assert!(pastas.perfil.is_dir());
        assert!(pastas.appdata_roaming().is_dir());
        assert!(pastas.appdata_local().is_dir());
        assert!(pastas.tmp.is_dir());
        assert!(pastas.processos.is_dir());
        assert_eq!(pastas.sessoes, pastas.processos);
        assert!(pastas.sessoes.is_dir());
        assert!(pastas.trabalho.is_dir());
        assert!(pastas.plugins.is_dir());

        let _ = std::fs::remove_dir_all(&raiz);
    }

    #[test]
    fn juntar_seguro_aceita_relativos_validos() {
        let base = Path::new("base_motor");
        assert_eq!(
            juntar_seguro(base, "projects/chave/sessao.jsonl").unwrap(),
            base.join("projects").join("chave").join("sessao.jsonl")
        );
        assert_eq!(
            juntar_seguro(base, r"agencia\cliente\sub").unwrap(),
            base.join("agencia").join("cliente").join("sub")
        );
        assert_eq!(
            juntar_seguro(base, ".claude.json").unwrap(),
            base.join(".claude.json")
        );
        assert_eq!(
            juntar_seguro(base, "a..b/c.txt").unwrap(),
            base.join("a..b").join("c.txt")
        );
    }

    #[test]
    fn juntar_seguro_recusa_caminhos_inseguros() {
        let base = Path::new("base_motor");
        let invalidos = [
            "",
            "/",
            "\\",
            "/etc/passwd",
            r"\Windows\System32",
            r"\\servidor\compartilhado",
            "C:arquivo.txt",
            r"C:\arquivo.txt",
            "c:/arquivo.txt",
            "pasta/arquivo:stream",
            ".",
            "./pasta",
            "pasta/.",
            "pasta/./arquivo",
            "..",
            "../fora",
            "pasta/../fora",
            r"pasta\..\fora",
            "pasta//arquivo",
            "pasta/",
            "pasta\\",
            "a\0b",
        ];

        for caso in invalidos {
            assert!(
                juntar_seguro(base, caso).is_err(),
                "esperava erro para '{caso}'"
            );
        }
    }

    fn nova_pasta_teste(nome: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "haxys_motor_pastas_{nome}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("falha ao criar pasta temporária de teste");
        dir
    }

    #[test]
    fn cwd_seguro_caminho_valido_grava_e_le_arquivo() {
        let base = nova_pasta_teste("valido");
        let trabalho = base.join("trabalho");

        let cwd = CwdSeguro::abrir(&trabalho, "agencia/cliente").expect("deve abrir cwd válido");
        assert_eq!(cwd.raiz(), trabalho.join("agencia").join("cliente"));
        assert!(cwd.raiz().is_dir());

        let ausente = cwd
            .proteger("nao_existe/arq.txt", false)
            .expect_err("não deve criar pais quando criar_pais=false");
        assert!(!ausente.is_empty());
        assert!(!cwd.raiz().join("nao_existe").exists());

        let futuro = cwd
            .proteger("sub/notas.txt", true)
            .expect("deve proteger caminho com criação de pais");
        assert_eq!(futuro.caminho(), cwd.raiz().join("sub").join("notas.txt"));
        assert!(
            futuro.abrir_leitura().is_err(),
            "folha ausente não pode ser aberta para leitura"
        );

        futuro
            .gravar(b"conteudo inicial")
            .expect("deve gravar arquivo novo via temporário e rename");
        let mut leitura = futuro
            .abrir_leitura()
            .expect("deve abrir arquivo gravado para leitura");
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut leitura, &mut buf).unwrap();
        assert_eq!(buf, "conteudo inicial");
        drop(leitura);

        futuro
            .gravar(b"conteudo atualizado")
            .expect("deve substituir arquivo regular existente sem abri-lo para escrita");
        let mut leitura2 = futuro.abrir_leitura().unwrap();
        let mut buf2 = String::new();
        std::io::Read::read_to_string(&mut leitura2, &mut buf2).unwrap();
        assert_eq!(buf2, "conteudo atualizado");
        drop(leitura2);

        let oculto = cwd
            .proteger(".claude.json", false)
            .expect("arquivo oculto válido na raiz do cwd");
        oculto.gravar(br#"{"ok":true}"#).unwrap();

        drop(oculto);
        drop(futuro);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_seguro_recusa_vazio_absoluto_escape_ads_e_ambiguos() {
        let base = nova_pasta_teste("lexico");
        let trabalho = base.join("trabalho");
        let cwd = CwdSeguro::abrir(&trabalho, "projeto").expect("cwd inicial válido");

        let invalidos = [
            // vazio e barras vazias
            "",
            "/",
            "pasta/",
            "pasta//arquivo.txt",
            // absoluto, drive e UNC
            "/etc/passwd",
            "\\",
            r"\Windows\System32",
            r"\\servidor\compartilhado\arq.txt",
            "C:arquivo.txt",
            "C:/arquivo.txt",
            r"C:\arquivo.txt",
            // escape
            "..",
            "../fora",
            "sub/../fora",
            "sub/..",
            // ADS
            "arquivo.txt:stream",
            "sub/arquivo.txt::$DATA",
            ":oculto",
            // caminho ambíguo: barra invertida, ponto isolado, sufixos, controle, dispositivos
            r"sub\arquivo.txt",
            ".",
            "./arquivo.txt",
            "sub/.",
            "sub/./arquivo.txt",
            "arquivo.",
            "arquivo ",
            "sub./arquivo.txt",
            "sub /arquivo.txt",
            "...",
            " ",
            "arq\0.txt",
            "arq\n.txt",
            "arq\r.txt",
            "arq\t.txt",
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "nul.txt",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.bin",
            "sub/CON.json",
            "CONIN$",
            "conout$.txt",
        ];

        for caso in invalidos {
            assert!(
                CwdSeguro::abrir(&trabalho, caso).is_err(),
                "CwdSeguro::abrir deveria recusar '{caso}'"
            );
            assert!(
                cwd.proteger(caso, true).is_err(),
                "CwdSeguro::proteger deveria recusar '{caso}'"
            );
        }

        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_seguro_recusa_folha_nao_regular_e_hardlink() {
        let base = nova_pasta_teste("folha_nao_regular");
        let trabalho = base.join("trabalho");
        let cwd = CwdSeguro::abrir(&trabalho, "sessao").unwrap();

        std::fs::create_dir(cwd.raiz().join("pasta_folha")).unwrap();
        assert!(
            cwd.proteger("pasta_folha", false).is_err(),
            "diretório existente como folha deve ser recusado"
        );

        let original = cwd.raiz().join("original.txt");
        let atalho_hard = cwd.raiz().join("hardlink.txt");
        std::fs::write(&original, b"dados").unwrap();
        std::fs::hard_link(&original, &atalho_hard).unwrap();

        assert!(
            cwd.proteger("hardlink.txt", false).is_err(),
            "arquivo com múltiplos hard links deve ser recusado em proteger"
        );

        // Testa também criação de hard link após proteger (verificação no handle em abrir_leitura).
        let unico = cwd.raiz().join("unico.txt");
        std::fs::write(&unico, b"unico").unwrap();
        let protegido = cwd.proteger("unico.txt", false).unwrap();
        let outro_hard = cwd.raiz().join("unico_clone.txt");
        std::fs::hard_link(&unico, &outro_hard).unwrap();
        assert!(
            protegido.abrir_leitura().is_err(),
            "abrir_leitura deve recusar arquivo quando múltiplos hard links surgem"
        );

        drop(protegido);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn criar_junction_windows(atalho: &Path, alvo: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(atalho)
            .arg(alvo)
            .status()
            .expect("falha ao executar cmd mklink /J");
        assert!(
            status.success(),
            "mklink /J falhou para '{}' -> '{}'",
            atalho.display(),
            alvo.display()
        );
    }

    #[cfg(windows)]
    #[test]
    fn cwd_seguro_windows_recusa_junction_no_cwd_pais_e_folha_e_trava_exclusao() {
        let base = nova_pasta_teste("junction_win");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("segredo.txt"), b"segredo").unwrap();

        // 1) Junction no próprio cwd
        let cwd_junction = trabalho.join("cwd_junction");
        criar_junction_windows(&cwd_junction, &fora);
        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_junction").is_err(),
            "junction no próprio cwd deve ser recusada"
        );
        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_junction/sub").is_err(),
            "junction em ancestral do cwd deve ser recusada"
        );

        // 2) Junction como pai dentro do cwd
        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        let sub_junction = cwd.raiz().join("sub_j");
        criar_junction_windows(&sub_junction, &fora);
        assert!(
            cwd.proteger("sub_j/segredo.txt", false).is_err(),
            "junction em pasta pai dentro do cwd deve ser recusada"
        );
        assert!(
            cwd.proteger("sub_j/segredo.txt", true).is_err(),
            "junction em pasta pai deve ser recusada mesmo com criar_pais=true"
        );

        // 3) Junction como folha e junction quebrada (alvo removido)
        assert!(
            cwd.proteger("sub_j", false).is_err(),
            "junction existente como folha deve ser recusada"
        );
        let alvo_removivel = base.join("alvo_removivel");
        std::fs::create_dir_all(&alvo_removivel).unwrap();
        let junction_quebrada = cwd.raiz().join("quebrada");
        criar_junction_windows(&junction_quebrada, &alvo_removivel);
        std::fs::remove_dir(&alvo_removivel).unwrap();
        assert!(
            cwd.proteger("quebrada", false).is_err(),
            "junction quebrada deve ser recusada"
        );

        // 4) Guarda aberta bloqueia renomeação/exclusão do pai durante a operação
        let protegido = cwd.proteger("pasta_guardada/arq.txt", true).unwrap();
        protegido.gravar(b"ok").unwrap();
        let pasta_guardada = cwd.raiz().join("pasta_guardada");
        let pasta_renomeada = cwd.raiz().join("pasta_renomeada");
        assert!(
            std::fs::rename(&pasta_guardada, &pasta_renomeada).is_err(),
            "guarda sem FILE_SHARE_DELETE deve impedir renomeação do pai durante I/O"
        );

        drop(protegido);
        drop(cwd);
        std::fs::rename(&pasta_guardada, &pasta_renomeada)
            .expect("após soltar as guardas, renomeação deve voltar a funcionar");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn cwd_seguro_windows_recusa_symlinks() {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

        let base = nova_pasta_teste("symlink_win");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        let segredo = fora.join("segredo.txt");
        std::fs::write(&segredo, b"segredo").unwrap();

        let cwd_sym = trabalho.join("cwd_sym");
        match std::os::windows::fs::symlink_dir(&fora, &cwd_sym) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
            Err(e) => panic!("erro inesperado ao criar symlink_dir: {e}"),
        }

        assert!(
            CwdSeguro::abrir(&trabalho, "cwd_sym").is_err(),
            "symlink de diretório no cwd deve ser recusado"
        );

        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        let sub_sym = cwd.raiz().join("sub_sym");
        std::os::windows::fs::symlink_dir(&fora, &sub_sym).unwrap();
        assert!(cwd.proteger("sub_sym/segredo.txt", false).is_err());

        let arq_sym = cwd.raiz().join("arq_sym.txt");
        std::os::windows::fs::symlink_file(&segredo, &arq_sym).unwrap();
        assert!(cwd.proteger("arq_sym.txt", false).is_err());

        let futuro_sym = cwd.proteger("trocado_para_sym.txt", false).unwrap();
        std::os::windows::fs::symlink_file(&segredo, futuro_sym.caminho()).unwrap();
        assert!(
            futuro_sym.abrir_leitura().is_err(),
            "abrir_leitura deve recusar symlink surgido após proteger"
        );
        assert!(
            futuro_sym.gravar(b"x").is_err(),
            "gravar deve recusar destino que virou symlink após proteger"
        );

        drop(futuro_sym);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(not(windows))]
    #[test]
    fn cwd_seguro_unix_recusa_symlinks() {
        let base = nova_pasta_teste("symlink_unix");
        let trabalho = base.join("trabalho");
        let fora = base.join("fora");
        std::fs::create_dir_all(&trabalho).unwrap();
        std::fs::create_dir_all(&fora).unwrap();
        let segredo = fora.join("segredo.txt");
        std::fs::write(&segredo, b"segredo").unwrap();

        std::os::unix::fs::symlink(&fora, trabalho.join("cwd_sym")).unwrap();
        assert!(CwdSeguro::abrir(&trabalho, "cwd_sym").is_err());

        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        std::os::unix::fs::symlink(&fora, cwd.raiz().join("sub_sym")).unwrap();
        assert!(cwd.proteger("sub_sym/segredo.txt", false).is_err());

        std::os::unix::fs::symlink(&segredo, cwd.raiz().join("arq_sym.txt")).unwrap();
        assert!(cwd.proteger("arq_sym.txt", false).is_err());

        let futuro_sym = cwd.proteger("trocado_para_sym.txt", false).unwrap();
        std::os::unix::fs::symlink(&segredo, futuro_sym.caminho()).unwrap();
        assert!(futuro_sym.abrir_leitura().is_err());
        assert!(futuro_sym.gravar(b"x").is_err());

        drop(futuro_sym);
        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pastas_do_processo_cria_apaga_e_recusa_id_invalido() {
        let base = nova_pasta_teste("proc_pastas");
        let pastas = Pastas::de_base(base.join("motor"));
        pastas.criar_todas().unwrap();

        for invalido in ["", "..", ".", "a/b", r"a\b", "C:proc"] {
            assert!(
                pastas.para_processo(invalido).is_err(),
                "esperava erro para processo_id '{invalido}'"
            );
        }

        let proc = pastas.para_processo("proc_1").unwrap();
        assert_eq!(proc.raiz, pastas.processos.join("proc_1"));
        assert_eq!(proc.config, proc.raiz.join("config"));
        assert_eq!(proc.perfil, proc.raiz.join("perfil"));
        assert_eq!(proc.tmp, proc.raiz.join("tmp"));

        proc.criar().expect("criar pastas do processo");
        assert!(proc.config.is_dir());
        assert!(proc.perfil.is_dir());
        assert!(proc.appdata_roaming().is_dir());
        assert!(proc.appdata_local().is_dir());
        assert!(proc.tmp.is_dir());
        std::fs::write(proc.config.join(".claude.json"), b"{}").unwrap();

        let fora = base.join("fora");
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("segredo.txt"), b"intacto").unwrap();

        #[cfg(windows)]
        criar_junction_windows(&proc.tmp.join("link_fora"), &fora);

        proc.apagar().expect("apagar pastas do processo");
        assert!(!proc.raiz.exists());
        assert_eq!(
            std::fs::read(fora.join("segredo.txt")).unwrap(),
            b"intacto",
            "apagar não deve seguir junction ao remover"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrar_antiga_move_trabalho_vazio_apaga_antigas_e_preserva_pareamento() {
        let base = nova_pasta_teste("migrar_vazio");
        let pastas = Pastas::de_base(base.join("motor"));
        pastas.criar_todas().unwrap();

        let fora = base.join("fora_link");
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("nao_apagar.txt"), b"seguro").unwrap();

        // Popula pasta antiga (<dados>) como na versão anterior.
        std::fs::write(
            pastas.dados.join("pareamento.json"),
            br#"{"computadorId":"cmp_1","url":"https://flow.example"}"#,
        )
        .unwrap();
        for sub in ["claude", "perfil", "tmp", "sessoes", "plugins"] {
            let p = pastas.dados.join(sub).join("sub");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("dado.txt"), b"velho").unwrap();
        }
        let trab_antigo = pastas.dados.join("trabalho");
        std::fs::create_dir_all(trab_antigo.join("cliente_a")).unwrap();
        std::fs::write(trab_antigo.join("cliente_a").join("nota.md"), b"ola").unwrap();
        #[cfg(windows)]
        criar_junction_windows(&trab_antigo.join("atalho_fora"), &fora);

        pastas.migrar_antiga();

        assert!(
            pastas.dados.join("pareamento.json").is_file(),
            "pareamento.json deve ser preservado"
        );
        for sub in ["claude", "perfil", "tmp", "sessoes", "trabalho", "plugins"] {
            assert!(
                !pastas.dados.join(sub).exists(),
                "pasta antiga '{sub}' deveria ter sido apagada"
            );
        }
        assert_eq!(
            std::fs::read(pastas.trabalho.join("cliente_a").join("nota.md")).unwrap(),
            b"ola",
            "conteúdo de trabalho antigo deveria ser movido para novo trabalho vazio"
        );
        assert!(
            !pastas.trabalho.join("atalho_fora").exists(),
            "junction dentro de trabalho antigo não deve ser copiada"
        );
        assert_eq!(std::fs::read(fora.join("nao_apagar.txt")).unwrap(), b"seguro");

        // Quando novo trabalho já tem conteúdo, move apenas o que falta sem sobrescrever e apaga antigas.
        std::fs::create_dir_all(pastas.dados.join("trabalho")).unwrap();
        std::fs::write(pastas.dados.join("trabalho").join("antigo.txt"), b"velho").unwrap();
        std::fs::create_dir_all(pastas.dados.join("claude")).unwrap();

        pastas.migrar_antiga();

        assert!(!pastas.dados.join("trabalho").exists());
        assert!(!pastas.dados.join("claude").exists());
        assert_eq!(
            std::fs::read(pastas.trabalho.join("antigo.txt")).unwrap(),
            b"velho",
            "arquivo que faltava no destino deveria ser movido"
        );
        assert!(pastas.trabalho.join("cliente_a").join("nota.md").is_file());
        assert!(pastas.dados.join("pareamento.json").is_file());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrar_antiga_retoma_copia_interrompida_sem_perda_e_remove_antigo() {
        let base = nova_pasta_teste("migrar_retoma");
        let pastas = Pastas::de_base(base.join("motor"));
        pastas.criar_todas().unwrap();

        let fora = base.join("fora_link");
        std::fs::create_dir_all(&fora).unwrap();
        std::fs::write(fora.join("intacto.txt"), b"seguro").unwrap();

        // Simula destino já populado por uma cópia interrompida anterior.
        std::fs::create_dir_all(pastas.trabalho.join("parcial")).unwrap();
        std::fs::write(pastas.trabalho.join("parcial").join("ja_copiado.txt"), b"igual").unwrap();
        std::fs::write(pastas.trabalho.join("raiz.txt"), b"mesmo").unwrap();

        // Trabalho antigo ainda tem os já copiados + os que faltaram.
        let trab_antigo = pastas.dados.join("trabalho");
        std::fs::create_dir_all(trab_antigo.join("parcial")).unwrap();
        std::fs::create_dir_all(trab_antigo.join("nova_sub")).unwrap();
        std::fs::write(trab_antigo.join("parcial").join("ja_copiado.txt"), b"igual").unwrap();
        std::fs::write(trab_antigo.join("raiz.txt"), b"mesmo").unwrap();
        std::fs::write(trab_antigo.join("parcial").join("faltando.txt"), b"recuperado").unwrap();
        std::fs::write(trab_antigo.join("nova_sub").join("extra.bin"), b"\x00\x01\x02").unwrap();
        #[cfg(windows)]
        criar_junction_windows(&trab_antigo.join("atalho_fora"), &fora);

        pastas.migrar_antiga();

        assert!(
            !trab_antigo.exists(),
            "trabalho antigo deve ser removido após conferir que todo arquivo regular está no destino"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("parcial").join("ja_copiado.txt")).unwrap(),
            b"igual"
        );
        assert!(!pastas.trabalho.join("parcial").join("ja_copiado.txt.antigo-1").exists());
        assert_eq!(std::fs::read(pastas.trabalho.join("raiz.txt")).unwrap(), b"mesmo");
        assert!(!pastas.trabalho.join("raiz.txt.antigo-1").exists());
        assert_eq!(
            std::fs::read(pastas.trabalho.join("parcial").join("faltando.txt")).unwrap(),
            b"recuperado"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("nova_sub").join("extra.bin")).unwrap(),
            b"\x00\x01\x02"
        );
        assert!(!pastas.trabalho.join("atalho_fora").exists());
        assert_eq!(std::fs::read(fora.join("intacto.txt")).unwrap(), b"seguro");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrar_antiga_preserva_arquivo_divergente_em_antigo_n_sem_sobrescrever() {
        let base = nova_pasta_teste("migrar_divergente");
        let pastas = Pastas::de_base(base.join("motor"));
        pastas.criar_todas().unwrap();

        std::fs::create_dir_all(pastas.trabalho.join("sub")).unwrap();
        std::fs::write(pastas.trabalho.join("sub").join("nota.md"), b"versao_nova").unwrap();
        std::fs::write(pastas.trabalho.join("conflito.txt"), b"destino_atual").unwrap();
        std::fs::write(pastas.trabalho.join("conflito.txt.antigo-1"), b"previo").unwrap();

        let trab_antigo = pastas.dados.join("trabalho");
        std::fs::create_dir_all(trab_antigo.join("sub")).unwrap();
        std::fs::write(trab_antigo.join("sub").join("nota.md"), b"versao_antiga").unwrap();
        std::fs::write(trab_antigo.join("conflito.txt"), b"antigo_v2").unwrap();
        std::fs::write(trab_antigo.join("faltante.txt"), b"so_no_antigo").unwrap();

        pastas.migrar_antiga();

        assert!(
            !trab_antigo.exists(),
            "trabalho antigo deve ser removido depois de preservar divergentes"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("sub").join("nota.md")).unwrap(),
            b"versao_nova",
            "arquivo existente no destino não pode ser sobrescrito"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("sub").join("nota.md.antigo-1")).unwrap(),
            b"versao_antiga"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("conflito.txt")).unwrap(),
            b"destino_atual"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("conflito.txt.antigo-1")).unwrap(),
            b"previo"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("conflito.txt.antigo-2")).unwrap(),
            b"antigo_v2"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("faltante.txt")).unwrap(),
            b"so_no_antigo"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrar_antiga_mantem_trabalho_antigo_quando_ha_erro() {
        let base = nova_pasta_teste("migrar_erro_mantem");
        let pastas = Pastas::de_base(base.join("motor"));
        pastas.criar_todas().unwrap();

        // No destino, "sub" é um arquivo regular, impedindo mesclar o diretório "sub/" do antigo.
        std::fs::write(pastas.trabalho.join("sub"), b"arquivo_no_destino").unwrap();

        let trab_antigo = pastas.dados.join("trabalho");
        std::fs::create_dir_all(trab_antigo.join("sub")).unwrap();
        std::fs::write(trab_antigo.join("sub").join("importante.txt"), b"nao_perder").unwrap();
        std::fs::write(trab_antigo.join("outro.txt"), b"outro").unwrap();

        pastas.migrar_antiga();

        assert!(
            trab_antigo.exists(),
            "qualquer erro na migração deve manter trabalho antigo"
        );
        assert_eq!(
            std::fs::read(trab_antigo.join("sub").join("importante.txt")).unwrap(),
            b"nao_perder"
        );
        assert_eq!(
            std::fs::read(trab_antigo.join("outro.txt")).unwrap(),
            b"outro"
        );
        assert_eq!(
            std::fs::read(pastas.trabalho.join("sub")).unwrap(),
            b"arquivo_no_destino"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn preparar_base_nova_cria_dacl_protegida_oculta_e_aceita_sids_do_agente() {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSidToSidW, GetNamedSecurityInfoW,
            SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE,
            SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        };
        use windows::Win32::Security::{
            AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorControl,
            GetSecurityDescriptorDacl, ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION,
            CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        };
        use windows::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_HIDDEN};

        let base = nova_pasta_teste("prep_base_ok");
        let alvo = base.join("HaxysFlow-teste");
        let pastas = Pastas::de_base(alvo.clone());

        pastas.preparar_base().expect("preparar_base nova deve funcionar");
        let meta = std::fs::symlink_metadata(&alvo).unwrap();
        assert!(meta.is_dir());
        assert_ne!(
            meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN.0,
            0,
            "pasta base deve ter atributo oculto"
        );

        let mut alvo_w: Vec<u16> = alvo.as_os_str().encode_wide().collect();
        alvo_w.push(0);

        let mut sd = PSECURITY_DESCRIPTOR::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let err = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(alvo_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl as *mut _),
                None,
                &mut sd,
            )
        };
        assert_eq!(err, ERROR_SUCCESS);

        let mut control: u16 = 0;
        let mut rev: u32 = 0;
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) }.unwrap();
        assert_ne!(
            control & SE_DACL_PROTECTED.0,
            0,
            "DACL deve estar protegida (sem herança)"
        );

        let mut present = windows::core::BOOL::default();
        let mut defaulted = windows::core::BOOL::default();
        let mut dacl_sd: *mut ACL = std::ptr::null_mut();
        unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl_sd, &mut defaulted) }
            .unwrap();
        assert!(present.as_bool() && !dacl_sd.is_null());

        let mut info = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                dacl_sd,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .unwrap();
        assert_eq!(info.AceCount, 2, "esperava exatamente usuário atual e SYSTEM");

        let mut sids = Vec::new();
        for idx in 0..info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl_sd, idx, &mut ace_ptr) }.unwrap();
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            assert_eq!(ace.Mask, FILE_ALL_ACCESS.0);
            let ace_sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
            let mut pwstr = windows::core::PWSTR::null();
            unsafe { ConvertSidToStringSidW(ace_sid, &mut pwstr) }.unwrap();
            sids.push(unsafe { pwstr.to_string() }.unwrap());
            unsafe {
                let _ = LocalFree(Some(HLOCAL(pwstr.0.cast())));
            }
        }
        assert!(sids.iter().any(|s| s == "S-1-5-18"), "SYSTEM deve estar na DACL");
        assert_eq!(sids.iter().filter(|s| *s != "S-1-5-18").count(), 1);

        // Idempotente e aceita SIDs de AppContainer (S-1-15-2-*) e sessão de logon (S-1-5-5-*)
        pastas.preparar_base().expect("revalidação idempotente deve passar");

        for sid_txt in ["S-1-15-2-1-2-3\0", "S-1-5-5-0-4242\0"] {
            let sid_w: Vec<u16> = sid_txt.encode_utf16().collect();
            let mut extra_sid = PSID::default();
            unsafe { ConvertStringSidToSidW(PCWSTR(sid_w.as_ptr()), &mut extra_sid) }.unwrap();
            let ea = [EXPLICIT_ACCESS_W {
                grfAccessPermissions: FILE_ALL_ACCESS.0,
                grfAccessMode: SET_ACCESS,
                grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: windows::core::PWSTR(extra_sid.0.cast()),
                },
            }];
            let mut nova_dacl: *mut ACL = std::ptr::null_mut();
            assert_eq!(
                unsafe {
                    SetEntriesInAclW(
                        Some(ea.as_slice()),
                        Some(dacl_sd.cast_const()),
                        &mut nova_dacl,
                    )
                },
                ERROR_SUCCESS
            );
            assert_eq!(
                unsafe {
                    SetNamedSecurityInfoW(
                        PCWSTR(alvo_w.as_ptr()),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                        None,
                        None,
                        Some(nova_dacl.cast_const()),
                        None,
                    )
                },
                ERROR_SUCCESS
            );
            unsafe {
                let _ = LocalFree(Some(HLOCAL(nova_dacl.cast())));
                let _ = LocalFree(Some(HLOCAL(extra_sid.0)));
            }
            // Recarrega dacl_sd para acumular o próximo SID
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            sd = PSECURITY_DESCRIPTOR::default();
            assert_eq!(
                unsafe {
                    GetNamedSecurityInfoW(
                        PCWSTR(alvo_w.as_ptr()),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        None,
                        None,
                        Some(&mut dacl_sd as *mut _),
                        None,
                        &mut sd,
                    )
                },
                ERROR_SUCCESS
            );
        }
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        pastas
            .preparar_base()
            .expect("ACEs S-1-15-2-* e S-1-5-5-* devem ser aceitas");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn preparar_base_recusa_reparse_dacl_aberta_ace_estranha_e_dono_estranho() {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::{w, PCWSTR};
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertStringSidToSidW, GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW,
            EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
            TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        };
        use windows::Win32::Security::{
            ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SE_DACL_PROTECTED,
        };
        use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

        let base = nova_pasta_teste("prep_base_erros");
        let fora = base.join("fora");
        std::fs::create_dir_all(&fora).unwrap();

        // 1) Reparse point na base deve ser recusado
        let base_junction = base.join("base_junction");
        criar_junction_windows(&base_junction, &fora);
        assert!(
            Pastas::de_base(base_junction).preparar_base().is_err(),
            "reparse point na base deve ser recusado"
        );

        // 2) Pasta preexistente sem DACL protegida (herdada) deve ser recusada
        let base_herdada = base.join("base_herdada");
        std::fs::create_dir_all(&base_herdada).unwrap();
        assert!(
            Pastas::de_base(base_herdada).preparar_base().is_err(),
            "pasta preexistente com DACL não protegida deve ser recusada"
        );

        // 3) Pasta com ACE de outro principal (Todos S-1-1-0) deve ser recusada
        let base_ace_estranha = base.join("base_ace_estranha");
        let p_ace = Pastas::de_base(base_ace_estranha.clone());
        p_ace.preparar_base().unwrap();

        let mut caminho_w: Vec<u16> = base_ace_estranha.as_os_str().encode_wide().collect();
        caminho_w.push(0);
        let mut owner_sid = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        assert_eq!(
            unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(caminho_w.as_ptr()),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    Some(&mut owner_sid as *mut _),
                    None,
                    Some(&mut dacl as *mut _),
                    None,
                    &mut sd,
                )
            },
            ERROR_SUCCESS
        );

        let mut todos_sid = PSID::default();
        unsafe { ConvertStringSidToSidW(w!("S-1-1-0"), &mut todos_sid) }.unwrap();
        let ea = [EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: windows::core::PWSTR(todos_sid.0.cast()),
            },
        }];
        let mut dacl_com_todos: *mut ACL = std::ptr::null_mut();
        assert_eq!(
            unsafe { SetEntriesInAclW(Some(ea.as_slice()), Some(dacl.cast_const()), &mut dacl_com_todos) },
            ERROR_SUCCESS
        );
        assert_eq!(
            unsafe {
                SetNamedSecurityInfoW(
                    PCWSTR(caminho_w.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl_com_todos.cast_const()),
                    None,
                )
            },
            ERROR_SUCCESS
        );
        assert!(
            p_ace.preparar_base().is_err(),
            "ACE de Everyone (S-1-1-0) deve ser recusada"
        );

        // 4) Dono estranho e dono Administradores sem ser membro devem ser recusados
        let mut sid_outro = PSID::default();
        let mut sid_admins = PSID::default();
        let mut sid_system = PSID::default();
        unsafe {
            ConvertStringSidToSidW(w!("S-1-5-21-1-2-3-1001"), &mut sid_outro).unwrap();
            ConvertStringSidToSidW(w!("S-1-5-32-544"), &mut sid_admins).unwrap();
            ConvertStringSidToSidW(w!("S-1-5-18"), &mut sid_system).unwrap();
        }
        let err_outro = os_impl::validar_seguranca_descritor(
            &base_ace_estranha,
            sid_outro,
            SE_DACL_PROTECTED.0,
            dacl,
            owner_sid,
            sid_admins,
            sid_system,
            true,
        )
        .expect_err("dono estranho deve ser recusado");
        assert!(
            err_outro.contains("outro usuário"),
            "erro de dono estranho deve informar que é pasta de outro usuário, veio: {err_outro}"
        );
        assert!(
            os_impl::validar_seguranca_descritor(
                &base_ace_estranha,
                sid_admins,
                SE_DACL_PROTECTED.0,
                dacl,
                owner_sid,
                sid_admins,
                sid_system,
                false,
            )
            .is_err(),
            "dono Administradores sem usuário membro deve ser recusado"
        );
        assert!(
            os_impl::validar_seguranca_descritor(
                &base_ace_estranha,
                sid_admins,
                SE_DACL_PROTECTED.0,
                dacl,
                owner_sid,
                sid_admins,
                sid_system,
                true,
            )
            .is_ok(),
            "dono Administradores com usuário membro e DACL limpa deve passar"
        );

        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid_outro.0)));
            let _ = LocalFree(Some(HLOCAL(sid_admins.0)));
            let _ = LocalFree(Some(HLOCAL(sid_system.0)));
            let _ = LocalFree(Some(HLOCAL(dacl_com_todos.cast())));
            let _ = LocalFree(Some(HLOCAL(todos_sid.0)));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn transformar_pasta_vazia_em_junction(pasta: &Path, alvo: &Path) {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;

        extern "system" {
            fn DeviceIoControl(
                hdevice: windows::Win32::Foundation::HANDLE,
                dwiocontrolcode: u32,
                lpinbuffer: *const core::ffi::c_void,
                ninbuffersize: u32,
                lpoutbuffer: *mut core::ffi::c_void,
                noutbuffersize: u32,
                lpbytesreturned: *mut u32,
                lpoverlapped: *mut core::ffi::c_void,
            ) -> i32;
        }

        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

        let canon = std::fs::canonicalize(alvo).unwrap();
        let canon_str = canon.to_string_lossy();
        let print_str = canon_str.strip_prefix(r"\\?\").unwrap_or(&canon_str);
        let sub_str = format!(r"\??\{print_str}");

        let sub_w: Vec<u16> = sub_str.encode_utf16().collect();
        let print_w: Vec<u16> = print_str.encode_utf16().collect();
        let sub_bytes = (sub_w.len() * 2) as u16;
        let print_bytes = (print_w.len() * 2) as u16;
        let data_len = 8 + sub_bytes + 2 + print_bytes + 2;

        let mut buf: Vec<u8> = Vec::with_capacity(8 + data_len as usize);
        buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&sub_bytes.to_le_bytes());
        buf.extend_from_slice(&(sub_bytes + 2).to_le_bytes());
        buf.extend_from_slice(&print_bytes.to_le_bytes());
        for w in sub_w {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
        for w in print_w {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());

        let dir = std::fs::OpenOptions::new()
            .access_mode(GENERIC_WRITE)
            .share_mode(0x7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(pasta)
            .expect("abrir pasta vazia para aplicar reparse point");

        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                windows::Win32::Foundation::HANDLE(dir.as_raw_handle()),
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr().cast(),
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            ok,
            0,
            "FSCTL_SET_REPARSE_POINT falhou: {}",
            std::io::Error::last_os_error()
        );
    }

    #[cfg(windows)]
    #[test]
    fn cwd_seguro_abrir_em_e_junction_trocada_entre_passos_recusada() {
        let base = nova_pasta_teste("junction_entre_passos");
        let fora = base.join("fora");
        std::fs::create_dir_all(&fora).unwrap();

        // 1) abrir_em funciona para pasta config de processo e recusa relativa / '..'
        assert!(CwdSeguro::abrir_em(Path::new("relativo")).is_err());
        assert!(CwdSeguro::abrir_em(&base.join("..").join("fora")).is_err());

        let config_dir = base.join("processos").join("p1").join("config");
        let cwd_cfg = CwdSeguro::abrir_em(&config_dir).expect("abrir_em absoluto deve funcionar");
        let claude_json = cwd_cfg.proteger(".claude.json", false).unwrap();
        claude_json.gravar(br#"{"cfg":1}"#).unwrap();
        assert_eq!(std::fs::read(config_dir.join(".claude.json")).unwrap(), br#"{"cfg":1}"#);
        drop(claude_json);
        drop(cwd_cfg);

        // 2) Pasta vazia guardada que vira junction antes de criar o temporário é recusada
        let trabalho = base.join("trabalho");
        let cwd = CwdSeguro::abrir(&trabalho, "limpo").unwrap();
        let futuro = cwd.proteger("vazia/invasao.txt", true).unwrap();
        let pasta_vazia = cwd.raiz().join("vazia");

        transformar_pasta_vazia_em_junction(&pasta_vazia, &fora);

        assert!(
            futuro.gravar(b"segredo").is_err(),
            "gravação deve ser recusada quando diretório vazio vira junction antes do temporário"
        );
        assert!(
            !fora.join("invasao.txt").exists(),
            "arquivo não deve ser gravado fora da raiz"
        );
        assert_eq!(
            std::fs::read_dir(&fora).unwrap().count(),
            0,
            "nenhum temporário deve restar fora da raiz"
        );

        drop(futuro);
        let _ = std::fs::remove_dir(&pasta_vazia);

        // 3) Subpasta criada como regular entre abrir e proteger e trocada por junction antes de proteger
        let sub_trocada = cwd.raiz().join("trocada");
        criar_junction_windows(&sub_trocada, &fora);
        assert!(
            cwd.proteger("trocada/arq.txt", false).is_err(),
            "junction surgida após abrir deve ser recusada em proteger"
        );

        drop(cwd);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn preparar_base_mensagens_para_pessoa_outro_usuario_permissao_e_disco_cheio() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DISK_FULL};

        let caminho_c = Path::new(r"C:\HaxysFlow-12345678");
        let caminho_d = Path::new(r"D:\HaxysFlow-12345678");

        let msg_dono =
            os_impl::msg_pasta_outro_usuario(caminho_c, Some("S-1-5-21-1-2-3-1001"), "");
        assert!(
            msg_dono.contains("outro usuário") && msg_dono.contains("HaxysFlow-12345678"),
            "mensagem de pasta de outro usuário inesperada: {msg_dono}"
        );

        let msg_negado_existente =
            os_impl::msg_pasta_outro_usuario(caminho_c, None, "Acesso negado");
        assert!(
            msg_negado_existente.contains("outro usuário"),
            "mensagem de acesso negado a pasta existente inesperada: {msg_negado_existente}"
        );

        let msg_perm_c = os_impl::traduzir_erro_win32_criacao_base(
            caminho_c,
            ERROR_ACCESS_DENIED.0,
            "Access is denied",
        );
        assert!(
            msg_perm_c.contains("Sem permissão para criar em C:\\"),
            "mensagem sem permissão em C:\\ inesperada: {msg_perm_c}"
        );

        let msg_perm_d = os_impl::traduzir_erro_win32_criacao_base(
            caminho_d,
            ERROR_ACCESS_DENIED.0,
            "Access is denied",
        );
        assert!(
            msg_perm_d.contains("Sem permissão para criar em D:\\"),
            "mensagem sem permissão em D:\\ inesperada: {msg_perm_d}"
        );

        let msg_disco = os_impl::traduzir_erro_win32_criacao_base(
            caminho_c,
            ERROR_DISK_FULL.0,
            "There is not enough space on the disk",
        );
        assert!(
            msg_disco.contains("Disco cheio") && msg_disco.contains("C:\\"),
            "mensagem de disco cheio inesperada: {msg_disco}"
        );
    }
}
