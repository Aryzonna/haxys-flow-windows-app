//! Isolamento de processos do motor no Windows via AppContainer.
//!
//! Cria/deriva o perfil de AppContainer do motor, concede ACLs explícitas somente às
//! pastas declaradas em `Pastas` via `icacls.exe` e abre processos filhos com
//! `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` (capability `internetClient`) e
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (apenas os três pipes padrão).

use std::collections::HashMap;
use std::path::Path;

use super::pastas::Pastas;

const NOME_PERFIL_PADRAO: &str = "HaxysFlow.Motor";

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
    use std::collections::HashMap;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use windows::core::{w, Error as WinError, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, DuplicateHandle, LocalFree, DUPLICATE_SAME_ACCESS, ERROR_ALREADY_EXISTS,
        SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, HLOCAL, STILL_ACTIVE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSidToSidW,
    };
    use windows::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
        DeriveAppContainerSidFromAppContainerName,
    };
    use windows::Win32::Security::{
        FreeSid, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::SystemServices::SE_GROUP_ENABLED;
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
        InitializeProcThreadAttributeList, ResumeThread, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };

    use super::{montar_bloco_ambiente, montar_linha_de_comando, Pastas, NOME_PERFIL_PADRAO};

    const SID_CAPABILITY_INTERNET_CLIENT: PCWSTR = w!("S-1-15-3-1");

    /// Perfil AppContainer preparado com SID próprio e ACLs aplicadas nas pastas do motor.
    pub struct Isolamento {
        sid_texto: String,
        sid: PSID,
    }

    unsafe impl Send for Isolamento {}
    unsafe impl Sync for Isolamento {}

    impl Drop for Isolamento {
        fn drop(&mut self) {
            if !self.sid.is_invalid() {
                unsafe {
                    let _ = FreeSid(self.sid);
                }
                self.sid = PSID::default();
            }
        }
    }

    /// Processo filho iniciado suspenso dentro do AppContainer, com pipes de E/S próprios.
    pub struct ProcessoIsolado {
        pid: u32,
        processo: HANDLE,
        thread: HANDLE,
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

    /// Prepara o perfil AppContainer padrão (`HaxysFlow.Motor`) e aplica ACLs nas pastas do motor.
    pub fn preparar(pastas: &Pastas) -> Result<Isolamento, String> {
        preparar_com_nome(NOME_PERFIL_PADRAO, pastas)
    }

    /// Prepara ou reutiliza um perfil AppContainer com `nome` e concede ACLs em `pastas`.
    pub fn preparar_com_nome(nome: &str, pastas: &Pastas) -> Result<Isolamento, String> {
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
            Err(err) if err.code() == hresult_ja_existe => unsafe {
                DeriveAppContainerSidFromAppContainerName(PCWSTR(nome_w.as_ptr())).map_err(|e| {
                    format!("falha ao derivar SID do AppContainer '{nome}': {e}")
                })?
            },
            Err(err) => {
                return Err(format!(
                    "falha ao criar perfil AppContainer '{nome}': {err}"
                ));
            }
        };

        let mut isolamento = Isolamento {
            sid_texto: String::new(),
            sid,
        };
        isolamento.sid_texto = sid_para_texto(isolamento.sid)?;

        let icacls = caminho_icacls();
        for pasta in [&pastas.trabalho, &pastas.sessoes, &pastas.tmp, &pastas.perfil] {
            conceder_acl(&icacls, pasta, &isolamento.sid_texto, "M")?;
        }
        for pasta in [&pastas.claude, &pastas.plugins] {
            conceder_acl(&icacls, pasta, &isolamento.sid_texto, "RX")?;
        }

        Ok(isolamento)
    }

    /// Remove um perfil AppContainer pelo nome (usado nos testes de isolamento).
    pub fn remover_perfil(nome: &str) -> Result<(), String> {
        let nome_w = para_utf16_nulo(nome)?;
        unsafe {
            DeleteAppContainerProfile(PCWSTR(nome_w.as_ptr()))
                .map_err(|e| format!("falha ao remover perfil AppContainer '{nome}': {e}"))
        }
    }

    impl Isolamento {
        /// Representação textual do SID do AppContainer (ex.: `S-1-15-2-...`).
        pub fn sid_texto(&self) -> &str {
            &self.sid_texto
        }

        /// Abre um processo suspenso dentro do AppContainer com pipes de stdin/stdout/stderr.
        pub fn abrir(
            &self,
            exe: &Path,
            args: &[String],
            cwd: &Path,
            env: &HashMap<String, String>,
        ) -> Result<ProcessoIsolado, String> {
            let exe_w = caminho_para_utf16_nulo(exe)?;
            let cwd_w = caminho_para_utf16_nulo(cwd)?;
            let mut cmd_w = montar_linha_de_comando(exe, args)?;
            let env_w = montar_bloco_ambiente(env)?;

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
                AppContainerSid: self.sid,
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
                CreateProcessW(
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
            drop(stdin_leitura);
            drop(stdout_escrita);
            drop(stderr_escrita);

            criou.map_err(|e| format!("CreateProcessW falhou para '{}': {e}", exe.display()))?;

            let stdin = unsafe { std::fs::File::from_raw_handle(stdin_escrita.into_raw().0) };
            let stdout = unsafe { std::fs::File::from_raw_handle(stdout_leitura.into_raw().0) };
            let stderr = unsafe { std::fs::File::from_raw_handle(stderr_leitura.into_raw().0) };

            Ok(ProcessoIsolado {
                pid: pi.dwProcessId,
                processo: pi.hProcess,
                thread: pi.hThread,
                stdin: Some(tokio::fs::File::from_std(stdin)),
                stdout: Some(tokio::fs::File::from_std(stdout)),
                stderr: Some(tokio::fs::File::from_std(stderr)),
            })
        }
    }

    impl ProcessoIsolado {
        /// Identificador de processo (PID) no Windows.
        pub fn pid(&self) -> u32 {
            self.pid
        }

        /// Handle bruto do processo para associação a um Job Object.
        pub fn handle_bruto(&self) -> HANDLE {
            self.processo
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

        /// Encerra imediatamente o processo com código de saída `1`.
        pub fn matar(&self) -> Result<(), String> {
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

    pub(super) fn caminho_icacls() -> PathBuf {
        diretorio_sistema().join("icacls.exe")
    }

    fn conceder_acl(
        icacls: &Path,
        pasta: &Path,
        sid_texto: &str,
        permissao: &str,
    ) -> Result<(), String> {
        let regra = format!("*{sid_texto}:(OI)(CI){permissao}");
        let saida = Command::new(icacls)
            .arg(pasta)
            .arg("/grant:r")
            .arg(&regra)
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .map_err(|e| format!("falha ao executar icacls em '{}': {e}", pasta.display()))?;

        if !saida.status.success() {
            let stdout = String::from_utf8_lossy(&saida.stdout);
            let stderr = String::from_utf8_lossy(&saida.stderr);
            return Err(format!(
                "icacls falhou em '{}' ({}): {} {}",
                pasta.display(),
                saida.status,
                stdout.trim(),
                stderr.trim()
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn remover_acl(pasta: &Path, sid_texto: &str) -> Result<(), String> {
        if !pasta.exists() {
            return Ok(());
        }
        let principal = format!("*{sid_texto}");
        let saida = Command::new(caminho_icacls())
            .arg(pasta)
            .arg("/remove:g")
            .arg(&principal)
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .map_err(|e| format!("falha ao remover ACL em '{}': {e}", pasta.display()))?;

        if !saida.status.success() {
            let stdout = String::from_utf8_lossy(&saida.stdout);
            let stderr = String::from_utf8_lossy(&saida.stderr);
            return Err(format!(
                "icacls /remove:g falhou em '{}' ({}): {} {}",
                pasta.display(),
                saida.status,
                stdout.trim(),
                stderr.trim()
            ));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use std::collections::HashMap;
    use std::path::Path;

    use super::Pastas;

    pub struct Isolamento;

    pub struct ProcessoIsolado {
        pub stdin: Option<tokio::fs::File>,
        pub stdout: Option<tokio::fs::File>,
        pub stderr: Option<tokio::fs::File>,
    }

    pub fn preparar(_pastas: &Pastas) -> Result<Isolamento, String> {
        Err("isolamento AppContainer disponível apenas no Windows".into())
    }

    pub fn preparar_com_nome(_nome: &str, _pastas: &Pastas) -> Result<Isolamento, String> {
        Err("isolamento AppContainer disponível apenas no Windows".into())
    }

    pub fn remover_perfil(_nome: &str) -> Result<(), String> {
        Err("isolamento AppContainer disponível apenas no Windows".into())
    }

    impl Isolamento {
        pub fn sid_texto(&self) -> &str {
            ""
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

        pub async fn esperar(&self) -> Result<Option<i32>, String> {
            Err("isolamento AppContainer disponível apenas no Windows".into())
        }
    }
}

pub use imp::{preparar, preparar_com_nome, remover_perfil, Isolamento, ProcessoIsolado};

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(citar_argumento(r"C:\pasta com espaco\"), r#""C:\pasta com espaco\\""#);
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
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        use tokio::io::AsyncReadExt;

        use super::*;

        static CONTADOR_TESTE: AtomicU64 = AtomicU64::new(0);

        struct CenarioTeste {
            nome_perfil: String,
            raiz: PathBuf,
            pastas: Pastas,
            sid_texto: Option<String>,
        }

        impl CenarioTeste {
            fn novo(rotulo: &str) -> Self {
                let seq = CONTADOR_TESTE.fetch_add(1, Ordering::Relaxed);
                let ns = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    % 1_000_000;
                let pid = std::process::id();
                let sufixo = format!("{pid}.{seq}.{ns}");
                let nome_perfil = format!("HaxysFlow.Motor.Teste.{rotulo}.{sufixo}");
                let raiz = std::env::temp_dir().join(format!("haxys_ac_{rotulo}_{sufixo}"));
                let _ = std::fs::remove_dir_all(&raiz);
                let pastas = Pastas::de_base(raiz.join("motor"));
                pastas.criar_todas().expect("criar pastas de teste");
                Self {
                    nome_perfil,
                    raiz,
                    pastas,
                    sid_texto: None,
                }
            }

            fn preparar(&mut self) -> Isolamento {
                let iso = preparar_com_nome(&self.nome_perfil, &self.pastas)
                    .expect("preparar_com_nome deve ter sucesso");
                self.sid_texto = Some(iso.sid_texto().to_string());
                iso
            }
        }

        impl Drop for CenarioTeste {
            fn drop(&mut self) {
                if let Some(ref sid) = self.sid_texto {
                    for pasta in [
                        &self.pastas.trabalho,
                        &self.pastas.sessoes,
                        &self.pastas.tmp,
                        &self.pastas.perfil,
                        &self.pastas.claude,
                        &self.pastas.plugins,
                    ] {
                        let _ = imp::remover_acl(pasta, sid);
                    }
                }
                let _ = remover_perfil(&self.nome_perfil);
                let _ = std::fs::remove_dir_all(&self.raiz);
            }
        }

        fn env_basico(pastas: &Pastas) -> HashMap<String, String> {
            let mut env = HashMap::new();
            let sys = imp::diretorio_sistema();
            if let Some(root) = std::env::var_os("SystemRoot") {
                let root_str = root.to_string_lossy().into_owned();
                env.insert("SystemRoot".into(), root_str.clone());
                env.insert("windir".into(), root_str);
            }
            env.insert("PATH".into(), sys.to_string_lossy().into_owned());
            env.insert(
                "TEMP".into(),
                pastas.tmp.to_string_lossy().into_owned(),
            );
            env.insert(
                "TMP".into(),
                pastas.tmp.to_string_lossy().into_owned(),
            );
            // Sem LOCALAPPDATA o CreateProcessW de AppContainer falha com 203 (medido no spike).
            let _ = std::fs::create_dir_all(pastas.appdata_local());
            env.insert(
                "LOCALAPPDATA".into(),
                pastas.appdata_local().to_string_lossy().into_owned(),
            );
            env
        }

        async fn executar_cmd(
            iso: &Isolamento,
            pastas: &Pastas,
            args: &[&str],
        ) -> (Option<i32>, String, String) {
            let cmd_exe = imp::diretorio_sistema().join("cmd.exe");
            let args_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let env = env_basico(pastas);
            let mut proc = iso
                .abrir(&cmd_exe, &args_vec, &pastas.trabalho, &env)
                .expect("abrir cmd.exe isolado");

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

        #[tokio::test]
        async fn appcontainer_executa_cmd_echo_e_eh_idempotente() {
            let mut cenario = CenarioTeste::novo("echo");
            let _iso1 = cenario.preparar();
            let iso = cenario.preparar();

            let (codigo, stdout, stderr) =
                executar_cmd(&iso, &cenario.pastas, &["/d", "/c", "echo", "ok"]).await;

            assert_eq!(codigo, Some(0), "stderr: {stderr}");
            assert!(
                stdout.contains("ok"),
                "stdout esperado contendo 'ok', veio: {stdout:?}"
            );
        }

        #[tokio::test]
        async fn appcontainer_bloqueia_pasta_nao_concedida_e_permite_pasta_concedida() {
            let mut cenario = CenarioTeste::novo("acl");
            let iso = cenario.preparar();

            let fora_dir = cenario.raiz.join("nao_concedida");
            std::fs::create_dir_all(&fora_dir).unwrap();
            let arquivo_fora = fora_dir.join("segredo.txt");
            std::fs::write(&arquivo_fora, "SEGREDO_FORA").unwrap();

            let arquivo_fora_str = arquivo_fora.to_string_lossy().into_owned();
            let (codigo_fora, stdout_fora, stderr_fora) =
                executar_cmd(&iso, &cenario.pastas, &["/d", "/c", "type", &arquivo_fora_str])
                    .await;

            let stderr_lower = stderr_fora.to_lowercase();
            let negado = codigo_fora != Some(0)
                || stderr_lower.contains("acesso negado")
                || stderr_lower.contains("access is denied");
            assert!(
                negado,
                "leitura fora das pastas concedidas deveria ser negada (codigo={codigo_fora:?}, stdout={stdout_fora:?}, stderr={stderr_fora:?})"
            );
            assert!(
                !stdout_fora.contains("SEGREDO_FORA"),
                "conteudo nao concedido vazou para stdout: {stdout_fora:?}"
            );

            let arquivo_dentro = cenario.pastas.trabalho.join("permitido.txt");
            std::fs::write(&arquivo_dentro, "CONTEUDO_OK").unwrap();
            let arquivo_dentro_str = arquivo_dentro.to_string_lossy().into_owned();
            let (codigo_dentro, stdout_dentro, stderr_dentro) = executar_cmd(
                &iso,
                &cenario.pastas,
                &["/d", "/c", "type", &arquivo_dentro_str],
            )
            .await;

            assert_eq!(codigo_dentro, Some(0), "stderr: {stderr_dentro}");
            assert!(
                stdout_dentro.contains("CONTEUDO_OK"),
                "stdout esperado contendo 'CONTEUDO_OK', veio: {stdout_dentro:?}"
            );
        }
    }
}
