//! Execução de ações do `winfind` com des-elevação via token duplicado do Explorer
//! (`CreateProcessWithTokenW`), área de transferência e comandos nativos do Windows.
//!
//! Quando o `winfind` roda elevado (para acessar a MFT NTFS e abrir sobre janelas elevadas),
//! todo processo aberto pelo usuário é criado com o token primário de integridade Média
//! duplicado do `explorer.exe`, impedindo herança silenciosa de privilégio de administrador.

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, HANDLE, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE,
    TOKEN_PRIVILEGES, TOKEN_QUERY, TokenPrimary,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Power::SetSuspendState;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Shutdown::LockWorkStation;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessWithTokenW, GetCurrentProcess, GetCurrentProcessId,
    GetExitCodeProcess, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, SHEmptyRecycleBinW, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
};

use winfind_core::{Action, SystemCommand, TerminalConfig};

use crate::error::WinError;
use crate::instance::to_wide;

const CF_UNICODETEXT: u32 = 13;
const ERROR_ELEVATION_REQUIRED: u32 = 740;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

/// Janela proprietária usada em `OpenClipboard` (contrato MSDN para `EmptyClipboard`/`SetClipboardData`).
static CLIPBOARD_OWNER_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub(crate) fn set_clipboard_owner(hwnd: HWND) {
    CLIPBOARD_OWNER_HWND.store(hwnd, Ordering::Release);
}

fn enable_privilege(name: &str) {
    let mut tok: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess` retorna pseudo-handle válido; `tok` é gravável.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut tok,
        )
    } == 0
    {
        return;
    }
    let tok = OwnedHandle(tok);
    let wide_name = to_wide(name);
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: `wide_name` termina em nulo; `luid` é gravável.
    if unsafe { LookupPrivilegeValueW(null(), wide_name.as_ptr(), &mut luid) } == 0 {
        return;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `tok.0` tem `TOKEN_ADJUST_PRIVILEGES`; `tp` possui exatamente 1 privilégio.
    unsafe {
        AdjustTokenPrivileges(tok.0, 0, &tp, 0, null_mut(), null_mut());
    }
}

/// Modo de ativação de um item selecionado na UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationMode {
    /// `Enter`: executa normalmente (sempre des-elevado).
    Normal,
    /// `Ctrl+Enter`: abre no Explorer selecionando o arquivo/pasta.
    RevealInExplorer,
    /// `Ctrl+Shift+Enter`: executa como Administrador.
    Elevated,
    /// `Ctrl+C`: copia caminho ou valor para a área de transferência.
    CopyValue,
}

/// Retorna `true` se o processo atual possui privilégios de administrador.
pub fn is_admin() -> bool {
    // SAFETY: `IsUserAnAdmin` não recebe ponteiros nem possui pré-condições.
    unsafe { IsUserAnAdmin() != 0 }
}

fn user_home_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(p);
    }
    PathBuf::from(r"C:\")
}

fn system32_exe(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(name)
}

fn windows_exe(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join(name)
}

fn explorer_exe() -> PathBuf {
    windows_exe("explorer.exe")
}

fn powershell_exe() -> PathBuf {
    system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
}

fn win32_err(api: &'static str) -> WinError {
    // SAFETY: `GetLastError` apenas lê o último código de erro desta thread.
    let code = unsafe { GetLastError() };
    WinError::Win32 { api, code }
}

/// Handle Win32 fechado automaticamente no `Drop`.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: handle válido de propriedade exclusiva deste wrapper.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Cria um processo filho usando o token primário duplicado do Explorer (nível Médio),
/// garantindo des-elevação real no Windows 11 (`CreateProcessWithTokenW`).
fn spawn_as_user(
    app_name: Option<&Path>,
    command_line: &str,
    working_dir: Option<&Path>,
    hide_window: bool,
) -> Result<(), WinError> {
    spawn_as_user_ex(app_name, command_line, working_dir, hide_window, false)
}

/// Localiza o PID do `explorer.exe` da sessão atual (tenta `GetShellWindow`,
/// `Shell_TrayWnd` e por fim varre processos da mesma sessão via ToolHelp32 — essencial
/// em instalações Windows 11 enxutas ou com shell/barra customizados).
fn find_explorer_pid() -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` é gravável; janela nula deixa `pid` em 0.
    unsafe {
        let shell = GetShellWindow();
        if !shell.is_null() {
            GetWindowThreadProcessId(shell, &mut pid);
        }
    }
    if pid != 0 {
        return pid;
    }

    let tray_class = to_wide("Shell_TrayWnd");
    // SAFETY: `tray_class` termina em nulo; `pid` é gravável.
    unsafe {
        let tray = FindWindowW(tray_class.as_ptr(), null());
        if !tray.is_null() {
            GetWindowThreadProcessId(tray, &mut pid);
        }
    }
    if pid != 0 {
        return pid;
    }

    let mut my_session = 0u32;
    // SAFETY: consulta a sessão do processo atual.
    let have_session = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session) != 0 };

    // SAFETY: tira snapshot de processos do sistema; handle fechado no `OwnedHandle::drop`.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return 0;
    }
    let snap = OwnedHandle(snap);

    // SAFETY: `PROCESSENTRY32W` é POD.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `snap.0` é um snapshot válido e `entry.dwSize` foi preenchido.
    let mut has_next = unsafe { Process32FirstW(snap.0, &mut entry) != 0 };
    while has_next {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if name.eq_ignore_ascii_case("explorer.exe") {
            if !have_session {
                return entry.th32ProcessID;
            }
            let mut proc_session = 0u32;
            // SAFETY: `proc_session` é gravável.
            if unsafe { ProcessIdToSessionId(entry.th32ProcessID, &mut proc_session) != 0 }
                && proc_session == my_session
            {
                return entry.th32ProcessID;
            }
        }
        // SAFETY: avança para o próximo processo no snapshot válido.
        has_next = unsafe { Process32NextW(snap.0, &mut entry) != 0 };
    }
    0
}

fn spawn_as_user_ex(
    app_name: Option<&Path>,
    command_line: &str,
    working_dir: Option<&Path>,
    hide_window: bool,
    wait_child: bool,
) -> Result<(), WinError> {
    enable_privilege("SeIncreaseQuotaPrivilege");
    enable_privilege("SeImpersonatePrivilege");

    let pid = find_explorer_pid();
    if pid == 0 {
        return Err(WinError::Message(
            "Explorer não encontrado para des-elevação".into(),
        ));
    }
    // SAFETY: sem ponteiros; solicita somente leitura limitada do processo Explorer.
    let explorer = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if explorer.is_null() {
        return Err(win32_err("OpenProcess"));
    }
    let explorer = OwnedHandle(explorer);

    let mut explorer_token: HANDLE = null_mut();
    // SAFETY: `explorer.0` é um handle válido; `explorer_token` é gravável.
    if unsafe { OpenProcessToken(explorer.0, TOKEN_DUPLICATE, &mut explorer_token) } == 0 {
        return Err(win32_err("OpenProcessToken"));
    }
    let explorer_token = OwnedHandle(explorer_token);

    let mut primary_token: HANDLE = null_mut();
    // SAFETY: `explorer_token.0` tem `TOKEN_DUPLICATE`; `MAXIMUM_ALLOWED` solicita todos os
    // direitos permitidos ao chamador no novo token primário de nível Médio.
    if unsafe {
        DuplicateTokenEx(
            explorer_token.0,
            MAXIMUM_ALLOWED,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        )
    } == 0
    {
        return Err(win32_err("DuplicateTokenEx"));
    }
    let primary_token = OwnedHandle(primary_token);

    // SAFETY: `STARTUPINFOW` e `PROCESS_INFORMATION` são POD (zero é válido).
    let (mut si, mut pi): (STARTUPINFOW, PROCESS_INFORMATION) = unsafe { std::mem::zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;

    let app_wide = app_name.map(|p| to_wide(&p.to_string_lossy()));
    let mut cmd = to_wide(command_line);
    let dir_path = working_dir
        .filter(|d| d.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(user_home_dir);
    let dir = to_wide(&dir_path.to_string_lossy());
    let flags = if hide_window { CREATE_NO_WINDOW } else { 0 };

    // SAFETY: `primary_token.0` é um token primário válido do Explorer (nível Médio);
    // `app_wide`, `cmd` e `dir` terminam em nulo; `si` e `pi` são válidos.
    let ok = unsafe {
        CreateProcessWithTokenW(
            primary_token.0,
            0,
            app_wide.as_ref().map_or(null(), Vec::as_ptr),
            cmd.as_mut_ptr(),
            flags,
            null(),
            dir.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(win32_err("CreateProcessWithTokenW"));
    }
    let child_thread = OwnedHandle(pi.hThread);
    let child_proc = OwnedHandle(pi.hProcess);
    if wait_child {
        // SAFETY: `child_proc.0` é o handle válido do processo filho recém-criado.
        unsafe {
            WaitForSingleObject(child_proc.0, 15_000);
        }
        let mut exit_code = 0u32;
        // SAFETY: consulta código de saída do filho concluído.
        if unsafe { GetExitCodeProcess(child_proc.0, &mut exit_code) } != 0 && exit_code != 0 {
            drop((child_thread, child_proc));
            return Err(WinError::Message(format!(
                "processo des-elevado encerrou com código {exit_code}"
            )));
        }
    }
    drop((child_thread, child_proc));
    Ok(())
}

fn shell_execute(
    verb: &str,
    target: &str,
    args: Option<&str>,
    dir: Option<&Path>,
) -> Result<(), WinError> {
    let w_verb = to_wide(verb);
    let w_target = to_wide(target);
    let w_args = args.map(to_wide);
    let w_dir = dir
        .filter(|d| d.is_dir())
        .map(|d| to_wide(&d.to_string_lossy()));
    // SAFETY: todas as strings wide terminam em nulo e vivem até o retorno de `ShellExecuteW`.
    let res = unsafe {
        ShellExecuteW(
            null_mut(),
            w_verb.as_ptr(),
            w_target.as_ptr(),
            w_args.as_ref().map_or(null(), Vec::as_ptr),
            w_dir.as_ref().map_or(null(), Vec::as_ptr),
            SW_SHOWNORMAL,
        )
    };
    if (res as isize) <= 32 {
        return Err(WinError::Win32 {
            api: "ShellExecuteW",
            code: res as usize as u32,
        });
    }
    Ok(())
}

/// Coloca `arg` entre aspas segundo as regras exatas de `CommandLineToArgvW` do Windows
/// (escapa `"` precedido por `2n + 1` barras invertidas e dobra barras finais antes da aspa).
fn quote_win32_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Literal de string com aspas simples no PowerShell (sem expansão de `%VAR%`, `$var`, `&`, `|`, etc.).
fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Codifica um script em UTF-16LE + Base64 (RFC 4648) para `powershell.exe -EncodedCommand`.
fn encode_powershell_command(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Abre um alvo via `Start-Process` em PowerShell de nível Médio (usado para arquivos com argumentos
/// ou executáveis com `ERROR_ELEVATION_REQUIRED`, garantindo prompt UAC real e zero injeção `cmd.exe`).
fn open_via_medium_shell(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&Path>,
) -> Result<(), WinError> {
    let mut script = format!("Start-Process -FilePath {}", ps_single_quote(target));
    if let Some(a) = args.map(str::trim).filter(|a| !a.is_empty()) {
        script.push_str(" -ArgumentList ");
        script.push_str(&ps_single_quote(a));
    }
    if let Some(dir) = working_dir.filter(|d| d.is_dir()) {
        script.push_str(" -WorkingDirectory ");
        script.push_str(&ps_single_quote(&dir.to_string_lossy()));
    }
    let ps = powershell_exe();
    let encoded = encode_powershell_command(&script);
    let line = format!(
        "{} -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {encoded}",
        quote_win32_arg(&ps.to_string_lossy())
    );
    spawn_as_user(Some(&ps), &line, working_dir, true)
}

/// Abre arquivo, pasta ou aplicativo sem herdar privilégio de administrador.
///
/// Regra de segurança obrigatória: quando `is_admin() == true`, **nunca** cai em fallback
/// elevado (`ShellExecuteW` com token atual); qualquer falha na des-elevação é retornada como erro.
pub fn open_path_deelevated(
    path: &Path,
    args: Option<&str>,
    working_dir: Option<&Path>,
) -> Result<(), WinError> {
    let target = path.to_string_lossy();
    let effective_dir = working_dir.or_else(|| {
        if path.is_dir() {
            Some(path)
        } else {
            path.parent()
        }
    });

    if is_admin() {
        let is_exe = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));

        if is_exe {
            let line = match args.map(str::trim).filter(|a| !a.is_empty()) {
                Some(a) => format!("{} {a}", quote_win32_arg(&target)),
                None => quote_win32_arg(&target),
            };
            return match spawn_as_user(Some(path), &line, effective_dir, false) {
                Ok(()) => Ok(()),
                Err(WinError::Win32 {
                    code: ERROR_ELEVATION_REQUIRED,
                    ..
                }) => {
                    // Delega ao Shell de nível Médio para exibir prompt UAC explícito ao usuário,
                    // nunca elevando silenciosamente com o token de Administrador da tarefa.
                    open_via_medium_shell(&target, args, effective_dir)
                }
                Err(e) => Err(e),
            };
        }

        if path.is_dir() {
            let explorer = explorer_exe();
            let line = format!(
                "{} {}",
                quote_win32_arg(&explorer.to_string_lossy()),
                quote_win32_arg(&target)
            );
            return spawn_as_user(Some(&explorer), &line, effective_dir, false);
        }

        // Arquivos não-`.exe`: sem `args`, abre direto via `explorer.exe` (instantâneo e sem `cmd.exe`);
        // com `args`, usa `Start-Process` via PowerShell de nível Médio (zero expansão `%VAR%` / injeção).
        if args.is_none_or(|a| a.trim().is_empty()) {
            let explorer = explorer_exe();
            let line = format!(
                "{} {}",
                quote_win32_arg(&explorer.to_string_lossy()),
                quote_win32_arg(&target)
            );
            return spawn_as_user(Some(&explorer), &line, effective_dir, false);
        }
        return open_via_medium_shell(&target, args, effective_dir);
    }

    shell_execute("open", &target, args, effective_dir)
}

/// Abre URL ou URI no navegador/manipulador padrão sem herdar privilégio elevado.
pub fn open_url_deelevated(url: &str) -> Result<(), WinError> {
    if url.contains(['\0', '\r', '\n']) {
        return Err(WinError::Message("URL contém caracteres inválidos".into()));
    }
    if is_admin() {
        let explorer = explorer_exe();
        // `explorer.exe` com `quote_win32_arg` evita interpretação de `&`, `|`, `%` e escapa `"`.
        let line = format!(
            "{} {}",
            quote_win32_arg(&explorer.to_string_lossy()),
            quote_win32_arg(url)
        );
        return spawn_as_user(Some(&explorer), &line, None, false);
    }
    shell_execute("open", url, None, None)
}

/// Abre o Explorer selecionando o arquivo/pasta (`Ctrl+Enter`), des-elevado.
pub fn reveal_in_explorer(path: &Path) -> Result<(), WinError> {
    let arg = format!("/select,{}", quote_win32_arg(&path.to_string_lossy()));
    let explorer = explorer_exe();
    if is_admin() {
        let line = format!("{} {arg}", quote_win32_arg(&explorer.to_string_lossy()));
        return spawn_as_user(Some(&explorer), &line, path.parent(), false);
    }
    shell_execute(
        "open",
        &explorer.to_string_lossy(),
        Some(&arg),
        path.parent(),
    )
}

struct TerminalInvocation {
    exe: PathBuf,
    args: String,
    hide: bool,
}

impl TerminalInvocation {
    fn full_command_line(&self) -> String {
        format!(
            "{} {}",
            quote_win32_arg(&self.exe.to_string_lossy()),
            self.args
        )
    }
}

fn build_terminal_invocation(
    command: &str,
    keep_open: bool,
    terminal: &TerminalConfig,
) -> TerminalInvocation {
    let shell_raw = terminal.shell.trim();
    let shell_path = Path::new(shell_raw);
    let file_name = shell_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let has_path_sep = shell_raw.contains(['\\', '/']);

    let is_cmd = matches!(file_name.as_str(), "cmd" | "cmd.exe");
    let is_pwsh = matches!(file_name.as_str(), "pwsh" | "pwsh.exe");
    let is_win_ps =
        shell_raw.is_empty() || matches!(file_name.as_str(), "powershell" | "powershell.exe");

    if is_cmd {
        let exe = if has_path_sep {
            shell_path.to_path_buf()
        } else {
            system32_exe("cmd.exe")
        };
        let flag = if keep_open { "/k" } else { "/c" };
        return TerminalInvocation {
            exe,
            args: format!("{flag} {command}"),
            hide: !keep_open,
        };
    }

    if is_pwsh || is_win_ps || file_name.contains("powershell") || file_name.contains("pwsh") {
        let exe = if has_path_sep {
            shell_path.to_path_buf()
        } else if is_pwsh {
            PathBuf::from("pwsh.exe")
        } else {
            powershell_exe()
        };
        // `-EncodedCommand` (UTF-16LE Base64) preserva aspas, barras finais (`cd C:\Users\`) e Unicode.
        let encoded = encode_powershell_command(command);
        let args = if keep_open {
            format!("-NoExit -EncodedCommand {encoded}")
        } else {
            format!("-NoProfile -NonInteractive -EncodedCommand {encoded}")
        };
        return TerminalInvocation {
            exe,
            args,
            hide: !keep_open,
        };
    }

    // Shell customizado informado por caminho completo: passa argumento escapado com segurança.
    TerminalInvocation {
        exe: shell_path.to_path_buf(),
        args: format!("-c {}", quote_win32_arg(command)),
        hide: !keep_open,
    }
}

/// Executa comando no terminal configurado (respeita `[terminal] shell` nos 3 modos e nunca
/// vaza privilégio elevado quando `elevated == false`).
pub fn run_command(
    command: &str,
    keep_open: bool,
    terminal: &TerminalConfig,
    elevated: bool,
) -> Result<(), WinError> {
    let inv = build_terminal_invocation(command, keep_open, terminal);

    if elevated {
        return shell_execute(
            "runas",
            &inv.exe.to_string_lossy(),
            Some(&inv.args),
            Some(&user_home_dir()),
        );
    }

    if is_admin() {
        let app_opt = inv.exe.is_file().then_some(inv.exe.as_path());
        return spawn_as_user(
            app_opt,
            &inv.full_command_line(),
            Some(&user_home_dir()),
            inv.hide,
        );
    }

    let mut cmd = std::process::Command::new(&inv.exe);
    cmd.raw_arg(&inv.args);
    if inv.hide {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.current_dir(user_home_dir())
        .spawn()
        .map(|_| ())
        .map_err(|e| WinError::Message(format!("erro ao executar comando: {e}")))
}

/// Guarda RAII para `HGLOBAL` alocado para o clipboard: chama `GlobalFree` se a transferência
/// para `SetClipboardData` não ocorrer (evita vazamento de memória em erros).
struct HGlobalGuard(HGLOBAL);

impl HGlobalGuard {
    fn disarm(mut self) {
        self.0 = null_mut();
    }
}

impl Drop for HGlobalGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` ainda pertence a esta função (não foi transferido para o clipboard).
            unsafe {
                GlobalFree(self.0);
            }
        }
    }
}

/// Copia texto UTF-8 para a área de transferência do Windows (`CF_UNICODETEXT`).
pub fn copy_to_clipboard(text: &str) -> Result<(), WinError> {
    let wide = to_wide(text);
    let byte_len = wide.len() * size_of::<u16>();
    let owner = CLIPBOARD_OWNER_HWND.load(Ordering::Acquire);

    // SAFETY: usa o `HWND` proprietário da aplicação (ou nulo em testes headless) para `OpenClipboard`.
    if unsafe { OpenClipboard(owner) } == 0 {
        return Err(win32_err("OpenClipboard"));
    }

    let result = (|| -> Result<(), WinError> {
        // SAFETY: clipboard aberto por esta thread.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(win32_err("EmptyClipboard"));
        }
        // SAFETY: alocação global móvel de `byte_len` bytes para transferência ao clipboard.
        let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
        if hmem.is_null() {
            return Err(win32_err("GlobalAlloc"));
        }
        let guard = HGlobalGuard(hmem);
        // SAFETY: `hmem` acabou de ser alocado com `byte_len` bytes.
        let ptr = unsafe { GlobalLock(hmem) } as *mut u16;
        if ptr.is_null() {
            return Err(win32_err("GlobalLock"));
        }
        // SAFETY: `ptr` aponta para `wide.len()` u16s válidos e não sobrepostos a `wide`.
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(hmem);
        }
        // SAFETY: após `SetClipboardData` bem-sucedido, o sistema assume a posse de `hmem`.
        if unsafe { SetClipboardData(CF_UNICODETEXT, hmem) }.is_null() {
            return Err(win32_err("SetClipboardData"));
        }
        guard.disarm();
        Ok(())
    })();

    // SAFETY: equilibra `OpenClipboard` acima.
    unsafe {
        CloseClipboard();
    }
    result
}

/// Lê texto Unicode da área de transferência do Windows (`Ctrl+V`).
pub fn read_clipboard_text() -> Option<String> {
    let owner = CLIPBOARD_OWNER_HWND.load(Ordering::Acquire);
    // SAFETY: abre o clipboard para leitura somente durante esta função.
    if unsafe { OpenClipboard(owner) } == 0 {
        return None;
    }
    let text = (|| -> Option<String> {
        // SAFETY: clipboard está aberto por esta thread.
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: consulta tamanho real do `HGLOBAL` antes de ler (evita leitura fora dos limites sem NUL).
        let max_units = (unsafe { GlobalSize(handle) } / size_of::<u16>()).min(16_384);
        if max_units == 0 {
            return Some(String::new());
        }
        // SAFETY: `handle` é um HGLOBAL válido de `CF_UNICODETEXT` com pelo menos `max_units` u16s.
        let ptr = unsafe { GlobalLock(handle) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        // SAFETY: limitamos rigorosamente `len < max_units` obtido de `GlobalSize`.
        unsafe {
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            GlobalUnlock(handle);
            Some(s)
        }
    })();
    // SAFETY: equilibra `OpenClipboard`.
    unsafe {
        CloseClipboard();
    }
    text
}

/// Executa uma ação completa de `winfind-core`, respeitando o `ActivationMode`.
pub fn execute_action(
    action: &Action,
    mode: ActivationMode,
    terminal: &TerminalConfig,
) -> Result<(), WinError> {
    match mode {
        ActivationMode::CopyValue => return copy_to_clipboard(&action.copy_value()),
        ActivationMode::RevealInExplorer => {
            if let Some(p) = action.reveal_path() {
                return reveal_in_explorer(p);
            }
            return Ok(());
        }
        ActivationMode::Elevated => {
            return match action {
                Action::OpenPath {
                    path,
                    args,
                    working_dir,
                } => {
                    let dir = working_dir.as_deref().or_else(|| path.parent());
                    shell_execute("runas", &path.to_string_lossy(), args.as_deref(), dir)
                }
                Action::RunCommand { command, keep_open } => {
                    run_command(command, *keep_open, terminal, true)
                }
                Action::OpenUrl(url) => open_url_deelevated(url),
                Action::CopyText(t) => copy_to_clipboard(t),
                Action::System(sys) => execute_system_command(*sys, true),
            };
        }
        ActivationMode::Normal => {}
    }

    match action {
        Action::OpenPath {
            path,
            args,
            working_dir,
        } => open_path_deelevated(path, args.as_deref(), working_dir.as_deref()),
        Action::OpenUrl(url) => open_url_deelevated(url),
        Action::RunCommand { command, keep_open } => {
            run_command(command, *keep_open, terminal, false)
        }
        Action::CopyText(text) => copy_to_clipboard(text),
        Action::System(sys) => execute_system_command(*sys, false),
    }
}

/// Executa comandos nativos do Windows (`SystemCommand`).
pub fn execute_system_command(cmd: SystemCommand, elevated: bool) -> Result<(), WinError> {
    let run_deelevated_or_elevated = |target: &str, args: Option<&str>| -> Result<(), WinError> {
        if elevated {
            shell_execute("runas", target, args, None)
        } else {
            open_path_deelevated(Path::new(target), args, None)
        }
    };

    match cmd {
        SystemCommand::Services => run_deelevated_or_elevated(
            &system32_exe("mmc.exe").to_string_lossy(),
            Some("services.msc"),
        ),
        SystemCommand::TaskManager => {
            run_deelevated_or_elevated(&system32_exe("taskmgr.exe").to_string_lossy(), None)
        }
        SystemCommand::DeviceManager => run_deelevated_or_elevated(
            &system32_exe("mmc.exe").to_string_lossy(),
            Some("devmgmt.msc"),
        ),
        SystemCommand::EnvironmentVars => run_deelevated_or_elevated(
            &system32_exe("rundll32.exe").to_string_lossy(),
            Some("sysdm.cpl,EditEnvironmentVariables"),
        ),
        SystemCommand::ControlPanel => {
            run_deelevated_or_elevated(&system32_exe("control.exe").to_string_lossy(), None)
        }
        SystemCommand::RegistryEditor => {
            // `regedit.exe` reside em `%SystemRoot%\regedit.exe` (não em `System32`).
            run_deelevated_or_elevated(&windows_exe("regedit.exe").to_string_lossy(), None)
        }
        SystemCommand::DiskManagement => run_deelevated_or_elevated(
            &system32_exe("mmc.exe").to_string_lossy(),
            Some("diskmgmt.msc"),
        ),
        SystemCommand::EventViewer => run_deelevated_or_elevated(
            &system32_exe("mmc.exe").to_string_lossy(),
            Some("eventvwr.msc"),
        ),
        SystemCommand::NetworkConnections => run_deelevated_or_elevated(
            &system32_exe("control.exe").to_string_lossy(),
            Some("ncpa.cpl"),
        ),
        SystemCommand::ProgramsAndFeatures => run_deelevated_or_elevated(
            &system32_exe("control.exe").to_string_lossy(),
            Some("appwiz.cpl"),
        ),
        SystemCommand::Shutdown => {
            let shutdown = system32_exe("shutdown.exe");
            if is_admin() && !elevated {
                let line = format!("{} /s /t 0", quote_win32_arg(&shutdown.to_string_lossy()));
                return spawn_as_user(Some(&shutdown), &line, None, true);
            }
            let verb = if elevated { "runas" } else { "open" };
            shell_execute(verb, &shutdown.to_string_lossy(), Some("/s /t 0"), None)
        }
        SystemCommand::Restart => {
            let shutdown = system32_exe("shutdown.exe");
            if is_admin() && !elevated {
                let line = format!("{} /r /t 0", quote_win32_arg(&shutdown.to_string_lossy()));
                return spawn_as_user(Some(&shutdown), &line, None, true);
            }
            let verb = if elevated { "runas" } else { "open" };
            shell_execute(verb, &shutdown.to_string_lossy(), Some("/r /t 0"), None)
        }
        SystemCommand::Sleep => {
            // SAFETY: API sem ponteiros; suspende o sistema (RAM) de forma limpa.
            if !unsafe { SetSuspendState(false, false, false) } {
                return Err(win32_err("SetSuspendState"));
            }
            Ok(())
        }
        SystemCommand::Hibernate => {
            // SAFETY: API sem ponteiros; hiberna o sistema em disco (`bHibernate = true`).
            if !unsafe { SetSuspendState(true, false, false) } {
                return Err(win32_err("SetSuspendState"));
            }
            Ok(())
        }
        SystemCommand::Lock => {
            // SAFETY: API sem ponteiros; bloqueia a estação de trabalho atual.
            if unsafe { LockWorkStation() } == 0 {
                return Err(win32_err("LockWorkStation"));
            }
            Ok(())
        }
        SystemCommand::EmptyRecycleBin => {
            // Roda o diálogo modal de confirmação do Windows em thread dedicada para nunca
            // travar o loop Win32 da thread de UI.
            std::thread::Builder::new()
                .name("winfind-recycle-bin".into())
                .spawn(|| {
                    // SAFETY: ponteiros nulos pedem confirmação padrão do Windows para todos os volumes.
                    unsafe {
                        let _ = SHEmptyRecycleBinW(null_mut(), null(), 0);
                    }
                })
                .map(|_| ())
                .map_err(|e| WinError::Message(format!("erro ao abrir diálogo da lixeira: {e}")))
        }
        SystemCommand::OpenConfig => {
            open_path_deelevated(&winfind_core::Config::config_path(), None, None)
        }
        SystemCommand::ReindexNtfs => Ok(()),
    }
}

/// Diagnóstico usado pelo instalador (`winfind.exe --teste-usuario <arquivo>`):
/// executa `whoami /groups` de forma des-elevada e grava em `output_path` sem usar `cmd.exe`.
pub fn run_deelevation_test(output_path: &str) -> Result<(), WinError> {
    if output_path.trim().is_empty() || output_path.contains(['\0', '\r', '\n']) {
        return Err(WinError::Message(
            "caminho de saída inválido para --teste-usuario".into(),
        ));
    }
    let whoami = system32_exe("whoami.exe");
    if is_admin() {
        let script = format!(
            "& {} /groups | Out-File -LiteralPath {} -Encoding UTF8",
            ps_single_quote(&whoami.to_string_lossy()),
            ps_single_quote(output_path)
        );
        let ps = powershell_exe();
        let encoded = encode_powershell_command(&script);
        let line = format!(
            "{} -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {encoded}",
            quote_win32_arg(&ps.to_string_lossy())
        );
        if let Err(e) = spawn_as_user_ex(Some(&ps), &line, Some(&user_home_dir()), true, true) {
            let _ = std::fs::write(output_path, format!("ERRO_DESELEVACAO: {e}\n"));
            return Err(e);
        }
        return Ok(());
    }

    let output = std::process::Command::new(&whoami)
        .arg("/groups")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| WinError::Message(format!("erro ao executar whoami: {e}")))?;
    if !output.status.success() {
        return Err(WinError::Message(format!(
            "whoami falhou com código {:?}",
            output.status.code()
        )));
    }
    std::fs::write(output_path, &output.stdout)
        .map_err(|e| WinError::Message(format!("erro ao gravar resultado em {output_path}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_win32_arg_escapes_quotes_and_trailing_backslashes() {
        assert_eq!(quote_win32_arg(r"C:\Users\"), r#""C:\Users\\""#);
        assert_eq!(quote_win32_arg(r#"echo "C:\""#), r#""echo \"C:\\\"""#);
        assert_eq!(quote_win32_arg("100% real & ok"), "\"100% real & ok\"");
    }

    #[test]
    fn encode_powershell_command_matches_utf16le_base64() {
        // "hi" em UTF-16LE = [0x68, 0x00, 0x69, 0x00] -> Base64 "aABpAA=="
        assert_eq!(encode_powershell_command("hi"), "aABpAA==");
        assert_eq!(encode_powershell_command(""), "");
    }

    #[test]
    fn terminal_invocation_detects_cmd_full_path_and_uses_encoded_command_for_ps() {
        let cmd_cfg = TerminalConfig {
            shell: r"C:\Windows\System32\cmd.exe".into(),
        };
        let inv = build_terminal_invocation(r"cd C:\Users\", true, &cmd_cfg);
        assert_eq!(inv.exe, PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        assert_eq!(inv.args, r"/k cd C:\Users\");

        let ps_cfg = TerminalConfig {
            shell: "powershell".into(),
        };
        let inv_ps = build_terminal_invocation(r#"echo "C:\""#, true, &ps_cfg);
        assert!(inv_ps.args.starts_with("-NoExit -EncodedCommand "));

        let pwsh_cfg = TerminalConfig {
            shell: "pwsh".into(),
        };
        let inv_pwsh = build_terminal_invocation("dir", true, &pwsh_cfg);
        assert_eq!(inv_pwsh.exe, PathBuf::from("pwsh.exe"));
        assert!(inv_pwsh.args.starts_with("-NoExit -EncodedCommand "));
    }
}
