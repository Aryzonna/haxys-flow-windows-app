//! Isolamento de processos do motor no Windows via conjunto fixo de AppContainers,
//! token enfraquecido (`CreateRestrictedToken`) e Job Object obrigatório.
//!
//! Reserva uma das 6 vagas fixas (`HaxysFlow.Agente.1` .. `HaxysFlow.Agente.6`),
//! aplica ACLs explícitas via `SetNamedSecurityInfoW`/`SetEntriesInAclW` (recusando
//! reparse points), abre processos suspensos via `CreateProcessAsUserW` com
//! `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` (capability `internetClient`) e
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (apenas os três pipes padrão), prende o
//! processo num Job Object obrigatório e verifica `TokenIsAppContainer=1` + SID do
//! usuário deny-only antes de retomar.

use std::collections::HashMap;
use std::path::Path;

use super::pastas::{Pastas, PastasDoProcesso};

/// Nomes fixos dos 6 containers do agente no Windows (SIDs determinísticos pelo nome).
pub const NOMES: [&str; 6] = [
    "HaxysFlow.Agente.1",
    "HaxysFlow.Agente.2",
    "HaxysFlow.Agente.3",
    "HaxysFlow.Agente.4",
    "HaxysFlow.Agente.5",
    "HaxysFlow.Agente.6",
];

#[cfg(windows)]
const NOME_PERFIL_ANTIGO: &str = "HaxysFlow.Motor";

/// Escapa um argumento conforme a regra de parsing de linha de comando do MSVCRT.
fn citar_argumento(arg: &str) -> String {
    let precisa_aspas =
        arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !precisa_aspas {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut barras = 0usize;

    for ch in arg.chars() {
        if ch == '\\' {
            barras += 1;
        } else if ch == '"' {
            for _ in 0..(barras * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            barras = 0;
        } else {
            for _ in 0..barras {
                out.push('\\');
            }
            out.push(ch);
            barras = 0;
        }
    }

    for _ in 0..(barras * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Monta a linha de comando UTF-16 com o executável entre aspas seguido dos argumentos escapados.
fn montar_linha_de_comando(exe: &Path, args: &[String]) -> Result<Vec<u16>, String> {
    let exe_str = exe.to_string_lossy();
    if exe_str.contains('\0') || exe_str.contains('"') {
        return Err(format!(
            "caminho do executável inválido para linha de comando: '{}'",
            exe.display()
        ));
    }

    let mut linha = format!("\"{exe_str}\"");
    for arg in args {
        if arg.contains('\0') {
            return Err("argumento contém byte nulo".into());
        }
        linha.push(' ');
        linha.push_str(&citar_argumento(arg));
    }

    let mut utf16: Vec<u16> = linha.encode_utf16().collect();
    utf16.push(0);
    Ok(utf16)
}

/// Monta um bloco de ambiente UTF-16 ordenado sem diferenciar maiúsculas e terminado em `\0\0`.
fn montar_bloco_ambiente(env: &HashMap<String, String>) -> Result<Vec<u16>, String> {
    let mut pares: Vec<(&str, &str)> = Vec::with_capacity(env.len());
    for (chave, valor) in env {
        if chave.is_empty() || chave.contains('=') || chave.contains('\0') {
            return Err(format!("nome de variável de ambiente inválido: '{chave}'"));
        }
        if valor.contains('\0') {
            return Err(format!(
                "valor de variável de ambiente '{chave}' contém byte nulo"
            ));
        }
        pares.push((chave.as_str(), valor.as_str()));
    }

    pares.sort_by(|a, b| {
        a.0.to_uppercase()
            .cmp(&b.0.to_uppercase())
            .then_with(|| a.0.cmp(b.0))
    });

    let mut bloco = Vec::new();
    for (chave, valor) in pares {
        bloco.extend(chave.encode_utf16());
        bloco.push('=' as u16);
        bloco.extend(valor.encode_utf16());
        bloco.push(0);
    }

    if bloco.is_empty() {
        bloco.push(0);
    }
    bloco.push(0);
    Ok(bloco)
}

#[cfg(windows)]
mod imp {
    use std::collections::{HashMap, VecDeque};
    use std::fs::{File, OpenOptions};
    use std::io::ErrorKind;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::FromRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use windows::core::{w, Error as WinError, BOOL, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, DuplicateHandle, LocalFree, DUPLICATE_SAME_ACCESS, ERROR_ALREADY_EXISTS,
        ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_FOUND, ERROR_PATH_NOT_FOUND,
        ERROR_SUCCESS, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, HLOCAL, SetHandleInformation,
        STILL_ACTIVE, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSidToSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W,
        NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
        DeriveAppContainerSidFromAppContainerName,
    };
    use windows::Win32::Security::{
        AclSizeInformation, CreateRestrictedToken, DeleteAce, EqualSid, FreeSid, GetAce,
        GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetTokenInformation, IsValidSid, SetTokenInformation, TokenDefaultDacl, TokenGroups,
        TokenIsAppContainer, TokenUser, ACCESS_ALLOWED_ACE, ACE_FLAGS, ACE_HEADER, ACL,
        ACL_SIZE_INFORMATION, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
        DISABLE_MAX_PRIVILEGE, INHERITED_ACE, NO_INHERITANCE, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
        SECURITY_CAPABILITIES, SE_DACL_PROTECTED, SID_AND_ATTRIBUTES, TOKEN_ALL_ACCESS,
        TOKEN_DEFAULT_DACL, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicUIRestrictions,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
        JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, SE_GROUP_ENABLED, SE_GROUP_LOGON_ID,
        SE_GROUP_USE_FOR_DENY_ONLY,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
        InitializeProcThreadAttributeList, OpenProcessToken, ResumeThread, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };

    use super::{
        montar_bloco_ambiente, montar_linha_de_comando, Pastas, PastasDoProcesso, NOMES,
        NOME_PERFIL_ANTIGO,
    };

    const SID_CAPABILITY_INTERNET_CLIENT: PCWSTR = w!("S-1-15-3-1");
    const LIMITE_PROCESSOS_ATIVOS_JOB: u32 = 64;
    const LIMITE_MEMORIA_JOB_BYTES: usize = 4usize.saturating_mul(1024 * 1024 * 1024);
    const JOB_UILIMIT_ALL_MASK: u32 = 0xFF;

    /// `WinBase.h`: abre o próprio reparse point sem seguir o alvo.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    /// `WinBase.h`: necessário para abrir handle de diretório.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    /// `winnt.h`: entrada possui atributo de diretório.
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    /// `winnt.h`: entrada é um reparse point (symlink, junction etc.).
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;

    /// Conjunto fixo de containers preparado com SIDs da sessão atual e ACLs estáveis aplicadas.
    pub struct Isolamento {
        logon_sid: String,
        usuario_sid: String,
        vagas: Arc<Mutex<VecDeque<String>>>,
        total_vagas: usize,
    }

    /// Vaga reservada correspondente a um container AppContainer próprio de um processo.
    pub struct Vaga {
        nome: String,
        sid_texto: String,
        logon_sid: String,
        usuario_sid: String,
        vagas: Arc<Mutex<VecDeque<String>>>,
        cwds_concedidos: Vec<PathBuf>,
        encerrada: bool,
    }

    /// Processo filho iniciado suspenso dentro de uma vaga própria, preso em Job Object obrigatório.
    pub struct ProcessoIsolado {
        pid: u32,
        processo: HANDLE,
        thread: HANDLE,
        job: Mutex<HANDLE>,
        pub stdin: Option<tokio::fs::File>,
        pub stdout: Option<tokio::fs::File>,
        pub stderr: Option<tokio::fs::File>,
    }

    unsafe impl Send for ProcessoIsolado {}
    unsafe impl Sync for ProcessoIsolado {}

    impl Drop for ProcessoIsolado {
        fn drop(&mut self) {
            if !self.thread.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.thread);
                }
                self.thread = HANDLE::default();
            }
            if !self.processo.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.processo);
                }
                self.processo = HANDLE::default();
            }
            let job = self.job.get_mut().unwrap_or_else(|e| e.into_inner());
            if !job.is_invalid() {
                unsafe {
                    let _ = CloseHandle(*job);
                }
                *job = HANDLE::default();
            }
        }
    }

    impl Drop for Vaga {
        fn drop(&mut self) {
            if !self.encerrada {
                let _ = self.encerrar_interno();
            }
        }
    }

    struct HandleSeguro(HANDLE);

    unsafe impl Send for HandleSeguro {}
    unsafe impl Sync for HandleSeguro {}

    impl HandleSeguro {
        fn into_raw(mut self) -> HANDLE {
            std::mem::replace(&mut self.0, HANDLE::default())
        }
    }

    impl Drop for HandleSeguro {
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

    struct SidGuard(PSID);

    impl Drop for SidGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = FreeSid(self.0);
                }
                self.0 = PSID::default();
            }
        }
    }

    struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);

    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    DeleteProcThreadAttributeList(self.0);
                }
                self.0 = LPPROC_THREAD_ATTRIBUTE_LIST::default();
            }
        }
    }

    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(super) enum FalhaJobSimulada {
        Criar,
        Configurar,
        Associar,
    }

    /// Prepara o conjunto fixo `HaxysFlow.Agente.1..6`, apaga o perfil antigo `HaxysFlow.Motor`
    /// e aplica as ACLs estáveis nas pastas do motor.
    pub fn preparar(pastas: &Pastas) -> Result<Isolamento, String> {
        let sid_antigo = derivar_sid_texto_appcontainer(NOME_PERFIL_ANTIGO).ok();
        let _ = remover_perfil_se_existir(NOME_PERFIL_ANTIGO);
        preparar_interno(&NOMES, pastas, sid_antigo.as_deref())
    }

    /// Prepara um conjunto de nomes específico (usado em testes com nomes próprios).
    pub fn preparar_com_nomes(nomes: &[&str], pastas: &Pastas) -> Result<Isolamento, String> {
        preparar_interno(nomes, pastas, None)
    }

    fn preparar_interno(
        nomes: &[&str],
        pastas: &Pastas,
        sid_antigo_remover: Option<&str>,
    ) -> Result<Isolamento, String> {
        if nomes.is_empty() {
            return Err("lista de nomes de containers não pode estar vazia".into());
        }

        let (usuario_sid, logon_sid) = obter_sids_token_atual()?;

        let mut sids_pacotes: Vec<String> = Vec::with_capacity(nomes.len());
        for nome in nomes {
            sids_pacotes.push(derivar_sid_texto_appcontainer(nome)?);
        }

        // Recusa reparse point em qualquer raiz antes de alterar qualquer ACL.
        let herdaveis = [&pastas.claude, &pastas.terminal, &pastas.plugins];
        let nao_herdaveis = [&pastas.base, &pastas.processos, &pastas.trabalho];
        let mut guardas = Vec::with_capacity(herdaveis.len() + nao_herdaveis.len());
        for pasta in herdaveis.iter().chain(nao_herdaveis.iter()) {
            guardas.push(abrir_diretorio_sem_reparse(pasta)?);
        }

        let mut sids_conceder: Vec<&str> = sids_pacotes.iter().map(String::as_str).collect();
        sids_conceder.push(logon_sid.as_str());

        let rx = (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE).0;
        let heranca_oici = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;

        for pasta in herdaveis {
            aplicar_acls_em_pasta(
                pasta,
                &sids_conceder,
                rx,
                heranca_oici,
                true,
                sid_antigo_remover,
            )?;
        }
        for pasta in nao_herdaveis {
            aplicar_acls_em_pasta(
                pasta,
                &sids_conceder,
                rx,
                NO_INHERITANCE,
                true,
                sid_antigo_remover,
            )?;
        }

        drop(guardas);

        let vagas: VecDeque<String> = nomes.iter().map(|s| (*s).to_string()).collect();
        let total_vagas = vagas.len();

        Ok(Isolamento {
            logon_sid,
            usuario_sid,
            vagas: Arc::new(Mutex::new(vagas)),
            total_vagas,
        })
    }

    impl Isolamento {
        /// SID da sessão de logon atual (`S-1-5-5-...`).
        pub fn logon_sid(&self) -> &str {
            &self.logon_sid
        }

        /// SID do usuário atual.
        pub fn usuario_sid(&self) -> &str {
            &self.usuario_sid
        }

        /// Quantidade de vagas livres no momento.
        pub fn vagas_livres(&self) -> usize {
            self.vagas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
        }

        /// Reserva uma vaga livre e cria (ou recria) o perfil AppContainer correspondente.
        pub fn reservar(&self) -> Result<Vaga, String> {
            let nome = {
                let mut guarda = self.vagas.lock().unwrap_or_else(|e| e.into_inner());
                guarda.pop_front()
            }
            .ok_or_else(|| {
                format!(
                    "nenhuma vaga de isolamento disponível (todas as {} vagas estão em uso)",
                    self.total_vagas
                )
            })?;

            match criar_ou_recriar_perfil(&nome) {
                Ok(sid_texto) => Ok(Vaga {
                    nome,
                    sid_texto,
                    logon_sid: self.logon_sid.clone(),
                    usuario_sid: self.usuario_sid.clone(),
                    vagas: Arc::clone(&self.vagas),
                    cwds_concedidos: Vec::new(),
                    encerrada: false,
                }),
                Err(e) => {
                    let mut guarda = self.vagas.lock().unwrap_or_else(|e| e.into_inner());
                    guarda.push_back(nome);
                    Err(e)
                }
            }
        }
    }

    impl Vaga {
        /// Nome do perfil AppContainer reservado por esta vaga.
        pub fn nome(&self) -> &str {
            &self.nome
        }

        /// Representação textual do SID do AppContainer desta vaga (`S-1-15-2-...`).
        pub fn sid_texto(&self) -> &str {
            &self.sid_texto
        }

        /// Concede Modify herdável para este pacote e o logon SID em `config`, `perfil`, `tmp` e `cwd`
        /// (além de RX sem herança na raiz do processo para travessia), recusando reparse points.
        pub fn conceder(
            &mut self,
            pastas_proc: &PastasDoProcesso,
            cwd: &Path,
        ) -> Result<(), String> {
            if self.encerrada {
                return Err("vaga de isolamento já foi encerrada".into());
            }

            let g_raiz = abrir_diretorio_sem_reparse(&pastas_proc.raiz)?;
            let g_cfg = abrir_diretorio_sem_reparse(&pastas_proc.config)?;
            let g_perf = abrir_diretorio_sem_reparse(&pastas_proc.perfil)?;
            let g_tmp = abrir_diretorio_sem_reparse(&pastas_proc.tmp)?;
            let g_cwd = abrir_diretorio_sem_reparse(cwd)?;

            let sids = [self.sid_texto.as_str(), self.logon_sid.as_str()];
            let rx = (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE).0;
            let modify =
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE).0;
            let heranca_oici = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;

            aplicar_acls_em_pasta(&pastas_proc.raiz, &sids, rx, NO_INHERITANCE, false, None)?;
            aplicar_acls_em_pasta(&pastas_proc.config, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(&pastas_proc.perfil, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(&pastas_proc.tmp, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(cwd, &sids, modify, heranca_oici, false, None)?;

            if !self.cwds_concedidos.iter().any(|p| p == cwd) {
                self.cwds_concedidos.push(cwd.to_path_buf());
            }

            drop((g_raiz, g_cfg, g_perf, g_tmp, g_cwd));
            Ok(())
        }

        /// Variante de `conceder` aceitando diretamente os caminhos `config`, `perfil`, `tmp` e `cwd`.
        pub fn conceder_caminhos(
            &mut self,
            config: &Path,
            perfil: &Path,
            tmp: &Path,
            cwd: &Path,
        ) -> Result<(), String> {
            if self.encerrada {
                return Err("vaga de isolamento já foi encerrada".into());
            }

            let g_cfg = abrir_diretorio_sem_reparse(config)?;
            let g_perf = abrir_diretorio_sem_reparse(perfil)?;
            let g_tmp = abrir_diretorio_sem_reparse(tmp)?;
            let g_cwd = abrir_diretorio_sem_reparse(cwd)?;

            let sids = [self.sid_texto.as_str(), self.logon_sid.as_str()];
            let modify =
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE).0;
            let heranca_oici = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;

            aplicar_acls_em_pasta(config, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(perfil, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(tmp, &sids, modify, heranca_oici, false, None)?;
            aplicar_acls_em_pasta(cwd, &sids, modify, heranca_oici, false, None)?;

            if !self.cwds_concedidos.iter().any(|p| p == cwd) {
                self.cwds_concedidos.push(cwd.to_path_buf());
            }

            drop((g_cfg, g_perf, g_tmp, g_cwd));
            Ok(())
        }

        /// Abre um processo suspenso com token enfraquecido, no AppContainer desta vaga e preso a um
        /// Job Object obrigatório, conferindo `TokenIsAppContainer=1` e usuário deny-only antes de retornar.
        pub fn abrir(
            &self,
            exe: &Path,
            args: &[String],
            cwd: &Path,
            env: &HashMap<String, String>,
        ) -> Result<ProcessoIsolado, String> {
            self.abrir_interno(exe, args, cwd, env, None)
        }

        #[cfg(test)]
        pub(super) fn abrir_com_falha_simulada_do_job(
            &self,
            exe: &Path,
            args: &[String],
            cwd: &Path,
            env: &HashMap<String, String>,
            falha: FalhaJobSimulada,
            pid_observado: &mut Option<u32>,
        ) -> Result<ProcessoIsolado, String> {
            self.abrir_interno(exe, args, cwd, env, Some((falha, pid_observado)))
        }

        fn abrir_interno(
            &self,
            exe: &Path,
            args: &[String],
            cwd: &Path,
            env: &HashMap<String, String>,
            #[cfg(test)] simulacao_job: Option<(FalhaJobSimulada, &mut Option<u32>)>,
            #[cfg(not(test))] _simulacao_job: Option<()>,
        ) -> Result<ProcessoIsolado, String> {
            if self.encerrada {
                return Err("vaga de isolamento já foi encerrada".into());
            }

            let exe_w = caminho_para_utf16_nulo(exe)?;
            let cwd_w = caminho_para_utf16_nulo(cwd)?;
            let mut cmd_w = montar_linha_de_comando(exe, args)?;
            let env_w = montar_bloco_ambiente(env)?;

            let token_enfraquecido =
                criar_token_enfraquecido(&self.usuario_sid, &self.logon_sid, &self.sid_texto)?;

            let (stdin_leitura, stdin_escrita) = criar_pipe_para_filho(true)?;
            let (stdout_leitura, stdout_escrita) = criar_pipe_para_filho(false)?;
            let (stderr_leitura, stderr_escrita) = criar_pipe_para_filho(false)?;

            let mut attr_size = 0usize;
            unsafe {
                let _ = InitializeProcThreadAttributeList(None, 2, None, &mut attr_size);
            }
            if attr_size == 0 {
                return Err("InitializeProcThreadAttributeList retornou tamanho zero".into());
            }

            let mut attr_buf = vec![0usize; attr_size.div_ceil(std::mem::size_of::<usize>())];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast());
            unsafe {
                InitializeProcThreadAttributeList(Some(attr_list), 2, None, &mut attr_size)
                    .map_err(|e| format!("InitializeProcThreadAttributeList falhou: {e}"))?;
            }
            let attr_guard = AttrListGuard(attr_list);

            let pacote_sid = converter_texto_para_sid(&self.sid_texto)?;
            let mut cap_sid = PSID::default();
            unsafe {
                ConvertStringSidToSidW(SID_CAPABILITY_INTERNET_CLIENT, &mut cap_sid).map_err(
                    |e| format!("ConvertStringSidToSidW(internetClient) falhou: {e}"),
                )?;
            }
            let _cap_sid_guard = LocalMemGuard(HLOCAL(cap_sid.0));

            let mut cap_attr = SID_AND_ATTRIBUTES {
                Sid: cap_sid,
                Attributes: SE_GROUP_ENABLED as u32,
            };
            let sec_caps = SECURITY_CAPABILITIES {
                AppContainerSid: pacote_sid.psid(),
                Capabilities: &mut cap_attr,
                CapabilityCount: 1,
                Reserved: 0,
            };

            let handles_filho = [stdin_leitura.0, stdout_escrita.0, stderr_escrita.0];

            unsafe {
                UpdateProcThreadAttribute(
                    attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                    Some((&sec_caps as *const SECURITY_CAPABILITIES).cast()),
                    std::mem::size_of::<SECURITY_CAPABILITIES>(),
                    None,
                    None,
                )
                .map_err(|e| {
                    format!("UpdateProcThreadAttribute(SECURITY_CAPABILITIES) falhou: {e}")
                })?;

                UpdateProcThreadAttribute(
                    attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    Some(handles_filho.as_ptr().cast()),
                    std::mem::size_of_val(&handles_filho),
                    None,
                    None,
                )
                .map_err(|e| format!("UpdateProcThreadAttribute(HANDLE_LIST) falhou: {e}"))?;
            }

            let mut si = STARTUPINFOEXW::default();
            si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = stdin_leitura.0;
            si.StartupInfo.hStdOutput = stdout_escrita.0;
            si.StartupInfo.hStdError = stderr_escrita.0;
            si.lpAttributeList = attr_list;

            let flags = EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT;

            let mut pi = PROCESS_INFORMATION::default();
            let criou = unsafe {
                CreateProcessAsUserW(
                    Some(token_enfraquecido.0),
                    PCWSTR(exe_w.as_ptr()),
                    Some(PWSTR(cmd_w.as_mut_ptr())),
                    None,
                    None,
                    true,
                    flags,
                    Some(env_w.as_ptr().cast()),
                    PCWSTR(cwd_w.as_ptr()),
                    &si.StartupInfo,
                    &mut pi,
                )
            };

            drop(attr_guard);
            drop(token_enfraquecido);
            drop(stdin_leitura);
            drop(stdout_escrita);
            drop(stderr_escrita);

            criou.map_err(|e| {
                format!("CreateProcessAsUserW falhou para '{}': {e}", exe.display())
            })?;

            let processo_guard = HandleSeguro(pi.hProcess);
            let thread_guard = HandleSeguro(pi.hThread);

            #[cfg(test)]
            let falha_simulada = match simulacao_job {
                Some((falha, pid_out)) => {
                    *pid_out = Some(pi.dwProcessId);
                    Some(falha)
                }
                None => None,
            };

            let job_guard = match criar_e_associar_job(
                processo_guard.0,
                #[cfg(test)]
                falha_simulada,
            ) {
                Ok(job) => job,
                Err(e) => {
                    encerrar_processo_suspenso(processo_guard.0);
                    return Err(e);
                }
            };

            if let Err(e) = conferir_token_filho(processo_guard.0, &self.usuario_sid) {
                unsafe {
                    let _ = TerminateJobObject(job_guard.0, 1);
                }
                encerrar_processo_suspenso(processo_guard.0);
                return Err(e);
            }

            let stdin = unsafe { std::fs::File::from_raw_handle(stdin_escrita.into_raw().0) };
            let stdout = unsafe { std::fs::File::from_raw_handle(stdout_leitura.into_raw().0) };
            let stderr = unsafe { std::fs::File::from_raw_handle(stderr_leitura.into_raw().0) };

            Ok(ProcessoIsolado {
                pid: pi.dwProcessId,
                processo: processo_guard.into_raw(),
                thread: thread_guard.into_raw(),
                job: Mutex::new(job_guard.into_raw()),
                stdin: Some(tokio::fs::File::from_std(stdin)),
                stdout: Some(tokio::fs::File::from_std(stdout)),
                stderr: Some(tokio::fs::File::from_std(stderr)),
            })
        }

        /// Remove a ACE deste pacote dos `cwd`s concedidos, apaga o perfil AppContainer e devolve a vaga.
        pub fn encerrar(mut self) -> Result<(), String> {
            self.encerrar_interno()
        }

        fn encerrar_interno(&mut self) -> Result<(), String> {
            if self.encerrada {
                return Ok(());
            }
            self.encerrada = true;

            let mut erros = Vec::new();
            let cwds = std::mem::take(&mut self.cwds_concedidos);
            for cwd in cwds {
                if let Err(e) = remover_sid_de_pasta_se_existir(&cwd, &self.sid_texto) {
                    erros.push(e);
                }
            }

            if let Err(e) = remover_perfil_se_existir(&self.nome) {
                erros.push(e);
            }

            {
                let mut guarda = self.vagas.lock().unwrap_or_else(|e| e.into_inner());
                guarda.push_back(self.nome.clone());
            }

            if erros.is_empty() {
                Ok(())
            } else {
                Err(erros.join("; "))
            }
        }
    }

    impl ProcessoIsolado {
        /// Identificador de processo (PID) no Windows.
        pub fn pid(&self) -> u32 {
            self.pid
        }

        /// Retoma a thread principal criada suspensa e fecha o handle da thread.
        pub fn retomar(&mut self) -> Result<(), String> {
            if self.thread.is_invalid() {
                return Err("thread do processo já foi retomada ou fechada".into());
            }
            let prev = unsafe { ResumeThread(self.thread) };
            if prev == u32::MAX {
                let err = WinError::from_win32();
                return Err(format!("ResumeThread falhou: {err}"));
            }
            unsafe {
                let _ = CloseHandle(self.thread);
            }
            self.thread = HANDLE::default();
            Ok(())
        }

        /// Encerra imediatamente o processo e todos os seus descendentes via `TerminateJobObject`.
        pub fn matar(&self) -> Result<(), String> {
            let job = {
                let guarda = self.job.lock().unwrap_or_else(|e| e.into_inner());
                *guarda
            };

            if !job.is_invalid() {
                let res = unsafe { TerminateJobObject(job, 1) };
                if let Err(err) = res {
                    if !self.processo.is_invalid() {
                        let mut codigo = 0u32;
                        if unsafe { GetExitCodeProcess(self.processo, &mut codigo) }.is_ok()
                            && codigo != STILL_ACTIVE.0 as u32
                        {
                            return Ok(());
                        }
                    }
                    return Err(format!("TerminateJobObject falhou: {err}"));
                }
                return Ok(());
            }

            if self.processo.is_invalid() {
                return Ok(());
            }
            unsafe {
                if let Err(err) = TerminateProcess(self.processo, 1) {
                    let mut codigo = 0u32;
                    if GetExitCodeProcess(self.processo, &mut codigo).is_ok()
                        && codigo != STILL_ACTIVE.0 as u32
                    {
                        return Ok(());
                    }
                    return Err(format!("TerminateProcess falhou: {err}"));
                }
            }
            Ok(())
        }

        /// Fecha o handle do Job Object associado ao processo (acionando `KILL_ON_JOB_CLOSE`).
        pub fn fechar_job(&self) {
            let mut guarda = self.job.lock().unwrap_or_else(|e| e.into_inner());
            if !guarda.is_invalid() {
                unsafe {
                    let _ = CloseHandle(*guarda);
                }
                *guarda = HANDLE::default();
            }
        }

        /// Aguarda o término do processo e retorna o código de saída.
        pub async fn esperar(&self) -> Result<Option<i32>, String> {
            if self.processo.is_invalid() {
                return Err("handle do processo inválido".into());
            }

            // Em bloco próprio: o HANDLE cru não é Send e não pode viver através do `.await`.
            let guard = {
                let mut duplicado = HANDLE::default();
                unsafe {
                    let atual = GetCurrentProcess();
                    DuplicateHandle(
                        atual,
                        self.processo,
                        atual,
                        &mut duplicado,
                        0,
                        false,
                        DUPLICATE_SAME_ACCESS,
                    )
                    .map_err(|e| format!("DuplicateHandle falhou: {e}"))?;
                }
                HandleSeguro(duplicado)
            };

            tokio::task::spawn_blocking(move || {
                let guard = guard;
                let espera = unsafe { WaitForSingleObject(guard.0, INFINITE) };
                if espera != WAIT_OBJECT_0 {
                    let err = WinError::from_win32();
                    return Err(format!("WaitForSingleObject falhou ({}): {err}", espera.0));
                }
                let mut codigo = 0u32;
                unsafe {
                    GetExitCodeProcess(guard.0, &mut codigo)
                        .map_err(|e| format!("GetExitCodeProcess falhou: {e}"))?;
                }
                Ok(Some(codigo as i32))
            })
            .await
            .map_err(|e| format!("falha ao aguardar tarefa de espera do processo: {e}"))?
        }
    }

    struct SidLocal {
        raw: PSID,
    }

    impl SidLocal {
        fn psid(&self) -> PSID {
            self.raw
        }
    }

    impl Drop for SidLocal {
        fn drop(&mut self) {
            if !self.raw.is_invalid() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.raw.0)));
                }
                self.raw = PSID::default();
            }
        }
    }

    fn converter_texto_para_sid(sid_texto: &str) -> Result<SidLocal, String> {
        let w = para_utf16_nulo(sid_texto)?;
        let mut psid = PSID::default();
        unsafe {
            ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut psid)
                .map_err(|e| format!("ConvertStringSidToSidW('{sid_texto}') falhou: {e}"))?;
        }
        Ok(SidLocal { raw: psid })
    }

    fn derivar_sid_texto_appcontainer(nome: &str) -> Result<String, String> {
        let nome_w = para_utf16_nulo(nome)?;
        let sid = unsafe {
            DeriveAppContainerSidFromAppContainerName(PCWSTR(nome_w.as_ptr())).map_err(|e| {
                format!("DeriveAppContainerSidFromAppContainerName('{nome}') falhou: {e}")
            })?
        };
        let _guard = SidGuard(sid);
        sid_para_texto(sid)
    }

    fn criar_ou_recriar_perfil(nome: &str) -> Result<String, String> {
        let nome_w = para_utf16_nulo(nome)?;
        let hresult_ja_existe = HRESULT::from_win32(ERROR_ALREADY_EXISTS.0);

        let sid = match unsafe {
            CreateAppContainerProfile(
                PCWSTR(nome_w.as_ptr()),
                w!("Haxys Flow"),
                w!("Motor do Haxys Flow"),
                None,
            )
        } {
            Ok(sid) => sid,
            Err(err) if err.code() == hresult_ja_existe => {
                remover_perfil_se_existir(nome)?;
                unsafe {
                    CreateAppContainerProfile(
                        PCWSTR(nome_w.as_ptr()),
                        w!("Haxys Flow"),
                        w!("Motor do Haxys Flow"),
                        None,
                    )
                    .map_err(|e| format!("falha ao recriar perfil AppContainer '{nome}': {e}"))?
                }
            }
            Err(err) => {
                return Err(format!(
                    "falha ao criar perfil AppContainer '{nome}': {err}"
                ));
            }
        };

        let _guard = SidGuard(sid);
        sid_para_texto(sid)
    }

    pub(super) fn remover_perfil_se_existir(nome: &str) -> Result<(), String> {
        let nome_w = para_utf16_nulo(nome)?;
        let res = unsafe { DeleteAppContainerProfile(PCWSTR(nome_w.as_ptr())) };
        match res {
            Ok(()) => Ok(()),
            Err(e)
                if e.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0)
                    || e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0)
                    || e.code() == HRESULT::from_win32(ERROR_PATH_NOT_FOUND.0) =>
            {
                Ok(())
            }
            Err(e) => Err(format!("falha ao remover perfil AppContainer '{nome}': {e}")),
        }
    }

    fn ler_token_info(
        token: HANDLE,
        classe: TOKEN_INFORMATION_CLASS,
    ) -> Result<Vec<u64>, String> {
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
        let mut buf = vec![0u64; (necessario as usize).div_ceil(std::mem::size_of::<u64>())];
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

    fn obter_sids_token_atual() -> Result<(String, String), String> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|e| format!("OpenProcessToken falhou: {e}"))?;
        let token_guard = HandleSeguro(token);

        let user_buf = ler_token_info(token_guard.0, TokenUser)?;
        let user_sid = unsafe { (*(user_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let usuario_sid = sid_para_texto(user_sid)?;

        let groups_buf = ler_token_info(token_guard.0, TokenGroups)?;
        let groups = unsafe { &*(groups_buf.as_ptr() as *const TOKEN_GROUPS) };
        let slice = unsafe {
            std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
        };
        let logon_flag = SE_GROUP_LOGON_ID as u32;
        let logon_group = slice
            .iter()
            .find(|g| (g.Attributes & logon_flag) == logon_flag)
            .ok_or_else(|| "SID da sessão de logon (SE_GROUP_LOGON_ID) ausente no token".to_string())?;
        let logon_sid = sid_para_texto(logon_group.Sid)?;

        Ok((usuario_sid, logon_sid))
    }

    fn criar_token_enfraquecido(
        usuario_sid: &str,
        logon_sid: &str,
        pacote_sid: &str,
    ) -> Result<HandleSeguro, String> {
        let mut token_atual = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token_atual) }
            .map_err(|e| format!("OpenProcessToken(self) falhou: {e}"))?;
        let token_atual = HandleSeguro(token_atual);

        let user_sid = converter_texto_para_sid(usuario_sid)?;
        let disable = [SID_AND_ATTRIBUTES {
            Sid: user_sid.psid(),
            Attributes: 0,
        }];

        let mut token_restrito = HANDLE::default();
        unsafe {
            CreateRestrictedToken(
                token_atual.0,
                DISABLE_MAX_PRIVILEGE,
                Some(&disable),
                None,
                None,
                &mut token_restrito,
            )
        }
        .map_err(|e| format!("CreateRestrictedToken falhou: {e}"))?;
        let token_restrito = HandleSeguro(token_restrito);

        let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;{logon_sid})(A;;GA;;;{pacote_sid})");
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
        .map_err(|e| format!("ConvertStringSecurityDescriptorToSecurityDescriptorW falhou: {e}"))?;
        let _sd_guard = LocalMemGuard(HLOCAL(sd.0));

        let mut dacl_presente = BOOL::default();
        let mut dacl_padrao = BOOL::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        unsafe {
            GetSecurityDescriptorDacl(sd, &mut dacl_presente, &mut dacl, &mut dacl_padrao)
        }
        .map_err(|e| format!("GetSecurityDescriptorDacl falhou: {e}"))?;
        if !dacl_presente.as_bool() || dacl.is_null() {
            return Err("DACL padrão gerada pelo SDDL está ausente ou nula".into());
        }

        let default_dacl = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
        unsafe {
            SetTokenInformation(
                token_restrito.0,
                TokenDefaultDacl,
                (&default_dacl as *const TOKEN_DEFAULT_DACL).cast(),
                std::mem::size_of::<TOKEN_DEFAULT_DACL>() as u32,
            )
        }
        .map_err(|e| format!("SetTokenInformation(TokenDefaultDacl) falhou: {e}"))?;

        Ok(token_restrito)
    }

    fn criar_e_associar_job(
        processo: HANDLE,
        #[cfg(test)] falha_simulada: Option<FalhaJobSimulada>,
    ) -> Result<HandleSeguro, String> {
        #[cfg(test)]
        if matches!(falha_simulada, Some(FalhaJobSimulada::Criar)) {
            return Err("falha simulada ao criar Job Object".into());
        }

        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|e| format!("CreateJobObjectW falhou: {e}"))?;
        let job_guard = HandleSeguro(job);

        #[cfg(test)]
        if matches!(falha_simulada, Some(FalhaJobSimulada::Configurar)) {
            return Err("falha simulada ao configurar Job Object".into());
        }

        let mut limites = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limites.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_JOB_MEMORY;
        limites.BasicLimitInformation.ActiveProcessLimit = LIMITE_PROCESSOS_ATIVOS_JOB;
        limites.JobMemoryLimit = LIMITE_MEMORIA_JOB_BYTES;

        unsafe {
            SetInformationJobObject(
                job_guard.0,
                JobObjectExtendedLimitInformation,
                (&limites as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(|e| format!("SetInformationJobObject(ExtendedLimit) falhou: {e}"))?;

        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT(JOB_UILIMIT_ALL_MASK),
        };
        unsafe {
            SetInformationJobObject(
                job_guard.0,
                JobObjectBasicUIRestrictions,
                (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            )
        }
        .map_err(|e| format!("SetInformationJobObject(UIRestrictions) falhou: {e}"))?;

        #[cfg(test)]
        if matches!(falha_simulada, Some(FalhaJobSimulada::Associar)) {
            return Err("falha simulada ao associar processo ao Job Object".into());
        }

        unsafe { AssignProcessToJobObject(job_guard.0, processo) }
            .map_err(|e| format!("AssignProcessToJobObject falhou: {e}"))?;

        Ok(job_guard)
    }

    fn encerrar_processo_suspenso(processo: HANDLE) {
        if processo.is_invalid() {
            return;
        }
        unsafe {
            let _ = TerminateProcess(processo, 1);
            let _ = WaitForSingleObject(processo, 5000);
        }
    }

    fn conferir_token_filho(processo: HANDLE, usuario_sid_texto: &str) -> Result<(), String> {
        let mut token_filho = HANDLE::default();
        unsafe { OpenProcessToken(processo, TOKEN_QUERY, &mut token_filho) }
            .map_err(|e| format!("OpenProcessToken(filho) falhou: {e}"))?;
        let token_guard = HandleSeguro(token_filho);

        let mut eh_appcontainer: u32 = 0;
        let mut retorno: u32 = 0;
        unsafe {
            GetTokenInformation(
                token_guard.0,
                TokenIsAppContainer,
                Some((&mut eh_appcontainer as *mut u32).cast()),
                std::mem::size_of::<u32>() as u32,
                &mut retorno,
            )
        }
        .map_err(|e| format!("GetTokenInformation(TokenIsAppContainer) falhou: {e}"))?;

        if eh_appcontainer != 1 {
            return Err(format!(
                "token do processo filho não é AppContainer (TokenIsAppContainer={eh_appcontainer})"
            ));
        }

        let usuario_sid = converter_texto_para_sid(usuario_sid_texto)?;
        let user_buf = ler_token_info(token_guard.0, TokenUser)?;
        let token_user = unsafe { &*(user_buf.as_ptr() as *const TOKEN_USER) };
        let user_ok = unsafe { EqualSid(token_user.User.Sid, usuario_sid.psid()) }.is_ok()
            && (token_user.User.Attributes & (SE_GROUP_USE_FOR_DENY_ONLY as u32)) != 0
            && (token_user.User.Attributes & (SE_GROUP_ENABLED as u32)) == 0;
        if !user_ok {
            return Err(
                "SID do usuário não está deny-only (SE_GROUP_USE_FOR_DENY_ONLY) no token do filho"
                    .into(),
            );
        }

        // Defesa adicional: garante que o SID do usuário não aparece habilitado em TokenGroups.
        let grupos_buf = ler_token_info(token_guard.0, TokenGroups)?;
        let grupos = unsafe { &*(grupos_buf.as_ptr() as *const TOKEN_GROUPS) };
        let slice = unsafe {
            std::slice::from_raw_parts(grupos.Groups.as_ptr(), grupos.GroupCount as usize)
        };
        if slice.iter().any(|g| {
            unsafe { EqualSid(g.Sid, usuario_sid.psid()) }.is_ok()
                && (g.Attributes & (SE_GROUP_ENABLED as u32)) != 0
        }) {
            return Err("SID do usuário apareceu habilitado em TokenGroups do filho".into());
        }

        Ok(())
    }

    fn abrir_diretorio_sem_reparse(caminho: &Path) -> Result<File, String> {
        let meta = std::fs::symlink_metadata(caminho).map_err(|e| {
            format!(
                "falha ao inspecionar diretório '{}' antes de ajustar ACL: {e}",
                caminho.display()
            )
        })?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado antes de alterar ACL em '{}'",
                caminho.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        let dir = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(caminho)
            .map_err(|e| format!("falha ao abrir diretório '{}': {e}", caminho.display()))?;

        let meta_handle = dir
            .metadata()
            .map_err(|e| format!("falha ao inspecionar diretório '{}': {e}", caminho.display()))?;
        let attrs = meta_handle.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point recusado antes de alterar ACL em '{}'",
                caminho.display()
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || !meta_handle.is_dir() {
            return Err(format!(
                "caminho '{}' não é um diretório regular",
                caminho.display()
            ));
        }

        Ok(dir)
    }

    fn extrair_sid_da_ace(ace_ptr: *const core::ffi::c_void, header: &ACE_HEADER) -> Option<PSID> {
        let tipo = u32::from(header.AceType);
        if tipo == ACCESS_ALLOWED_ACE_TYPE || tipo == ACCESS_DENIED_ACE_TYPE {
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
            if unsafe { IsValidSid(sid) }.as_bool() {
                return Some(sid);
            }
        }
        None
    }

    fn limpar_aces_antigas(
        dacl: *mut ACL,
        protegida: bool,
        remover_logons: bool,
        sid_extra_remover: Option<&str>,
        pasta: &Path,
    ) -> Result<(), String> {
        if dacl.is_null() {
            return Ok(());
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
        .map_err(|e| format!("GetAclInformation falhou para '{}': {e}", pasta.display()))?;

        let extra_sid = match sid_extra_remover {
            Some(s) => Some(converter_texto_para_sid(s)?),
            None => None,
        };

        for idx in (0..size_info.AceCount).rev() {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl, idx, &mut ace_ptr) }
                .map_err(|e| format!("GetAce({idx}) falhou para '{}': {e}", pasta.display()))?;
            let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
            let eh_herdada = (header.AceFlags & (INHERITED_ACE.0 as u8)) != 0;

            let mut deve_remover = !protegida && eh_herdada;
            if !deve_remover && (remover_logons || extra_sid.is_some()) {
                if let Some(sid) = extrair_sid_da_ace(ace_ptr, header) {
                    if let Some(ref extra) = extra_sid {
                        if unsafe { EqualSid(sid, extra.psid()) }.is_ok() {
                            deve_remover = true;
                        }
                    }
                    if !deve_remover && remover_logons {
                        if let Ok(texto) = sid_para_texto(sid) {
                            if texto.starts_with("S-1-5-5-") {
                                deve_remover = true;
                            }
                        }
                    }
                }
            }

            if deve_remover {
                unsafe { DeleteAce(dacl, idx) }.map_err(|e| {
                    format!("DeleteAce({idx}) falhou para '{}': {e}", pasta.display())
                })?;
            }
        }

        Ok(())
    }

    fn ler_dacl_e_protecao(pasta: &Path) -> Result<(LocalMemGuard, *mut ACL, bool), String> {
        let pasta_w = caminho_para_utf16_nulo(pasta)?;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let err = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(pasta_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl as *mut _),
                None,
                &mut sd,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "GetNamedSecurityInfoW falhou para '{}': {:?}",
                pasta.display(),
                err
            ));
        }
        let sd_guard = LocalMemGuard(HLOCAL(sd.0));

        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }.map_err(|e| {
            format!(
                "GetSecurityDescriptorControl falhou para '{}': {e}",
                pasta.display()
            )
        })?;
        let protegida = (control & SE_DACL_PROTECTED.0) != 0;

        Ok((sd_guard, dacl, protegida))
    }

    fn gravar_dacl(pasta: &Path, nova_dacl: *const ACL, protegida: bool) -> Result<(), String> {
        let pasta_w = caminho_para_utf16_nulo(pasta)?;
        let flags = if protegida {
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            DACL_SECURITY_INFORMATION
        };
        let err = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(pasta_w.as_ptr()),
                SE_FILE_OBJECT,
                flags,
                None,
                None,
                Some(nova_dacl),
                None,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "SetNamedSecurityInfoW falhou para '{}': {:?}",
                pasta.display(),
                err
            ));
        }
        Ok(())
    }

    fn aplicar_acls_em_pasta(
        pasta: &Path,
        sids_texto: &[&str],
        permissoes: u32,
        heranca: ACE_FLAGS,
        remover_logons: bool,
        sid_extra_remover: Option<&str>,
    ) -> Result<(), String> {
        let (_sd_guard, old_dacl, protegida) = ler_dacl_e_protecao(pasta)?;
        limpar_aces_antigas(old_dacl, protegida, remover_logons, sid_extra_remover, pasta)?;

        let mut sids = Vec::with_capacity(sids_texto.len());
        for s in sids_texto {
            sids.push(converter_texto_para_sid(s)?);
        }

        let entries: Vec<EXPLICIT_ACCESS_W> = sids
            .iter()
            .map(|sid| EXPLICIT_ACCESS_W {
                grfAccessPermissions: permissoes,
                grfAccessMode: SET_ACCESS,
                grfInheritance: heranca,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: PWSTR(sid.psid().0.cast()),
                },
            })
            .collect();

        let mut nova_dacl: *mut ACL = std::ptr::null_mut();
        let old_opt = if old_dacl.is_null() {
            None
        } else {
            Some(old_dacl.cast_const())
        };
        let err = unsafe { SetEntriesInAclW(Some(&entries), old_opt, &mut nova_dacl) };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "SetEntriesInAclW falhou para '{}': {:?}",
                pasta.display(),
                err
            ));
        }
        let _acl_guard = LocalMemGuard(HLOCAL(nova_dacl.cast()));

        gravar_dacl(pasta, nova_dacl.cast_const(), protegida)
    }

    fn remover_sid_de_pasta_se_existir(pasta: &Path, sid_texto: &str) -> Result<(), String> {
        match std::fs::symlink_metadata(pasta) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(format!(
                    "falha ao inspecionar '{}' para remover ACE: {e}",
                    pasta.display()
                ));
            }
        }

        let _guarda = abrir_diretorio_sem_reparse(pasta)?;
        let (_sd_guard, old_dacl, protegida) = ler_dacl_e_protecao(pasta)?;
        limpar_aces_antigas(old_dacl, protegida, false, Some(sid_texto), pasta)?;

        let sid = converter_texto_para_sid(sid_texto)?;
        let entries = [EXPLICIT_ACCESS_W {
            grfAccessPermissions: 0,
            grfAccessMode: REVOKE_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: PWSTR(sid.psid().0.cast()),
            },
        }];

        let mut nova_dacl: *mut ACL = std::ptr::null_mut();
        let old_opt = if old_dacl.is_null() {
            None
        } else {
            Some(old_dacl.cast_const())
        };
        let err = unsafe { SetEntriesInAclW(Some(&entries), old_opt, &mut nova_dacl) };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "SetEntriesInAclW(REVOKE_ACCESS) falhou para '{}': {:?}",
                pasta.display(),
                err
            ));
        }
        let _acl_guard = LocalMemGuard(HLOCAL(nova_dacl.cast()));

        gravar_dacl(pasta, nova_dacl.cast_const(), protegida)
    }

    fn criar_pipe_para_filho(
        filho_le: bool,
    ) -> Result<(HandleSeguro, HandleSeguro), String> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut leitura = HANDLE::default();
        let mut escrita = HANDLE::default();
        unsafe {
            CreatePipe(&mut leitura, &mut escrita, Some(&sa), 0)
                .map_err(|e| format!("CreatePipe falhou: {e}"))?;
        }
        let leitura = HandleSeguro(leitura);
        let escrita = HandleSeguro(escrita);

        let ponta_pai = if filho_le { escrita.0 } else { leitura.0 };
        unsafe {
            SetHandleInformation(ponta_pai, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
                .map_err(|e| format!("SetHandleInformation falhou: {e}"))?;
        }
        Ok((leitura, escrita))
    }

    pub(super) fn sid_para_texto(sid: PSID) -> Result<String, String> {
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

    fn para_utf16_nulo(s: &str) -> Result<Vec<u16>, String> {
        if s.contains('\0') {
            return Err("string contém byte nulo inesperado".into());
        }
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        Ok(v)
    }

    fn caminho_para_utf16_nulo(p: &Path) -> Result<Vec<u16>, String> {
        let mut v: Vec<u16> = p.as_os_str().encode_wide().collect();
        if v.contains(&0) {
            return Err(format!("caminho contém byte nulo: '{}'", p.display()));
        }
        v.push(0);
        Ok(v)
    }

    pub(super) fn diretorio_sistema() -> PathBuf {
        let mut buf = vec![0u16; 260];
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len > 0 && len < buf.len() {
            return PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
        }
        if len >= buf.len() {
            let mut buf_maior = vec![0u16; len + 1];
            let len2 = unsafe { GetSystemDirectoryW(Some(&mut buf_maior)) } as usize;
            if len2 > 0 && len2 < buf_maior.len() {
                return PathBuf::from(std::ffi::OsString::from_wide(&buf_maior[..len2]));
            }
        }
        if let Some(root) = std::env::var_os("SystemRoot") {
            return PathBuf::from(root).join("System32");
        }
        PathBuf::from(r"C:\Windows\System32")
    }

    #[cfg(test)]
    pub(super) fn dacl_contem_sid(pasta: &Path, sid_texto: &str) -> Result<bool, String> {
        let (_sd_guard, dacl, _) = ler_dacl_e_protecao(pasta)?;
        if dacl.is_null() {
            return Ok(false);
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
        .map_err(|e| format!("GetAclInformation falhou para '{}': {e}", pasta.display()))?;

        let alvo = converter_texto_para_sid(sid_texto)?;
        for idx in 0..size_info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl, idx, &mut ace_ptr) }
                .map_err(|e| format!("GetAce({idx}) falhou para '{}': {e}", pasta.display()))?;
            let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
            if let Some(sid) = extrair_sid_da_ace(ace_ptr, header) {
                if unsafe { EqualSid(sid, alvo.psid()) }.is_ok() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    #[cfg(test)]
    pub(super) fn conceder_sid_teste_na_dacl(pasta: &Path, sid_texto: &str) -> Result<(), String> {
        let rx = (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE).0;
        aplicar_acls_em_pasta(pasta, &[sid_texto], rx, NO_INHERITANCE, false, None)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::collections::HashMap;
    use std::path::Path;

    use super::{Pastas, PastasDoProcesso};

    pub struct Isolamento;

    pub struct Vaga;

    pub struct ProcessoIsolado {
        pub stdin: Option<tokio::fs::File>,
        pub stdout: Option<tokio::fs::File>,
        pub stderr: Option<tokio::fs::File>,
    }

    pub fn preparar(_pastas: &Pastas) -> Result<Isolamento, String> {
        Err("isolamento AppContainer disponível apenas no Windows".into())
    }

    pub fn preparar_com_nomes(_nomes: &[&str], _pastas: &Pastas) -> Result<Isolamento, String> {
        Err("isolamento AppContainer disponível apenas no Windows".into())
    }

    impl Isolamento {
        pub fn logon_sid(&self) -> &str {
            ""
        }

        pub fn usuario_sid(&self) -> &str {
            ""
        }

        pub fn vagas_livres(&self) -> usize {
            0
        }

        pub fn reservar(&self) -> Result<Vaga, String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }
    }

    impl Vaga {
        pub fn nome(&self) -> &str {
            ""
        }

        pub fn sid_texto(&self) -> &str {
            ""
        }

        pub fn conceder(
            &mut self,
            _pastas_proc: &PastasDoProcesso,
            _cwd: &Path,
        ) -> Result<(), String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }

        pub fn conceder_caminhos(
            &mut self,
            _config: &Path,
            _perfil: &Path,
            _tmp: &Path,
            _cwd: &Path,
        ) -> Result<(), String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }

        pub fn abrir(
            &self,
            _exe: &Path,
            _args: &[String],
            _cwd: &Path,
            _env: &HashMap<String, String>,
        ) -> Result<ProcessoIsolado, String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }

        pub fn encerrar(self) -> Result<(), String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }
    }

    impl ProcessoIsolado {
        pub fn pid(&self) -> u32 {
            0
        }

        pub fn retomar(&mut self) -> Result<(), String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }

        pub fn matar(&self) -> Result<(), String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }

        pub fn fechar_job(&self) {}

        pub async fn esperar(&self) -> Result<Option<i32>, String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }
    }
}

pub use imp::{preparar, preparar_com_nomes, Isolamento, ProcessoIsolado, Vaga};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nomes_fixos_tem_seis_agentes() {
        assert_eq!(
            NOMES,
            [
                "HaxysFlow.Agente.1",
                "HaxysFlow.Agente.2",
                "HaxysFlow.Agente.3",
                "HaxysFlow.Agente.4",
                "HaxysFlow.Agente.5",
                "HaxysFlow.Agente.6",
            ]
        );
    }

    #[test]
    fn citar_argumento_aplica_regras_msvcrt() {
        assert_eq!(citar_argumento(""), "\"\"");
        assert_eq!(citar_argumento("simples"), "simples");
        assert_eq!(citar_argumento("--version"), "--version");
        assert_eq!(citar_argumento(r"C:\pasta\arquivo.txt"), r"C:\pasta\arquivo.txt");
        assert_eq!(citar_argumento("com espaco"), "\"com espaco\"");
        assert_eq!(citar_argumento("tab\taqui"), "\"tab\taqui\"");
        assert_eq!(citar_argumento(r#"a"b"#), r#""a\"b""#);
        assert_eq!(citar_argumento(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(
            citar_argumento(r"C:\pasta com espaco\"),
            r#""C:\pasta com espaco\\""#
        );
        assert_eq!(citar_argumento(r#"a\\b c"#), r#""a\\b c""#);
    }

    #[test]
    fn bloco_ambiente_ordena_sem_diferenciar_maiusculas() {
        let mut env = HashMap::new();
        env.insert("zeta".into(), "1".into());
        env.insert("Alpha".into(), "2".into());
        env.insert("PATH".into(), r"C:\Windows\System32".into());

        let bloco = montar_bloco_ambiente(&env).unwrap();
        let texto = String::from_utf16(&bloco).unwrap();
        assert_eq!(texto, "Alpha=2\0PATH=C:\\Windows\\System32\0zeta=1\0\0");
    }

    #[cfg(windows)]
    mod windows_tests {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
        use windows::Win32::System::IO::DeviceIoControl;
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
        };

        use super::*;

        static CONTADOR_TESTE: AtomicU64 = AtomicU64::new(0);

        struct CenarioTeste {
            nomes: Vec<String>,
            raiz: PathBuf,
            pastas: Pastas,
        }

        impl CenarioTeste {
            fn novo(rotulo: &str) -> Self {
                let seq = CONTADOR_TESTE.fetch_add(1, Ordering::Relaxed);
                let ns = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    % 1_000_000_000;
                let pid = std::process::id();
                let sufixo = format!("{rotulo}-{pid}-{seq}-{ns}");
                let raiz = PathBuf::from(format!(r"C:\HaxysFlow-teste-{sufixo}"));
                let _ = std::fs::remove_dir_all(&raiz);

                let pastas = Pastas::de_base(raiz.join("motor"));
                pastas.criar_todas().expect("criar pastas de teste");

                let nomes = (1..=6)
                    .map(|i| format!("HaxysFlow.Teste.{pid}.{seq}.{ns}.{i}"))
                    .collect();

                Self {
                    nomes,
                    raiz,
                    pastas,
                }
            }

            fn preparar(&self) -> Isolamento {
                let refs: Vec<&str> = self.nomes.iter().map(String::as_str).collect();
                preparar_com_nomes(&refs, &self.pastas).expect("preparar_com_nomes deve ter sucesso")
            }
        }

        impl Drop for CenarioTeste {
            fn drop(&mut self) {
                for nome in &self.nomes {
                    let _ = imp::remover_perfil_se_existir(nome);
                }
                let _ = std::fs::remove_dir_all(&self.raiz);
            }
        }

        fn env_para_processo(proc_pastas: &PastasDoProcesso) -> HashMap<String, String> {
            let mut env = HashMap::new();
            let sys = imp::diretorio_sistema();
            if let Some(root) = std::env::var_os("SystemRoot") {
                let root_str = root.to_string_lossy().into_owned();
                env.insert("SystemRoot".into(), root_str.clone());
                env.insert("windir".into(), root_str);
            }
            env.insert("PATH".into(), sys.to_string_lossy().into_owned());
            env.insert("TEMP".into(), proc_pastas.tmp.to_string_lossy().into_owned());
            env.insert("TMP".into(), proc_pastas.tmp.to_string_lossy().into_owned());
            env.insert(
                "LOCALAPPDATA".into(),
                proc_pastas.appdata_local().to_string_lossy().into_owned(),
            );
            env.insert(
                "APPDATA".into(),
                proc_pastas.appdata_roaming().to_string_lossy().into_owned(),
            );
            env.insert("HOME".into(), proc_pastas.perfil.to_string_lossy().into_owned());
            env.insert(
                "USERPROFILE".into(),
                proc_pastas.perfil.to_string_lossy().into_owned(),
            );
            env
        }

        async fn executar_em_vaga(
            vaga: &Vaga,
            proc_pastas: &PastasDoProcesso,
            cwd: &Path,
            exe: &Path,
            args: &[&str],
            env_extra: &[(&str, &str)],
        ) -> (Option<i32>, String, String) {
            let args_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut env = env_para_processo(proc_pastas);
            for (k, v) in env_extra {
                env.insert((*k).to_string(), (*v).to_string());
            }

            let mut proc = vaga
                .abrir(exe, &args_vec, cwd, &env)
                .expect("abrir processo isolado");

            drop(proc.stdin.take());
            let mut stdout_file = proc.stdout.take().expect("stdout");
            let mut stderr_file = proc.stderr.take().expect("stderr");

            proc.retomar().expect("retomar processo isolado");

            let (res_out, res_err, res_espera) = tokio::join!(
                async {
                    let mut buf = Vec::new();
                    let _ = stdout_file.read_to_end(&mut buf).await;
                    String::from_utf8_lossy(&buf).into_owned()
                },
                async {
                    let mut buf = Vec::new();
                    let _ = stderr_file.read_to_end(&mut buf).await;
                    String::from_utf8_lossy(&buf).into_owned()
                },
                proc.esperar()
            );

            let codigo = res_espera.expect("esperar processo isolado");
            (codigo, res_out, res_err)
        }

        fn aplicar_junction_teste(link: &Path, alvo: &Path) {
            const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
            const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

            std::fs::create_dir_all(link).expect("criar pasta para junction");
            let mut nt_alvo: Vec<u16> = format!(r"\??\{}", alvo.display()).encode_utf16().collect();
            nt_alvo.push(0);
            let sub_len = ((nt_alvo.len() - 1) * 2) as u16;
            let print_off = (nt_alvo.len() * 2) as u16;
            let data_len = 8u16 + print_off + 2u16;

            let mut buf = Vec::with_capacity(8 + data_len as usize);
            buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
            buf.extend_from_slice(&data_len.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&sub_len.to_le_bytes());
            buf.extend_from_slice(&print_off.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            for ch in &nt_alvo {
                buf.extend_from_slice(&ch.to_le_bytes());
            }
            buf.extend_from_slice(&[0u8, 0u8]);

            let handle_file = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(link)
                .expect("abrir pasta para junction");

            let mut bytes_ret = 0u32;
            unsafe {
                DeviceIoControl(
                    HANDLE(handle_file.as_raw_handle()),
                    FSCTL_SET_REPARSE_POINT,
                    Some(buf.as_ptr().cast()),
                    buf.len() as u32,
                    None,
                    0,
                    Some(&mut bytes_ret),
                    None,
                )
            }
            .expect("FSCTL_SET_REPARSE_POINT deve ter sucesso");
        }

        #[test]
        fn sonda_abrir_processo_interno() {
            let Ok(pid_str) = std::env::var("HAXYS_TEST_SONDA_PID") else {
                return;
            };
            let pid_a: u32 = pid_str.trim().parse().expect("PID válido na sonda");

            for acesso in [
                PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_TERMINATE,
                PROCESS_VM_READ,
            ] {
                let res = unsafe { OpenProcess(acesso, false, pid_a) };
                match res {
                    Ok(h) => {
                        unsafe {
                            let _ = CloseHandle(h);
                        }
                        panic!("OpenProcess({acesso:?}, {pid_a}) deveria ser negado");
                    }
                    Err(e) => {
                        assert_eq!(
                            e.code(),
                            windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0),
                            "erro esperado ERROR_ACCESS_DENIED, veio: {e}"
                        );
                    }
                }
            }
            println!("SONDA_OPEN_PROCESS_NEGADO");
        }

        #[tokio::test]
        async fn cmd_le_e_grava_no_cwd_concedido_e_nega_pasta_fora() {
            let cenario = CenarioTeste::novo("cwd");
            let iso = cenario.preparar();
            let mut vaga = iso.reservar().expect("reservar vaga");

            let proc_pastas = cenario.pastas.para_processo("proc_cwd").unwrap();
            proc_pastas.criar().unwrap();

            let cwd = cenario.pastas.trabalho.join("cliente_a");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::write(cwd.join("entrada.txt"), "CWD_CONCEDIDO_OK").unwrap();

            let fora_dir = cenario.raiz.join("fora");
            std::fs::create_dir_all(&fora_dir).unwrap();
            let arquivo_fora = fora_dir.join("segredo.txt");
            std::fs::write(&arquivo_fora, "SEGREDO_FORA").unwrap();

            vaga.conceder(&proc_pastas, &cwd).unwrap();

            let cmd_exe = imp::diretorio_sistema().join("cmd.exe");
            let entrada_str = cwd.join("entrada.txt").to_string_lossy().into_owned();
            let saida_path = cwd.join("gravado.txt");
            let saida_str = saida_path.to_string_lossy().into_owned();

            // Sem aspas: o cmd.exe não entende o \" da regra do MSVCRT, e estes caminhos não têm espaço.
            let cmd_ok = format!("type {entrada_str} & echo GRAVADO_OK>{saida_str}");
            let (codigo, stdout, stderr) =
                executar_em_vaga(&vaga, &proc_pastas, &cwd, &cmd_exe, &["/d", "/c", &cmd_ok], &[])
                    .await;
            assert_eq!(codigo, Some(0), "stderr: {stderr}");
            assert!(stdout.contains("CWD_CONCEDIDO_OK"), "stdout: {stdout:?}");
            let gravado = std::fs::read_to_string(&saida_path).unwrap();
            assert!(gravado.contains("GRAVADO_OK"), "gravado: {gravado:?}");

            let fora_str = arquivo_fora.to_string_lossy().into_owned();
            let cmd_fora = format!("type {fora_str}");
            let (codigo_fora, stdout_fora, stderr_fora) = executar_em_vaga(
                &vaga,
                &proc_pastas,
                &cwd,
                &cmd_exe,
                &["/d", "/c", &cmd_fora],
                &[],
            )
            .await;
            assert_ne!(
                codigo_fora,
                Some(0),
                "leitura fora deveria falhar (stdout={stdout_fora:?}, stderr={stderr_fora:?})"
            );
            assert!(!stdout_fora.contains("SEGREDO_FORA"));

            vaga.encerrar().unwrap();
        }

        #[tokio::test]
        async fn reg_query_hkcu_environment_eh_negado() {
            let cenario = CenarioTeste::novo("hkcu");
            let iso = cenario.preparar();
            let mut vaga = iso.reservar().unwrap();

            let proc_pastas = cenario.pastas.para_processo("proc_hkcu").unwrap();
            proc_pastas.criar().unwrap();
            let cwd = cenario.pastas.trabalho.join("hkcu_cwd");
            std::fs::create_dir_all(&cwd).unwrap();

            vaga.conceder(&proc_pastas, &cwd).unwrap();

            let reg_exe = imp::diretorio_sistema().join("reg.exe");
            let (codigo, stdout, stderr) = executar_em_vaga(
                &vaga,
                &proc_pastas,
                &cwd,
                &reg_exe,
                &["query", r"HKCU\Environment"],
                &[],
            )
            .await;

            let err_lower = stderr.to_lowercase();
            assert_ne!(
                codigo,
                Some(0),
                "reg query HKCU\\Environment deveria falhar (stdout={stdout:?}, stderr={stderr:?})"
            );
            assert!(
                err_lower.contains("negado") || err_lower.contains("denied"),
                "stderr esperado indicando acesso negado, veio: {stderr:?}"
            );
            assert!(!stdout.contains("HKEY_CURRENT_USER"));

            vaga.encerrar().unwrap();
        }

        #[tokio::test]
        async fn dois_containers_isolam_config_cwd_e_processo() {
            let cenario = CenarioTeste::novo("dois");
            let iso = cenario.preparar();

            let mut vaga_a = iso.reservar().unwrap();
            let mut vaga_b = iso.reservar().unwrap();
            assert_ne!(vaga_a.sid_texto(), vaga_b.sid_texto());

            let pastas_a = cenario.pastas.para_processo("proc_a").unwrap();
            pastas_a.criar().unwrap();
            let cwd_a = cenario.pastas.trabalho.join("cwd_a");
            std::fs::create_dir_all(&cwd_a).unwrap();

            let cfg_segredo = pastas_a.config.join("segredo_cfg.txt");
            let cwd_segredo = cwd_a.join("segredo_cwd.txt");
            std::fs::write(&cfg_segredo, "SEGREDO_CONFIG_A").unwrap();
            std::fs::write(&cwd_segredo, "SEGREDO_CWD_A").unwrap();

            let pastas_b = cenario.pastas.para_processo("proc_b").unwrap();
            pastas_b.criar().unwrap();
            let cwd_b = cenario.pastas.trabalho.join("cwd_b");
            std::fs::create_dir_all(&cwd_b).unwrap();

            vaga_a.conceder(&pastas_a, &cwd_a).unwrap();
            vaga_b.conceder(&pastas_b, &cwd_b).unwrap();

            // Copia o binário de teste para pastas.claude (que já tem RX para os containers)
            // para testar OpenProcess diretamente de dentro do container B.
            let sonda_exe = cenario.pastas.claude.join("sonda.exe");
            std::fs::copy(std::env::current_exe().unwrap(), &sonda_exe).unwrap();

            // Abre processo A vivo aguardando stdin.
            let cmd_exe = imp::diretorio_sistema().join("cmd.exe");
            let env_a = env_para_processo(&pastas_a);
            let mut proc_a = vaga_a
                .abrir(
                    &cmd_exe,
                    &["/d".into(), "/c".into(), "echo VIVO_A & set /p _=".into()],
                    &cwd_a,
                    &env_a,
                )
                .unwrap();
            let pid_a = proc_a.pid();
            let mut stdin_a = proc_a.stdin.take().unwrap();
            let mut stdout_a = proc_a.stdout.take().unwrap();
            proc_a.retomar().unwrap();

            let mut buf_a = [0u8; 64];
            let n = tokio::time::timeout(Duration::from_secs(5), stdout_a.read(&mut buf_a))
                .await
                .expect("timeout aguardando A iniciar")
                .unwrap();
            assert!(
                String::from_utf8_lossy(&buf_a[..n]).contains("VIVO_A"),
                "A deveria imprimir VIVO_A"
            );

            // 1) B não lê config nem cwd de A.
            let cmd_leitura = format!(
                r#"type "{}" & type "{}""#,
                cfg_segredo.display(),
                cwd_segredo.display()
            );
            let (cod_b, out_b, err_b) = executar_em_vaga(
                &vaga_b,
                &pastas_b,
                &cwd_b,
                &cmd_exe,
                &["/d", "/c", &cmd_leitura],
                &[],
            )
            .await;
            assert_ne!(cod_b, Some(0), "B deveria ser negado: out={out_b:?} err={err_b:?}");
            assert!(!out_b.contains("SEGREDO_CONFIG_A"));
            assert!(!out_b.contains("SEGREDO_CWD_A"));

            // 2) B não abre o processo de A.
            let pid_a_str = pid_a.to_string();
            let (cod_sonda, out_sonda, err_sonda) = executar_em_vaga(
                &vaga_b,
                &pastas_b,
                &cwd_b,
                &sonda_exe,
                &[
                    "--exact",
                    "motor::isolamento::tests::windows_tests::sonda_abrir_processo_interno",
                    "--nocapture",
                    "--test-threads=1",
                ],
                &[("HAXYS_TEST_SONDA_PID", &pid_a_str)],
            )
            .await;
            assert_eq!(
                cod_sonda,
                Some(0),
                "sonda deveria passar (out={out_sonda:?}, err={err_sonda:?})"
            );
            assert!(
                out_sonda.contains("SONDA_OPEN_PROCESS_NEGADO"),
                "stdout sonda: {out_sonda:?}"
            );

            // Encerra A normalmente fechando stdin (ou matando se demorar).
            let _ = stdin_a.shutdown().await;
            drop(stdin_a);
            if tokio::time::timeout(Duration::from_secs(3), proc_a.esperar())
                .await
                .is_err()
            {
                let _ = proc_a.matar();
                let _ = proc_a.esperar().await;
            }

            vaga_b.encerrar().unwrap();
            vaga_a.encerrar().unwrap();
        }

        #[tokio::test]
        async fn neto_que_segura_stdout_morre_com_matar() {
            let cenario = CenarioTeste::novo("neto");
            let iso = cenario.preparar();
            let mut vaga = iso.reservar().unwrap();

            let proc_pastas = cenario.pastas.para_processo("proc_neto").unwrap();
            proc_pastas.criar().unwrap();
            let cwd = cenario.pastas.trabalho.join("cwd_neto");
            std::fs::create_dir_all(&cwd).unwrap();

            vaga.conceder(&proc_pastas, &cwd).unwrap();

            let cmd_exe = imp::diretorio_sistema().join("cmd.exe");
            let env = env_para_processo(&proc_pastas);
            let args = vec![
                "/d".into(),
                "/c".into(),
                "start".into(),
                "/b".into(),
                "cmd.exe".into(),
                "/d".into(),
                "/c".into(),
                "echo NETO_SEGURANDO_STDOUT & set /p _=".into(),
            ];

            let mut proc = vaga.abrir(&cmd_exe, &args, &cwd, &env).unwrap();
            let _stdin_vivo = proc.stdin.take().unwrap();
            let mut stdout = proc.stdout.take().unwrap();
            proc.retomar().unwrap();

            let mut buf = [0u8; 128];
            let lido = tokio::time::timeout(Duration::from_secs(5), async {
                let mut acumulado = String::new();
                loop {
                    let n = stdout.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break acumulado;
                    }
                    acumulado.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if acumulado.contains("NETO_SEGURANDO_STDOUT") {
                        break acumulado;
                    }
                }
            })
            .await
            .expect("timeout aguardando neto imprimir marca");
            assert!(lido.contains("NETO_SEGURANDO_STDOUT"));

            // Enquanto vivo no Job, o neto mantém stdout aberto.
            let mut extra = [0u8; 16];
            let ainda_aberto =
                tokio::time::timeout(Duration::from_millis(350), stdout.read(&mut extra)).await;
            assert!(
                ainda_aberto.is_err(),
                "neto deveria manter stdout aberto antes de matar()"
            );

            // TerminateJobObject mata o neto imediatamente, fechando o pipe stdout.
            proc.matar().unwrap();
            let mut resto = Vec::new();
            let fim = tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut resto))
                .await
                .expect("stdout não fechou após matar() — neto sobreviveu");
            assert!(fim.is_ok());

            let _ = proc.esperar().await;
            proc.fechar_job();
            vaga.encerrar().unwrap();
        }

        #[test]
        fn ace_do_cwd_some_no_encerrar_e_vagas_limitadas_voltam() {
            let cenario = CenarioTeste::novo("vagas");
            let iso = cenario.preparar();
            assert_eq!(iso.vagas_livres(), 6);

            let proc_pastas = cenario.pastas.para_processo("proc_vaga").unwrap();
            proc_pastas.criar().unwrap();
            let cwd = cenario.pastas.trabalho.join("cwd_ace");
            std::fs::create_dir_all(&cwd).unwrap();

            let mut v1 = iso.reservar().unwrap();
            let sid_v1 = v1.sid_texto().to_string();
            v1.conceder(&proc_pastas, &cwd).unwrap();
            assert!(
                imp::dacl_contem_sid(&cwd, &sid_v1).unwrap(),
                "ACE do pacote deve existir no cwd após conceder()"
            );

            let v2 = iso.reservar().unwrap();
            let v3 = iso.reservar().unwrap();
            let v4 = iso.reservar().unwrap();
            let v5 = iso.reservar().unwrap();
            let v6 = iso.reservar().unwrap();
            assert_eq!(iso.vagas_livres(), 0);

            // Sexta+1 reserva deve falhar com erro claro.
            let err_setima = match iso.reservar() {
                Ok(_) => panic!("sétima reserva deveria falhar"),
                Err(e) => e,
            };
            assert!(
                err_setima.contains("vaga") && err_setima.contains('6'),
                "erro da sétima reserva deve ser claro: {err_setima:?}"
            );

            // Encerrar v1 remove ACE do cwd e devolve vaga.
            v1.encerrar().unwrap();
            assert!(
                !imp::dacl_contem_sid(&cwd, &sid_v1).unwrap(),
                "ACE do pacote deveria sumir do cwd após encerrar()"
            );
            assert_eq!(iso.vagas_livres(), 1);

            let v_reaproveitada = iso.reservar().expect("vaga deveria voltar após encerrar()");
            assert_eq!(iso.vagas_livres(), 0);

            // Drop também devolve vaga em melhor esforço.
            drop(v2);
            assert_eq!(iso.vagas_livres(), 1);
            let v_pos_drop = iso.reservar().expect("vaga deveria voltar após drop()");
            assert_eq!(iso.vagas_livres(), 0);

            drop((v_reaproveitada, v_pos_drop, v3, v4, v5, v6));
            assert_eq!(iso.vagas_livres(), 6);
        }

        #[test]
        fn falha_simulada_do_job_mata_o_processo_suspenso() {
            let cenario = CenarioTeste::novo("jobfail");
            let iso = cenario.preparar();
            let mut vaga = iso.reservar().unwrap();

            let proc_pastas = cenario.pastas.para_processo("proc_jobfail").unwrap();
            proc_pastas.criar().unwrap();
            let cwd = cenario.pastas.trabalho.join("cwd_jobfail");
            std::fs::create_dir_all(&cwd).unwrap();
            vaga.conceder(&proc_pastas, &cwd).unwrap();

            let cmd_exe = imp::diretorio_sistema().join("cmd.exe");
            let env = env_para_processo(&proc_pastas);
            let args = vec!["/d".into(), "/c".into(), "set /p _=".into()];

            for falha in [
                imp::FalhaJobSimulada::Criar,
                imp::FalhaJobSimulada::Configurar,
                imp::FalhaJobSimulada::Associar,
            ] {
                let mut pid_obs = None;
                let res = vaga.abrir_com_falha_simulada_do_job(
                    &cmd_exe,
                    &args,
                    &cwd,
                    &env,
                    falha,
                    &mut pid_obs,
                );
                assert!(res.is_err(), "abertura com falha de job deve retornar erro");
                let pid = pid_obs.expect("PID do filho suspenso deveria ter sido criado");
                assert_ne!(pid, 0);

                // Processo filho deve ter sido encerrado por TerminateProcess.
                if let Ok(h) = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                        false,
                        pid,
                    )
                } {
                    let espera = unsafe { WaitForSingleObject(h, 2000) };
                    let mut codigo = STILL_ACTIVE.0 as u32;
                    let _ = unsafe { GetExitCodeProcess(h, &mut codigo) };
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                    assert_eq!(espera, WAIT_OBJECT_0);
                    assert_ne!(
                        codigo, STILL_ACTIVE.0 as u32,
                        "processo {pid} não foi morto após falha do job"
                    );
                }
            }

            vaga.encerrar().unwrap();
        }

        #[test]
        fn preparar_recusa_reparse_point_e_remove_logons_anteriores() {
            // 1) Remove ACE S-1-5-5-* de logons anteriores.
            let cenario = CenarioTeste::novo("reparse");
            let sid_logon_velho = "S-1-5-5-0-9999999";
            imp::conceder_sid_teste_na_dacl(&cenario.pastas.trabalho, sid_logon_velho).unwrap();
            assert!(imp::dacl_contem_sid(&cenario.pastas.trabalho, sid_logon_velho).unwrap());

            let iso = cenario.preparar();
            assert!(
                !imp::dacl_contem_sid(&cenario.pastas.trabalho, sid_logon_velho).unwrap(),
                "ACE S-1-5-5-* anterior deveria ter sido removida"
            );
            assert!(
                imp::dacl_contem_sid(&cenario.pastas.trabalho, iso.logon_sid()).unwrap(),
                "ACE do logon atual deveria estar presente"
            );

            // 2) Recusa reparse point antes de alterar qualquer ACL.
            let alvo_real = cenario.raiz.join("alvo_real");
            std::fs::create_dir_all(&alvo_real).unwrap();
            let _ = std::fs::remove_dir(&cenario.pastas.plugins);
            aplicar_junction_teste(&cenario.pastas.plugins, &alvo_real);

            let refs: Vec<&str> = cenario.nomes.iter().map(String::as_str).collect();
            let err = match preparar_com_nomes(&refs, &cenario.pastas) {
                Ok(_) => panic!("preparar_com_nomes deveria recusar junction em plugins"),
                Err(e) => e,
            };
            assert!(
                err.to_lowercase().contains("reparse"),
                "erro esperado mencionando reparse point, veio: {err:?}"
            );
        }
    }
}
