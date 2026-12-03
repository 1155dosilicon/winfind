# Relatório de Auditoria de Bugs e Inconsistências — `winfind`

**Data da auditoria:** 03/12/2026  
**Escopo:** Workspace completo em `D:\winfind` (`winfind-core`, `winfind-ntfs`, `winfind-providers`, `winfind-win`, `winfind-app`, `Cargo.toml`, `scripts/instalar.ps1`, `scripts/desinstalar.ps1`) confrontado com `AGENTS.md`, `README.md` e `PLANO.md`.

---

## 1. Resumo Executivo

### Estado atual de build e testes
- **`cargo clippy --workspace --all-targets -- -D warnings`:** compilação sem erros de código Rust; gera **1 aviso de manifesto** (`Cargo.toml:16`, campo `workspace.package.authors` não utilizado por nenhum membro).
- **`cargo test --workspace`:** **101 testes executados, 101 aprovados, 0 falhas** (`winfind-core`: 36, `winfind-providers`: 58, `winfind-ntfs`: 3, `winfind-win`: 3, `winfind-app`: 1). Nota: `winfind-ntfs` tem baixa cobertura (nenhum teste unitário em `volume.rs`, `fallback.rs` ou `lib.rs`).
- **Regra `// SAFETY:` (`AGENTS.md`):** todos os blocos `unsafe` do workspace possuem comentário `// SAFETY:`, porém há violações reais de invariantes Win32/memória detalhadas abaixo (ex.: leitura sem `GlobalSize`, `OVERLAPPED` com evento auto-reset, `CloseHandle(NULL)`).

### Distribuição de achados por severidade e módulo

| Módulo | Crítico | Alto | Médio | Baixo | Total |
| --- | :---: | :---: | :---: | :---: | :---: |
| `winfind-win` | 3 | 8 | 10 | 7 | 28 |
| `winfind-ntfs` | 1 | 9 | 9 | 6 | 25 |
| `winfind-providers` | 1 | 10 | 9 | 6 | 26 |
| `winfind-core` / `winfind-app` / `Cargo.toml` | 0 | 3 | 10 | 5 | 18 |
| `scripts/` (`instalar.ps1` / `desinstalar.ps1`) | 1 | 2 | 4 | 2 | 9 |
| **Total** | **6** | **32** | **42** | **26** | **106** |

> **Observação:** Os achados **Críticos** envolvem violação direta do modelo de segurança (vazamento de elevação e validação *fail-open* no instalador), crash/abort em produção (panic UTF-8 sob `panic = "abort"`), travamento com 100% de CPU (`WM_PAINT` + reentrância em `RefCell`), bloqueio da tecla `AltGr` em teclados ABNT2 e desligamento acidental da máquina com 2 letras digitadas sem confirmação.

---

## 2. Achados Críticos

### CRIT-01 — Vazamento silencioso de privilégio elevado nos fallbacks de `actions.rs`
- **Módulo:** `winfind-win`
- **Local:** `crates/winfind-win/src/actions.rs:343-389`, `392-401`, `404-418`, `442-458`, `670-675`, `692-701`
- **Descrição:** Quando `winfind.exe` roda elevado (`is_admin() == true`), qualquer falha em `spawn_as_user` (ex.: `explorer.exe` reiniciando, `pwsh.exe` ausente no `PATH`, erro de permissão ou quoting) faz o código cair silenciosamente para `shell_execute("open", ...)` ou `std::process::Command::new("cmd.exe")`, executando o alvo **com o token de Administrador atual e sem UAC**:
  - `open_path_deelevated` (`362, 366, 382 -> 388`): qualquer erro em `spawn_as_user` cai em `shell_execute("open", ...)` elevado. No ramo `ERROR_ELEVATION_REQUIRED` (`356-361`), `shell_execute("open", ...)` a partir de processo já elevado também eleva o filho sem exibir UAC. Afeta inclusive `Editar configuração (config.toml)` da bandeja.
  - `open_url_deelevated` (`396 -> 400`): abre o navegador padrão elevado se `spawn_as_user` falhar.
  - `reveal_in_explorer` (`408 -> 412`): abre `ShellExecuteW` elevado se `spawn_as_user` falhar.
  - `run_command` (`443 -> 447-457`): se `spawn_as_user` falhar (por exemplo, `shell = "pwsh"` configurado sem `pwsh.exe` instalado), cai em `cmd.exe` **elevado como Admin**.
  - `SystemCommand::RegistryEditor` (`670-675`): chama `shell_execute("open", ...)` diretamente, ignorando `run_deelevated_or_elevated` e `elevated`.
- **Impacto:** Viola frontalmente a regra de segurança obrigatória em `AGENTS.md` (seção 4) e `README.md` (*"nenhuma ação aberta pelo usuário pode herdar privilégio elevado, exceto `Ctrl+Shift+Enter`"*).
- **Correção sugerida:** Quando `is_admin() == true` e `mode != ActivationMode::Elevated`, **nunca** fazer fallback silencioso para `ShellExecuteW` ou `std::process::Command` com o token atual; retornar o erro de `spawn_as_user` (ou delegar via Shell/Explorer de nível Médio para UAC explícito em `ERROR_ELEVATION_REQUIRED`). Em `RegistryEditor`, usar `run_deelevated_or_elevated` (junto com a correção do caminho em ALTO-11).

### CRIT-02 — Reentrância no `RefCell<Option<WindowState>>` descarta mensagens e causa loop infinito de 100% CPU em `WM_PAINT`
- **Módulo:** `winfind-win`
- **Local:** `crates/winfind-win/src/window.rs:170-172`, `202-215`, `290-300`, `505-513`, `723-726`, `771-774`; `crates/winfind-win/src/tray.rs:126-135`
- **Descrição:**
  1. `WM_APP_TRAY` (`724-726`) chama `s.tray.show_menu(...)` **dentro de `with_state(...)`**, mantendo o borrow mutável de `STATE` durante todo o loop modal de `TrackPopupMenu`.
  2. `activate_selected` (`505-513`) chama `cb.on_activate(...)` **dentro do `with_state` de `WM_KEYDOWN`**. Ações modais (como `SHEmptyRecycleBinW` em `actions.rs:718`) prendem o borrow mutável enquanto o diálogo estiver aberto.
  3. `ShowWindow`/`SetWindowPos`/`force_foreground` (`202-215`, `290-300`) despacham mensagens síncronas (`WM_DPICHANGED`, `WM_ACTIVATE`, `WM_SIZE`) enquanto `STATE` está emprestado; `try_borrow_mut()` falha e as mensagens são descartadas silenciosamente.
  4. Em `WM_PAINT` (`771-774`), `with_state(WindowState::paint); 0` retorna `0` **sem chamar `BeginPaint`/`EndPaint`** quando `with_state` falha por reentrância. Sem validar a região de pintura, o Windows reenvia `WM_PAINT` em loop fechado infinito.
- **Impacto:** Congela processamento de eventos enquanto o menu da bandeja ou um diálogo modal está aberto e dispara busy-loop de **100% de um núcleo de CPU** em `WM_PAINT`.
- **Correção sugerida:** Clonar os dados necessários dentro de `with_state`, soltar o borrow e só então chamar `show_menu` e `cb.on_activate` fora de `with_state` (movendo ações bloqueantes como `SHEmptyRecycleBinW` para thread separada). Em `WM_PAINT`, chamar `DefWindowProcW` caso `with_state` retorne `None`.

### CRIT-03 — Tecla `AltGr` completamente quebrada em teclados PT-BR (ABNT2) e internacionais
- **Módulo:** `winfind-win`
- **Local:** `crates/winfind-win/src/window.rs:351` (`handle_key_down`) e `475-478` (`handle_char`)
- **Descrição:** No Windows, `AltGr` (Alt Direito) ativa simultaneamente `VK_CONTROL` e `VK_MENU`.
  - `handle_char` (`476`) faz `if is_key_down(VK_CONTROL) { return; }`, descartando todos os caracteres produzidos via `AltGr`. Em teclado ABNT2 (público-alvo PT-BR), isso impede de digitar **`/`** (`AltGr+Q`, justamente o prefixo de busca de pastas), **`?`** (`AltGr+W`), `°`, `¹²³£¢¬`, `§` (e `@`, `\`, `[`, `]`, `{`, `}` em layouts europeus).
  - `handle_key_down` (`351`) faz `let ctrl = is_key_down(VK_CONTROL);` sem verificar `!is_key_down(VK_MENU)`, disparando falsos atalhos `Ctrl+C`, `Ctrl+A`, etc. ao usar `AltGr`.
- **Impacto:** Quebra digitação básica e o modo de busca de pastas `/` em teclados ABNT2.
- **Correção sugerida:** Trocar para `is_key_down(VK_CONTROL) && !is_key_down(VK_MENU)` em `handle_key_down` e `handle_char`.

### CRIT-04 — Panic (`abort` em release) em `path_matches_segment` com padrões UTF-8 multi-byte
- **Módulo:** `winfind-ntfs`
- **Local:** `crates/winfind-ntfs/src/arena.rs:568-576`
- **Descrição:** Quando `full_folded[start..].find(pat)` encontra `pat` fora de fronteira de segmento (`\`), o loop avança com `start = abs + 1;` (`576`) e fatia `full_folded[start..]` na próxima iteração.
- **Impacto:** Se `excluded_dirs` ou `deprioritized_dirs` no `config.toml` contiver qualquer padrão começando por caractere UTF-8 multi-byte preservado por `fold_str` (ex.: `'ß'`, `'–'`, CJK, cirílico, emoji) que apareça no meio de um nome de pasta/arquivo, `abs + 1` cai no meio do caractere UTF-8 e provoca panic (`byte index is not a char boundary`), abortando o processo (`panic = "abort"`). Viola `AGENTS.md` (*"Sem `panic!` em entrada do usuário"*).
- **Correção sugerida:** Avançar `start` com `abs + full_folded[abs..].chars().next().map_or(1, char::len_utf8)` ou fazer a busca diretamente sobre slices de bytes (`&[u8]`) / segmentos separados por `\`.

### CRIT-05 — Ações destrutivas (`Desligar`, `Reiniciar`, `Suspender`) disparam em busca unificada com 2 caracteres e sem confirmação
- **Módulo:** `winfind-providers` + `winfind-win`
- **Local:** `crates/winfind-providers/src/system.rs:21`, `226-257`, `348-352`; `crates/winfind-win/src/actions.rs:692-708`
- **Descrição:** Em modo unificado (sem prefixo `:`), `UNIFIED_MIN_CHARS = 2` libera fuzzy match em todas as 17 ações do sistema, incluindo `Shutdown`, `Restart` e `Sleep`, com `ItemKind::SystemAction.type_boost() = 500` (acima de arquivos `0` e pastas `120`). Ao ativar, `actions.rs` executa `shutdown.exe /s /t 0`, `shutdown.exe /r /t 0` ou `SetSuspendState(false, false, false)` imediatamente, sem confirmação.
- **Impacto:** Digitar `"re"` (para `relatorio.pdf` ou `readme`), `"de"`, `"sh"`, `"sl"` ou `"do"` coloca `Reiniciar`/`Desligar`/`Suspender` no topo da lista. Um `Enter` apressado desliga ou reinicia o PC em 0 segundos com perda de trabalho não salvo.
- **Correção sugerida:** Para ações destrutivas (`Shutdown`, `Restart`, `Sleep`, `EmptyRecycleBin`), exigir prefixo `:` ou match exato/longo (ex.: `>= 5` caracteres) no modo unificado, reduzir sua prioridade abaixo de arquivos/apps na busca unificada e adicionar confirmação explícita (2º `Enter` ou diálogo) antes da execução.

### CRIT-06 — Validação de des-elevação em `instalar.ps1` é *fail-open*, falha sob UAC com conta admin separada e não faz rollback ao abortar
- **Módulo:** `scripts/`
- **Local:** `scripts/instalar.ps1:69`, `81-83`, `87-120`
- **Descrição:**
  1. `$nivelOk` inicia como `$true` (`87`) e só vira `$false` se `$teste` existir **e** contiver `^ERRO_DESELEVACAO:` ou `S-1-16-(12288|16384)`. Se `winfind.exe --teste-usuario` crashar, não gerar o arquivo, gerar arquivo vazio ou retornar outro SID privilegiado (`S-1-16-20480`), o script apenas imprime `AVISO` e **prossegue iniciando a tarefa elevada**. `Start-Process` (`90`) tampouco checa `ExitCode`.
  2. `$teste = Join-Path $env:TEMP 'winfind_teste_usuario.txt'` (`88`) resolve para o `%TEMP%` da conta **administradora**. Se um usuário padrão elevou via UAC informando credenciais de outra conta admin, o processo des-elevado recebe *Access Denied* ao gravar em `$teste`; o arquivo não é criado e o *fail-open* ignora o erro.
  3. Mesmo quando `$nivelOk` é `$false` (`118-120`), o script já copiou `C:\Program Files\winfind\winfind.exe` (`69`) e **já registrou a Tarefa Agendada `winfind` com `AtLogOn` + `RunLevel Highest`** (`81-83`), sem rollback. No próximo logon a tarefa rejeitada roda como Admin.
- **Impacto:** Contorna a única trava de segurança da instalação que garante que aplicativos abertos não rodem elevados.
- **Correção sugerida:** Iniciar com `$nivelOk = $false` (*fail-closed*), exigindo `$pTeste.ExitCode -eq 0` e presença explícita de `\bS-1-16-8192\b`; gravar `$teste` em caminho acessível ao usuário padrão (derivado da etapa não-elevada); rodar o teste **antes** de registrar a tarefa ou executar rollback completo (`Unregister-ScheduledTask` + remoção de `$Destino`) no `catch`.

---

## 3. Achados de Severidade Alta

### 3.1 `winfind-ntfs`

#### ALTO-01 — Esgotamento da `shortlist` por pastas excluídas/deprioritizadas e truncamento prematuro
- **Local:** `crates/winfind-ntfs/src/arena.rs:387-473`
- **Descrição:** Na Fase 1, `shortlist` (teto de 90 itens por padrão) rejeita empates (`quick <= min_in_shortlist`, linha 415) **antes** de filtrar `excluded_dirs` (`Windows\WinSxS`, `$Recycle.Bin`), `deprioritized_dirs` (`node_modules`, `.git`, `target`, `Windows`), metafiles ou órfãos. Na Fase 2, ordena só por `quick_name_rank` e interrompe em `emitted >= max_candidates` (`452`).
- **Impacto:** Nomes comuns (`package.json`, `README.md`, `index.js`, `config.xml`, DLLs) têm 90+ cópias em `WinSxS`/`node_modules` com `quick = 500`, expulsando os arquivos reais do usuário da `shortlist` (retornando **0 resultados** se todas forem de `WinSxS`, ou descartando o arquivo real antes de pontuar).
- **Correção sugerida:** Marcar/checar ancestrais excluídos e deprioritizados antes de competir pela `shortlist` (ou penalizar deprioritizados no `quick_name_rank`) e pontuar toda a `shortlist` na Fase 2 antes de ordenar e truncar por `final_score`.

#### ALTO-02 — Arquivos pré-existentes modificados durante `FSCTL_ENUM_USN_DATA` podem desaparecer do índice
- **Local:** `crates/winfind-ntfs/src/volume.rs:279-294`, `378`
- **Descrição:** `scan_volume_mft` passa `HighUsn: j.NextUsn` em `MFT_ENUM_DATA_V0`. Se um arquivo pré-existente sofrer uma escrita (`USN_REASON_DATA_OVERWRITE`) durante o scan antes de seu FRN ser visitado, seu último USN ultrapassa `HighUsn` e o NTFS o omite da enumeração. Depois, `watch_usn_volume` filtra apenas `FILE_CREATE | FILE_DELETE | RENAME_NEW_NAME`, ignorando `DATA_OVERWRITE`.
- **Impacto:** Arquivos ativos no momento da inicialização somem do índice até uma reindexação manual.
- **Correção sugerida:** Passar `HighUsn: i64::MAX` em `MFT_ENUM_DATA_V0`, mantendo `index.last_usn = j.NextUsn` (capturado antes do scan) para que o watcher reaplique de forma idempotente eventos ocorridos durante a varredura.

#### ALTO-03 — `FSCTL_CREATE_USN_JOURNAL` sempre falha porque o volume abre apenas com `GENERIC_READ`
- **Local:** `crates/winfind-ntfs/src/volume.rs:171-186`, `226-263`
- **Descrição:** `open_volume` usa apenas `GENERIC_READ`, mas `FSCTL_CREATE_USN_JOURNAL` exige `GENERIC_READ | GENERIC_WRITE`. Em volumes NTFS sem journal pré-ativo, a criação sempre falha com `ERROR_ACCESS_DENIED`, `journal_id` fica `0` e `watch_usn_volume` encerra imediatamente (`lib.rs:364`).
- **Correção sugerida:** Ao receber `ERROR_JOURNAL_NOT_ACTIVE`, abrir um handle temporário com `GENERIC_READ | GENERIC_WRITE` para executar `FSCTL_CREATE_USN_JOURNAL`.

#### ALTO-04 — Evento auto-reset em `OVERLAPPED.hEvent` com `GetOverlappedResult(..., TRUE)` e `WAIT_FAILED` ignorado
- **Local:** `crates/winfind-ntfs/src/lib.rs:372`; `volume.rs:413-426`; `fallback.rs:199`, `233-246`
- **Descrição:** `watch_usn_volume` e `watch_single_dir` criam `io_event` como **auto-reset** (`bManualReset = 0`), aguardam com `WaitForMultipleObjects` (que limpa o evento) e chamam `GetOverlappedResult(..., 1)` (`bWait = TRUE`), violando a exigência Win32 de evento **manual-reset** (risco de deadlock). Além disso, `WAIT_FAILED` não é tratado e cai no `GetOverlappedResult` bloqueante, ignorando `stop`.
- **Correção sugerida:** Criar `io_event` com `bManualReset = 1`, cancelar I/O para qualquer retorno `wait != WAIT_OBJECT_0` (incluindo `WAIT_FAILED`) e usar `GetOverlappedResult(..., 0)` após `WAIT_OBJECT_0`.

#### ALTO-05 — Condição de corrida em `trigger_reindex()` / `run_full_index()` pode publicar índice obsoleto sem watcher
- **Local:** `crates/winfind-ntfs/src/lib.rs:143-156`, `273-351`
- **Descrição:** Cada reindexação cria uma nova thread `run_full_index` em paralelo. `stop.is_stopped()` não é verificado após o loop de `scan_volume_mft` (`304`) nem após `FallbackState::scan_dirs` (`338`). Uma thread antiga pode terminar por último, sobrescrever `engine.ntfs_volumes`/`fallback` com o snapshot antigo e iniciar um watcher que sai imediatamente (pois seu `stop` já está sinalizado).
- **Correção sugerida:** Serializar `run_full_index` (ou checar `stop.is_stopped()` sob lock de geração antes de publicar resultados/watchers) e propagar `stop` para dentro do scan.

#### ALTO-06 — Recriação/mudança de `UsnJournalID` não dispara `JournalReset` e `journal_id == 0` no recovery entra em loop
- **Local:** `crates/winfind-ntfs/src/volume.rs:433`, `444`; `crates/winfind-ntfs/src/lib.rs:411-426`
- **Descrição:** `wait_usn_batch` só trata `ERROR_JOURNAL_ENTRY_DELETED` (1181) e `ERROR_JOURNAL_NOT_ACTIVE` (1179). Quando o journal é recriado com novo `UsnJournalID`, o Windows retorna `ERROR_INVALID_PARAMETER` (87) (e `ERROR_JOURNAL_DELETE_IN_PROGRESS` = 1178 durante remoção), fazendo o watcher retentar eternamente com o `journal_id` antigo. No recovery (`lib.rs:413-419`), se `fresh.journal_id == 0`, o loop continua chamando `wait_usn_batch` com ID inválido.
- **Correção sugerida:** Tratar `1178` e verificar mudança de `UsnJournalID` via `FSCTL_QUERY_USN_JOURNAL` em erro `87`; no recovery, encerrar/aguardar com backoff se `fresh.journal_id == 0` e reabrir o handle se o volume for desmontado.

#### ALTO-07 — Modo fallback perde toda a subárvore ou vaza órfãos ao renomear, mover ou remover pastas
- **Local:** `crates/winfind-ntfs/src/fallback.rs:108-125`, `266-277`
- **Descrição:** `ReadDirectoryChangesW` notifica apenas a pasta pai renomeada/removida, não seus filhos. `remove_relative` remove só o nó da pasta (deixando todos os descendentes vazando em `path_to_ref` e `index.entries`) e `upsert_relative` insere só a pasta sem varrer seu conteúdo.
- **Correção sugerida:** Remover recursivamente todos os caminhos sob `<dir>\` em `remove_relative` e chamar `walk_dir` recursivamente em `upsert_relative` quando `is_dir == true`.

#### ALTO-08 — Fallback: off-by-2 descarta eventos de nomes de 1 caractere e ignora overflow de buffer
- **Local:** `crates/winfind-ntfs/src/fallback.rs:246-257`
- **Descrição:** A guarda `if n < size_of::<FILE_NOTIFY_INFORMATION>()` usa `16` bytes (struct com `[u16; 1]` + padding), embora o cabeçalho fixo tenha `12` bytes (`parse_notify_records:284`). Um arquivo de 1 caractere gera `12 + 2 = 14` bytes e é descartado. Além disso, `returned == 0` (sinal de estouro do buffer de 16 KiB em rajadas como `git checkout`/`npm install`) é ignorado silenciosamente, e erros persistentes de `GetOverlappedResult` fazem `continue` sem backoff (risco de spin de CPU).
- **Correção sugerida:** Tratar `n == 0` como overflow (disparando rescan da pasta), usar `n < 12`, aumentar o buffer (ex.: 64 KiB) e aplicar backoff/encerramento em erros fatais.

#### ALTO-09 — Fallback: `excluded_dirs` usa substring `.contains()` e `watch_single_dir` não aplica exclusões
- **Local:** `crates/winfind-ntfs/src/fallback.rs:77`, `266-277`
- **Descrição:** `walk_dir` usa `folded.contains(e)` em vez de correspondência por segmento: um padrão `""` exclui **todos** os arquivos e padrões curtos (`"bin"`, `"temp"`) excluem `combine.txt`, `template.docx`. Além disso, `watch_single_dir` nunca verifica `excluded_lower` em novos eventos.
- **Correção sugerida:** Reutilizar `path_matches_segment` (já corrigido em CRIT-04) tanto em `walk_dir` quanto em `upsert_relative`.

---

### 3.2 `winfind-win`

#### ALTO-10 — Ausência de recuperação de *device lost* (`D2DERR_RECREATE_TARGET`) no Direct2D
- **Local:** `crates/winfind-win/src/render.rs:262`, `469-474`, `505-508`; `window.rs:598-605`
- **Descrição:** O retorno de `self.rt.EndDraw(None, None)` é descartado (`let _ = ...`) e não há recriação de `ID2D1DCRenderTarget`, `Brushes` nem `icon_bitmaps`.
- **Impacto:** Após `Win+L`, RDP, TDR de driver, suspensão ou mudança de monitor, `D2DERR_RECREATE_TARGET` invalida permanentemente o render target e a janela passa a renderizar em branco/congelada até reiniciar o `winfind`.
- **Correção sugerida:** Checar `EndDraw`/`BindDC` para `D2DERR_RECREATE_TARGET`, recriar render target + brushes, limpar `icon_bitmaps` e solicitar novo repaint.

#### ALTO-11 — `SystemCommand::RegistryEditor` usa caminho inexistente (`System32\regedit.exe`)
- **Local:** `crates/winfind-win/src/actions.rs:670-675`
- **Descrição:** Chama `system32_exe("regedit.exe")`, mas no Windows 11 o executável real fica em `%SystemRoot%\regedit.exe` (`C:\Windows\regedit.exe`), não em `System32`.
- **Impacto:** A ação de sistema "Editor do Registro" sempre falha.
- **Correção sugerida:** Resolver `%SystemRoot%\regedit.exe` (como `explorer_exe()`) e executar via `run_deelevated_or_elevated`.

#### ALTO-12 — Hook `WH_KEYBOARD_LL` sequestra `Win+Shift+S`, oscila em auto-repeat e tem corrida no shutdown
- **Local:** `crates/winfind-win/src/hotkey.rs:123-204`, `221-265`
- **Descrição:**
  1. `is_win_key_down()` não verifica que `Shift`/`Ctrl`/`Alt` estão soltos: com `intercept_win_s = true`, **`Win+Shift+S`** (Ferramenta de Captura nativa do Windows 11) é sequestrado pelo `winfind`.
  2. Auto-repeat ao segurar `Win+R`/`Win+S` envia vários `WM_APP_HOOK_TOGGLE`, abrindo e fechando a janela rapidamente.
  3. `SendInput` síncrono dentro do callback `WH_KEYBOARD_LL` (sem ignorar `LLKHF_INJECTED`) reentra o hook e arrisca timeout do sistema (`LowLevelHooksTimeout`).
  4. `GetAsyncKeyState` dentro de `WH_KEYBOARD_LL` pode ficar defasado em relação ao evento atual.
  5. `HOOK_THREAD_ID` é publicado antes da fila de mensagens da thread existir (`PostThreadMessageW` no shutdown pode falhar silenciosamente e vazar a thread/hook); `stop_optional_keyboard_hook` não limpa `HOOK_TARGET` nem faz `join`.
- **Correção sugerida:** Rastrear modificadores no próprio hook (ignorando `LLKHF_INJECTED`), só interceptar quando apenas `Win` estiver pressionado, ignorar repetições enquanto `SWALLOW_*_UP` já for `true`, mover `SendInput` para fora do hook, criar a fila com `PeekMessageW` antes de publicar `HOOK_THREAD_ID` e dar `join` no encerramento.

#### ALTO-13 — `[terminal] shell` ignorado fora do modo admin e no modo elevado; escape de aspas quebrado
- **Local:** `crates/winfind-win/src/actions.rs:421-509`
- **Descrição:**
  1. Quando `!is_admin()` (`443-457`) ou `elevated == true` (`427-440`), `[terminal] shell` é completamente ignorado e o comando sempre roda no `cmd.exe`.
  2. `escape_double_quotes` (`507-509`) só troca `"` por `\"`, sem escapar `\` antes de `"` nem `\` no final — comandos triviais como `> cd C:\Users\` ou `> echo "C:\"` corrompem a linha de comando.
  3. Caminhos completos em `shell` (ex.: `C:\Windows\System32\cmd.exe`, documentado no `README.md:71`) caem no `else` e recebem flags `-NoExit -Command` do PowerShell.
- **Correção sugerida:** Aplicar `terminal.shell` nos 3 caminhos (des-elevado, usuário padrão, elevado), detectar `cmd.exe` por `file_name()` e usar `-EncodedCommand` (UTF-16LE Base64) para PowerShell/`pwsh` (ou escape compatível com `CommandLineToArgvW`).

#### ALTO-14 — Injeção e quebra de linha de comando em `open_path_deelevated`, `open_url_deelevated` e `run_deelevation_test`
- **Local:** `crates/winfind-win/src/actions.rs:370-381`, `395`, `738`
- **Descrição:**
  1. `open_path_deelevated` abre arquivos não-`.exe` via `cmd.exe /c start "" "{target}" {a}`. O `cmd.exe` expande `%VAR%` mesmo entre aspas (quebrando nomes válidos no NTFS com `%`) e interpreta metacaracteres (`&`, `|`, `>`, `<`, `^`, `%`) em `args` como comandos de shell.
  2. `open_url_deelevated` (`395`) interpola `url` sem escapar `"`.
  3. `run_deelevation_test` (`738`) interpola `output_path` em `> "{output_path}"` sem sanitizar `"` ou `%`.
- **Correção sugerida:** Abrir arquivos/URLs des-elevados via automação do Shell do Explorer (`IShellDispatch2::ShellExecute`) ou sanitizar/escapar rigorosamente aspas e metacaracteres.

#### ALTO-15 — UIPI bloqueia `TaskbarCreated` quando elevado — ícone da bandeja some ao reiniciar o Explorer
- **Local:** `crates/winfind-win/src/window.rs:924-932`
- **Descrição:** `allow_uipi_message` é chamado para `show_msg` (`932`), mas não para `TaskbarCreated` (`926-930`). Como `winfind.exe` roda em integridade Alta e `explorer.exe` em Média, o Windows bloqueia o broadcast `TaskbarCreated` e o ícone da bandeja nunca é recriado após um reinício do Explorer.
- **Correção sugerida:** Chamar `allow_uipi_message(ctrl_hwnd, taskbar_msg);`.

#### ALTO-16 — Leitura potencialmente fora dos limites (UB) em `read_clipboard_text`
- **Local:** `crates/winfind-win/src/actions.rs:572-582`
- **Descrição:** O laço `while len < 16_384 && *ptr.add(len) != 0` assume terminador nulo sem consultar `GlobalSize(handle)`. Se outra aplicação colocar um `HGLOBAL` menor sem `\0` em `CF_UNICODETEXT`, ocorre leitura fora dos limites (UB / *access violation*).
- **Correção sugerida:** Limitar `len < (GlobalSize(handle) / size_of::<u16>()).min(16_384)`.

#### ALTO-17 — `WM_MOUSEWHEEL` ignora `WHEEL_DELTA` (120) — quebrado em Precision Touchpads
- **Local:** `crates/winfind-win/src/window.rs:342-348`, `802-806`
- **Descrição:** `if wheel_delta > 0 { -1 } else { 1 }` move um item inteiro a cada micro-delta de Precision Touchpad, trata `wheel_delta == 0` como `+1` e ignora múltiplos notches (`±240`).
- **Correção sugerida:** Acumular `wheel_delta` em `wheel_accum: i32`, extrair `steps = wheel_accum / 120`, manter `wheel_accum %= 120` e mover `-steps as isize` quando `steps != 0`.

---

### 3.3 `winfind-providers`

#### ALTO-18 — `parse_link_info` interpreta cabeçalho binário como caminho quando `base_ansi == 0`/`suffix_ansi == 0` e não valida `header_size`/`LinkInfoFlags`
- **Local:** `crates/winfind-providers/src/apps.rs:490-535`, `568-578`
- **Descrição:**
  1. `read_cstr_ansi` testa `if offset == 0`, mas recebe `start + base_ansi` / `start + suffix_ansi` (onde `start >= 76`). Quando `base_ansi == 0` ou `suffix_ansi == 0` (válido em `.lnk` de rede ou sem sufixo pela spec MS-SHLLINK), `start + 0 != 0` e o parser lê bytes binários do cabeçalho `LinkInfo` como texto, corrompendo o caminho.
  2. Não valida `LinkInfoFlags` (`start + 8`, bit `0x01`) nem `header_size <= size` antes de ler `start + 28`/`32` (lê fora de `LinkInfo` em `.lnk` corrompidos).
  3. Ao concatenar `base` e `suffix` (`527`), não insere `\` quando nenhum dos dois tem separador.
- **Correção sugerida:** Validar `header_size <= size`, `link_flags & 0x01 != 0`, exigir offsets relativos `>= header_size` e `< size` com `checked_add`, e inserir `\` ao unir `base` e `suffix` não-vazio quando necessário.

#### ALTO-19 — `lnk_entry` nunca extrai `exe_stem` do alvo `.exe`
- **Local:** `crates/winfind-providers/src/apps.rs:315-337` (linha 330)
- **Descrição:** `lnk_entry` define `exe_stem: fold_str(title)` em vez de extrair `target.file_stem()`. Como `dedup_entries` remove as entradas de `App Paths`/`PATH` para o mesmo `.exe`, digitar `notepad` não encontra `"Bloco de Notas.lnk"`, `winword` não encontra `"Word.lnk"`, `mspaint` não encontra `"Paint.lnk"`, etc.
- **Correção sugerida:** Extrair `exe_stem` de `valid_target.file_stem()` (fazendo fallback para `fold_str(title)` apenas quando não houver `valid_target`).

#### ALTO-20 — `dedup_entries` e ID de `AppsProvider` ignoram `args`, descartando atalhos distintos com o mesmo `.exe`
- **Local:** `crates/winfind-providers/src/apps.rs:112-114`, `189`, `354-373`
- **Descrição:** `path_key()` usa apenas `self.target`. Dois atalhos do Menu Iniciar com o mesmo executável e argumentos diferentes (ex.: PWAs `msedge_proxy.exe --app-id=...`, *Developer Command Prompt* vs *Command Prompt*, perfis do PowerShell) colidem em `seen_paths` e no ID `app:{path_key}`, descartando atalhos legítimos.
- **Correção sugerida:** Incluir `args` normalizado em `path_key()` e no `id` (ou só deduplicar por caminho quando `args.is_none()`).

#### ALTO-21 — Vírgula decimal quebra funções multi-argumento sem espaço (`min(5,2) = 5.2`) e falta validação de aridade
- **Local:** `crates/winfind-providers/src/calc.rs:693-701`, `1042-1118`
- **Descrição:**
  1. `arithmetic` tenta `comma_decimal = true` antes de `false`. Em `min(5,2)`, `5,2` vira `5.2`; como `Min`/`Max` não exigem `args.len() >= 2`, retorna `5.2` em vez de `2` (e `min(1,2,3)` retorna `1.2`).
  2. Nenhuma função unária (`sqrt`, `round`, `sin`, etc.) valida `args.len() == 1`, fazendo `round(3.14159, 2)` descartar silenciosamente o `2` e retornar `3`.
- **Correção sugerida:** Validar aridade em `apply_function` (`== 1` para unárias; `>= 2` para `Min`/`Max`) e tratar `,` dentro de listas de argumentos de funções como separador de argumento antes de separador decimal.

#### ALTO-22 — `i64::checked_shl` não detecta overflow aritmético (`1 << 63` vira negativo, `2 << 63` vira `0`)
- **Local:** `crates/winfind-providers/src/calc.rs:855-866`
- **Descrição:** Em Rust, `i64::checked_shl` só valida `bits < 64` e faz wrap dos bits deslocados. Assim `1 << 63` resulta em `-9223372036850000000` e `2 << 63` resulta em `0`.
- **Correção sugerida:** Checar overflow real antes/após o shift (ex.: `result.checked_shr(bits) == Some(lhs)` e preservação de sinal), retornando `None` em caso de overflow.

#### ALTO-23 — `format_number` arredonda inteiros exatos de 13–15 dígitos para 12 algarismos significativos
- **Local:** `crates/winfind-providers/src/calc.rs:1123-1153` (linha 1145)
- **Descrição:** `round_significant(value, 12)` é aplicado antes de checar se `value` é inteiro exato. Expressões dentro da precisão exata de `f64` (`< 2^53`), como `1000000000000 + 1`, exibem `"1000000000000"`.
- **Correção sugerida:** Se `value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0`, formatar diretamente como `i64` sem reduzir para 12 dígitos.

#### ALTO-24 — Perda de bits em literais hex/bin/oct > 53 bits e sinal inconsistente na conversão de base negativa
- **Local:** `crates/winfind-providers/src/calc.rs:197-204`, `233-261`, `297-317`
- **Descrição:**
  1. `parse_number_literal` converte `u64` para `f64`, truncando silenciosamente bits inferiores acima de `2^53` (`0x123456789ABCDEF1` mostra detalhe `0x123456789ABCDF00`).
  2. Em `base_conversion` (`309-312`), `-10 em hex` exibe `display = "-0xA"`, mas `alternative` usa `{integer:b}` em complemento de dois (`"0b1111...110110"`).
  3. `-0xFF` / `+0xFF` perdem os detalhes hex/bin em `literal_only` (`242-245`).
- **Correção sugerida:** Parsear literais inteiros diretamente em `i128` em `literal_only`/`base_conversion`, retirar o sinal antes de verificar `0x`/`0b`/`0o` e usar `format_in_base` também para `alternative`.

#### ALTO-25 — `WinRunProvider::autocomplete_path` falha em caminhos terminados em `\`, não completa `%VAR%` e bloqueia a UI thread
- **Local:** `crates/winfind-providers/src/winrun.rs:58-88`; `crates/winfind-win/src/window.rs:366-375`
- **Descrição:**
  1. `if prefix.is_empty() { return None; }` (`70-72`): como o próprio autocomplete adiciona `\` a pastas (`85`), apertar `Tab` uma segunda vez (ou em `C:\`, `%APPDATA%\`, `%SystemDrive%`) não faz nada.
  2. Contraria `README.md:21`: `%APP` + `Tab` não autocompleta nomes de variáveis de ambiente.
  3. Falha em caminhos com aspas (`"C:\Prog`) e mistura `/` com `\`.
  4. É chamado sincronamente na UI thread (`window.rs:369`), onde `fs::read_dir` em caminho UNC offline ou `WinSxS` congela a interface.
- **Correção sugerida:** Suportar `prefix.is_empty()` (sugerir 1º filho), implementar completação de `%VAR%` via `std::env::vars()`, suportar aspas/normalizar `/` e evitar I/O bloqueante em UNC na UI thread.

#### ALTO-26 — `WinRunProvider::search_unified` ignora caminhos entre aspas ("Copiar como caminho" do Win11) e caminhos com argumentos
- **Local:** `crates/winfind-providers/src/winrun.rs:97-100`, `202-211`, `481-488`
- **Descrição:** Colar `"D:\winfind\README.md"` (formato padrão de "Copiar como caminho" do Windows 11) ou digitar `C:\Windows\System32\notepad.exe C:\foo.txt` ou `"my tool.exe" --flag` retorna zero resultados.
- **Correção sugerida:** Implementar `split_command_line(raw) -> (head, args)` respeitando aspas, testar se `head` (sem aspas, com `expand_env_vars`) é um caminho existente e aceitar caminhos entre aspas em `emit_path_items`.

#### ALTO-27 — `resolve_executable` aceita DLLs/INIs como comando executável e ignora executáveis com ponto no nome
- **Local:** `crates/winfind-providers/src/winrun.rs:444-464`
- **Descrição:** Qualquer token com extensão (`kernel32.dll`, `desktop.ini`) é aceito como comando com score `1800` sem checar `EXECUTABLE_EXTENSIONS`. Inversamente, `python3.12` tem `extension() == Some("12")`, então o código nunca tenta `python3.12.exe`.
- **Correção sugerida:** Só tratar como extensão executável quando pertencer a `EXECUTABLE_EXTENSIONS` (case-insensitive); caso contrário, sempre testar `{token}.{ext}`.

---

### 3.4 `winfind-core`, `winfind-app` e `scripts/`

#### ALTO-28 — Atalho do Menu Iniciar não faz nada enquanto `winfind` está rodando (`MultipleInstances IgnoreNew`)
- **Local:** `scripts/instalar.ps1:73`, `80`, `198-199`, `211` (vs `README.md:93-101, 134`)
- **Descrição:** A tarefa `winfind` é criada com `-MultipleInstances IgnoreNew` (`80`) e sem `--show` (`73`), enquanto o atalho do Menu Iniciar executa `schtasks.exe /run /tn "winfind"` (`198-199`). Enquanto o `winfind` já está em execução (estado normal), o Agendador ignora silenciosamente o `schtasks /run` sem lançar a 2ª instância que acordaria a janela existente via `MSG_SHOW_EXISTING`. E se estiver parado, inicia sem `--show` (só vai para a bandeja).
- **Correção sugerida:** Usar `-MultipleInstances Parallel` (deixando o Named Mutex existente cuidar da instância única e focar a janela) ou configurar o atalho/ação sob demanda para sinalizar/abrir a janela com `--show`.

#### ALTO-29 — Condição de corrida na inicialização sobrescreve permanentemente o status com `"Indexando..."`
- **Local:** `crates/winfind-app/src/main.rs:257-325`; `crates/winfind-win/src/window.rs:114-119`
- **Descrição:** `ntfs.start_background()` inicia na linha 257; logo depois `AppsProvider::new()` roda sincronamente na thread principal (`259`), e só na linha 319 a thread principal chama `ui_handle.post_status(...)` com `"Indexando..."`. Se o fallback/NTFS terminar antes de `AppsProvider::new()`, o status final é sobrescrito no único slot `inbox.status` e a UI fica presa em `"Indexando..."`.
- **Correção sugerida:** Postar o status inicial **antes** de chamar `ntfs.start_background()` (e preferencialmente inicializar `AppsProvider` em background).

#### ALTO-30 — `frecency` grava queries com prefixo (`:`, `/`, `>`, `=`), mas consulta sem prefixo
- **Local:** `crates/winfind-app/src/main.rs:57` vs `299`; `crates/winfind-win/src/window.rs:509`
- **Descrição:** `on_activate` grava `query` bruta (`":servicos"`, `"/projetos"`), enquanto o worker de busca consulta `store.boost(&parsed.text, ...)` já sem o prefixo (`"servicos"`, `"projetos"`). O bônus por query (`EXACT`/`PREFIX`) nunca casa em modos prefixados.
- **Correção sugerida:** Normalizar consistentemente em ambos (`ParsedQuery::parse(query).text` ou chave canônica `modo + texto`).

#### ALTO-31 — `desinstalar.ps1` ignora código de saída da etapa elevada e apaga atalhos/dados mesmo em erro
- **Local:** `scripts/desinstalar.ps1:79-88`
- **Descrição:** `Start-Process powershell -Verb RunAs -Wait` não usa `-PassThru` nem checa `ExitCode`. Se a remoção da tarefa ou de `C:\Program Files\winfind` falhar (`exit 1`), o script continua, apaga o atalho e `%LOCALAPPDATA%\winfind` (com `-ApagarDados`) e encerra com código `0`.
- **Correção sugerida:** Usar `-PassThru` e abortar com erro caso `$pAdmin.ExitCode -ne 0`.

#### ALTO-32 — Escrita "atômica" de `frecency.json` remove o arquivo anterior antes de renomear e vaza `.tmp`
- **Local:** `crates/winfind-core/src/frecency.rs:200`, `215-238`
- **Descrição:** Se o primeiro `fs::rename(&tmp, path)` falhar (ex.: antivírus segurando handle), a linha 227 chama `fs::remove_file(path)` antes do segundo `rename`, criando janela de perda de dados. Além disso, o nome temporário é fixo (`<arquivo>.tmp`) e não é limpo se o fallback `write_synced` retornar erro.
- **Correção sugerida:** Não deletar `path` antes de renomear; usar nome temporário único, fazer retry breve em erro transitório (ou `MoveFileExW` / `ReplaceFileW`) e garantir limpeza do `.tmp` em qualquer caminho de erro.

---

## 4. Achados de Severidade Média

### `winfind-ntfs`
1. **Crescimento ilimitado de `name_arena` e tombstones em `entries` (`volume.rs:382`, `arena.rs:148-200`):** `ReturnOnlyOnClose: 0` reemite `FILE_CREATE`/`RENAME_NEW_NAME` a cada escrita até o fechamento; `upsert` sempre adiciona cópia nova em `name_arena` sem checar se nada mudou, e `remove` não recicla slots nem compacta a arena (tornando `if entry.is_deleted()` em `arena.rs:161` código morto). Degrada RAM e latência ao longo do tempo.
2. **Consultas multi-termo com letra de unidade (`D:\winfind\plano`, `C: notepad`) sempre retornam 0 resultados em NTFS (`arena.rs:238-295, 311, 365-384`):** `matches_extra_terms_in_ancestors` para em `NTFS_ROOT_MFT_INDEX` sem testar `self.root_prefix` (`"d:"`). Além disso, usa limite de profundidade `48` enquanto `reconstruct_path` usa `64`.
3. **Avanço do cursor (`buf[0]`) perdido quando `bytes_returned == 8` (`volume.rs:328-334, 457-464`):** `wait_usn_batch` retorna antes de atualizar `*start_usn` (risco de busy-loop) e `scan_volume_mft` sai do loop antes de atualizar `StartFileReferenceNumber` (scan truncado).
4. **Filtro de metafiles NTFS vaza `$Extend\*` (`$UsnJrnl`, `$ObjId`, `$RmMetadata`) e oculta pastas legítimas `D:\$Backup` na raiz (`arena.rs:457-463`):** Checa apenas `name.starts_with('$')` sob record 5 em vez de filtrar FRNs reservados `< 24` e `$Extend` (record 11).
5. **Inconsistência doc vs código — volumes não-NTFS (FAT32/exFAT/pendrives) nunca entram em fallback quando há qualquer volume NTFS (`lib.rs:304-331`, `volume.rs:138` vs `README.md:127-128`, `PLANO.md:72`):** Se ao menos um volume NTFS carregar, `engine.fallback` é forçado para `None`; e `detect_ntfs_volumes` exige `DRIVE_FIXED` mesmo para letras explícitas em `index_volumes`.
6. **Hardlinks NTFS não suportados (`arena.rs:96`, `volume.rs:378`):** `ref_to_idx` é 1:1 por `file_ref` e `USN_REASON_HARD_LINK_CHANGE` é ignorado, deixando caminhos fantasma quando o hardlink indexado é removido mas outro sobrevive.
7. **`excluded_dirs` e `deprioritized_dirs` não normalizam `/` nem `\` nas bordas (`lib.rs:107-108, 457-459`, `arena.rs:563-579`):** Configurações como `"Windows/WinSxS"` ou `"\\Windows\\WinSxS\\"` nunca casam.
8. **Possível `CloseHandle(NULL)` em `OwnedEvent::drop`, `io_event` sem RAII e `sleep(2s)` não interrompível (`volume.rs:68-85`, `lib.rs:372, 421, 425, 431-433`):** Falta checar nulo no `drop`, usar RAII para `io_event` e substituir `thread::sleep(2s)` por `WaitForSingleObject(stop, 2000)`.
9. **Ausência de guarda `n <= buf_byte_len` antes de `slice::from_raw_parts` e cast `as u32` em `wait_usn_batch` (`volume.rs:337, 392, 467`, `fallback.rs:260`):** Assumem `bytes_returned <= buf_byte_len` sem clamp/validação.

### `winfind-win`
10. **Vazamento de `HGLOBAL` em erros e violação de contrato MSDN (`OpenClipboard(NULL)`) (`actions.rs:512-553`):** `GlobalFree(hmem)` não é chamado se `GlobalLock`/`SetClipboardData` falharem; `OpenClipboard(NULL)` + `EmptyClipboard()` pode fazer `SetClipboardData` falhar segundo MSDN.
11. **Vazamento de 3 handles `HICON` (`tray.rs:48, 163-167, 178-195`, `window.rs:850`):** `LoadImageW` é chamado sem `LR_SHARED` e nunca tem `DestroyIcon`.
12. **Vazamento de COM e `HWND` nos retornos de erro de `run_event_loop` (`window.rs:871-936`):** Falhas em `register_class`, criação de janela ou `Renderer::new` retornam sem `DestroyWindow`/`CoUninitialize`.
13. **`ctrl_wnd_proc` não trata `WM_CLOSE`, `WM_DESTROY` nem `WM_ENDSESSION` (`window.rs:692-761`):** `taskkill /IM winfind.exe` (sem `/F`) ou logoff pode destruir `ctrl_hwnd` sem chamar `PostQuitMessage(0)`, deixando o processo zumbi com mutex e hook ativos.
14. **Overflow vertical em telas pequenas/DPI alto e âncora desatualizada em `WM_DPICHANGED` (`window.rs:283-301, 657-659, 807-817`):** `y + 575 DIPs` ultrapassa `work.bottom` em 1080p @ 175% ou 768p @ 125%; `WM_DPICHANGED` não recalcula `(anchor_x, anchor_y)`.
15. **`WM_ACTIVATE` suprime `DefWindowProcW` em `WA_ACTIVE`/`WA_CLICKACTIVE` (`window.rs:818-832`):** Clicar na janela quando ela está visível mas sem foco de teclado ativa a janela sem chamar `SetFocus`.
16. **Erro de `register_toggle_hotkey` descartado silenciosamente (`window.rs:943`):** Conflito de atalho ou sintaxe inválida em `[hotkey] toggle` não gera nenhum aviso na bandeja.
17. **Scroll horizontal do input salta abruptamente e clique na lupa move o cursor para texto oculto (`render.rs:413, 664-667`):** Falta histerese no `scroll_x` e clamp `(x_dip - INPUT_LEFT).max(0.0)` em `hit_test_input`.
18. **`parse_hotkey` rejeita `"Alt+ESPAÇO"` maiúsculo e aceita múltiplas teclas principais (`hotkey.rs:53-84`):** Usa `to_ascii_lowercase()` (`'Ç'` não vira `'ç'`), sobrescreve `vk` em `"Alt+A+B"` e ignora segmentos vazios (`"Alt++Space"`).
19. **Cache de ícones é FIFO (não LRU como documentado) e `write_tip` pode cortar par substituto UTF-16 (`icons.rs:1, 54-69`, `tray.rs:169-175`):** `CacheState::get` não promove a chave em `self.order`; truncamento por unidade UTF-16 pode deixar *high surrogate* isolado.

### `winfind-providers`
20. **Falta de cancelamento cooperativo em I/O de `winrun.rs` e precedência invertida do `PATH` (`winrun.rs:261-298, 424-464`):** `resolve_executable` (até `6*N` chamadas `is_file()`) e `list_entries` não checam `cancel.is_cancelled()`; `search_dirs()` faz `split(';')` (quebra entradas com aspas), não deduplica e coloca `System32` antes do `PATH` do usuário (invertendo precedência para `curl`, `ssh`, `tar`, `python`).
21. **`list_entries` classifica junctions e symlinks de diretório como arquivos (`winrun.rs:275`):** `file_type().is_dir()` retorna `false` para NTFS junctions/symlinks de pasta no Windows.
22. **`expand_percent_vars` falha se houver `%` isolado antes de `%VAR%` (`winrun.rs:167-197`):** `"100% %USERPROFILE%"` consome o `%` inicial de `%USERPROFILE%` e impede a expansão.
23. **Inconsistência entre `looks_like_calculation` e o avaliador (`calc.rs:120-168, 273-282, 339-354, 482-486`):** `"in"`, `"como"`, `"="` funcionam com `=` mas não no modo unificado; `"BINÁRIO"` maiúsculo e `"quilômetro"` com acento são rejeitados; `2gb em mb` (sem espaço) falha; `MATH_WORDS` (incluindo `"log"`) é código morto e `sin(pi)` falha no modo unificado.
24. **Semântica de porcentagem (`10% + 20% = 0.12`) e falsos positivos de `" de "`/`" of "` em modo unificado (`calc.rs:140, 881-886, 907`):** `additive` não trata `(Pct, Pct)` e `Kw::De`/`Of` multiplica quaisquer dois números (buscas como `"2 de 10"` disparam a calculadora no topo com score 5000).
25. **Alias `"hibernar"` aciona `SystemCommand::Sleep` (`system.rs:246-256`, `actions.rs:702-708`):** `SetSuspendState(false, false, false)` suspende em RAM, não hiberna em disco — risco de perda de estado se a energia for cortada.
26. **`is_noise` em `apps.rs` usa `.contains()` sem fronteira de palavra e falha em `"Leia-me"` / `"Read Me"` (`apps.rs:31-45, 309-312`):** Pode ocultar apps com `"Helper"` ou `"Emanuel"` no nome, enquanto não filtra `"Leia-me"` com hífen nem `"Read Me"` com espaço.
27. **`lnk_entry` não expande `%VAR%` em `working_dir` (`apps.rs:322, 468-475`):** Atalhos com `%HOMEDRIVE%%HOMEPATH%` ou `%USERPROFILE%` têm `working_dir` ignorado em `actions.rs:260`.
28. **`WinRunProvider::emit_command_item` sobrescreve apps do `AppsProvider` com ícone genérico de terminal (`winrun.rs:502-519`, `main.rs:90-109`):** Score `1800` vence `AppsProvider` na deduplicação por caminho, substituindo o título localizado e o ícone real do executável pelo ícone de terminal.

### `winfind-core`, `winfind-app` e `scripts/`
29. **`on_activate` ignora `ActivationMode` para `ReindexNtfs` e `OpenConfig` (`main.rs:61-68`):** `Ctrl+C` e `Ctrl+Enter` executam a reindexação ou abrem `config.toml` em vez de copiar/ignorar; `Ctrl+Shift+Enter` em `OpenConfig` abre des-elevado.
30. **`on_activate` faz I/O síncrono (`sync_all` + `rename`) segurando `Mutex<FrecencyStore>` na thread de UI (`main.rs:53-59`, `window.rs:512`):** Viola `PLANO.md:112` (*"UI Thread: zero I/O, zero lock pesado"*) e trava o loop Win32 / disputa mutex com `winfind-search`.
31. **DP do fuzzy matcher diverge de `score_positions` e `BONUS_EXACT_CASE` fica invertido (`fuzzy.rs:244-361` vs `365-429`, `query.rs:51-52`):** `optimal_positions` não modela `BONUS_PREFIX` (+80), `CONSECUTIVE_RUN_BONUS` nem `TRAILING_PENALTY`, e `q.terms` chega sempre em minúsculas — `"readme"` em `"README_readme.md"` escolhe `[7..13]` (367) em vez do prefixo `[0..6]` (421), perdendo para `"README_other.md"`.
32. **`fast_subsequence_match` compara bytes UTF-8 individuais (`fuzzy.rs:95-112`, `arena.rs:254, 286`):** Gera falsos positivos multi-byte (ex.: `"α"` casa em `"β±"`), vazando resultados inválidos em buscas multi-termo por ancestrais no NTFS.
33. **`Config::save_to_path` falha para caminhos relativos sem pai (`config.rs:165-171`):** `Path::new("config.toml").parent()` é `Some("")` e `create_dir_all("")` retorna erro (diferente de `frecency.rs:81-83`).
34. **Comentário em `config.toml` contradiz código e `README.md` (`config.rs:209` vs `README.md:45`, `main.rs:72-81`):** Afirma que clicar em "Reindexar" na bandeja aplica mudanças do `config.toml`, mas `on_reindex()` nunca recarrega a configuração.
35. **`Config::load_from_path` e `FrecencyStore::load` não removem UTF-8 BOM (`\u{FEFF}`) (`config.rs:151-162, 191-195`, `frecency.rs:69-72`):** Arquivos salvos com BOM por editores Windows / PowerShell 5.1 falham o parse e descartam silenciosamente toda a configuração.
36. **`apply_display_prefs` trunca `title` com `show_extensions = false` sem filtrar `match_positions` (`main.rs:111-123`):** Deixa índices fora dos limites em `match_positions`, violando o contrato em `model.rs:173`.
37. **`deduplicate_results` não normaliza `/` nem `\` final (`main.rs:98-106`):** `C:/Windows`, `C:\Windows\` e `C:\Windows` aparecem duplicados.
38. **Análise de argumentos CLI frágil (`main.rs:193-222`):** Itera `args[0]`, ignora flags desconhecidas (ex.: `--synthetic` sozinho abre GUI), aceita `--show` como arquivo de `--teste-usuario`, cria `config.toml` em `--bench-ntfs --synthetic` e não anexa console em erros de `--teste-usuario`.
39. **`FrecencyStore::boost` soma exato + prefixo e escaneia todos os buckets por item sob Mutex (`frecency.rs:123-156`, `main.rs:296-301`):** Prefixo curto `"co"` pode pontuar `6×` enquanto a query completa `"code"` pontua `4×`; `fold_str` aloca e varre até 500 buckets repetidamente para cada item.
40. **`instalar.ps1` quebra se rodado na raiz de um drive (ex.: `E:\instalar.ps1`) (`instalar.ps1:42, 146`):** `Split-Path -Parent 'E:\'` retorna `""`, lançando erro em `Join-Path` antes mesmo de testar `E:\winfind.exe`.
41. **`Stop-Process -Force` sem `-ErrorAction SilentlyContinue` sob `$ErrorActionPreference = 'Stop'` (`instalar.ps1:62`, `desinstalar.ps1:42`):** Corrida TOCTOU se o processo encerrar entre `Get-Process` e `Stop-Process`.
42. **`instalar.ps1` não remove `$logAdmin` antigo antes da etapa elevada e `desinstalar.ps1` imprime confirmação de remoção mesmo quando `Remove-Item` falha (`instalar.ps1:139, 188-190`, `desinstalar.ps1:91-99`).**

---

## 5. Achados de Severidade Baixa e Inconsistências Menores

| Módulo | Local | Descrição |
| --- | --- | --- |
| `Cargo.toml` | `Cargo.toml:16` | Campo `workspace.package.authors` nunca herdado por nenhum crate (gera warning no `cargo clippy`). |
| `winfind-core` | `fuzzy.rs:76-78` | `fold_char('Ÿ')` retorna `'ÿ'` em vez de `'y'`, quebrando idempotência de `fold_str`. |
| `winfind-core` | `config.rs:240-248` | `default_toml_commented()` omite a chave `fallback_dirs` se pastas padrão não existirem (ex.: OneDrive KFM). |
| `winfind-core` | `config.rs:165-203` | `sanitize()` não trata `hotkey.toggle = ""` nem faz escrita atômica em `save_to_path`. |
| `winfind-core` / `app` | `query.rs:42-43`, `main.rs:54-59` | `//servidor/pasta` cai em `QueryMode::Folders`; `on_activate` grava cada expressão de calculadora (`calc:result`) em `frecency.json`. |
| `winfind-ntfs` | `lib.rs:59-67, 311-316, 419` | `tray_tooltip()` omite `warning` quando `ntfs_active == true`, `JournalReset` apaga aviso prévio e contagem de entradas não atualiza ao vivo. |
| `winfind-ntfs` | `volume.rs:488-513` | `parse_usn_records` exige 64 bytes antes de ler cabeçalho comum de 8 bytes (quebra se vier registro V4 menor) e não checa `fn_off >= 60` nem `checked_add`. |
| `winfind-ntfs` | `fallback.rs:51-52, 136`, `arena.rs:322-330` | Raiz de drive `D:\` no fallback reconstrói caminho relativo `"D:"`, e `title` exibe caminho completo da pasta raiz. |
| `winfind-ntfs` | `volume.rs:124-131` | `filter_letters` aceita qualquer palavra iniciada pela letra do volume (ex.: `"Data"` casa `'D'`). |
| `winfind-ntfs` | `lib.rs:276`, `volume.rs:269` | `.expect("stop_signal mutex")` (inconsistente com resto do crate) e nome de API incorreto (`FSCTL_QUERY_USN_JOURNAL` quando falha `CREATE`). |
| `winfind-ntfs` | `arena.rs:360, 480-488`, `lib.rs:76-84, 487`, `Cargo.toml:16, 25-26` | `q.folded.len() < 2` conta bytes UTF-8; `format_count(999_600)` gera `"1000k"`; `run_benchmark` rotula fallback sempre como `"sem admin"`; `windows-sys` sob `cfg(windows)` mas usado sem `cfg`; `tempfile` em `dev-dependencies` sem uso. |
| `winfind-providers` | `system.rs:362, 376, 381-383`, `winrun.rs:114` | Ordenam todo o vetor `out` (incluindo itens de provedores anteriores) em vez de `&mut out[start..]`. |
| `winfind-providers` | `winrun.rs:387-405` | `normalize_url` aceita esquemas vazios (`"https://"`, `"mailto:"`, `"ms-:"`, `"www.."`). |
| `winfind-providers` | `calc.rs:104, 122, 537-538, 728, 746` | `scan_number` não checa `is_finite()` (`1/1e999 -> 0`); `,5 + 1` falha no tokenizer; tokens mortos `Kw::Em`/`Kw::To`; limite 256 vs 512 bytes. |
| `winfind-providers` | `apps.rs:177-179, 388, 562, 577, 761-779` | Zera `match_positions` quando `stem` vence `title`; `PATH` sem normalizar barra final; `HKLM` antes de `HKCU` em `App Paths` (e descarta alias da subchave); ANSI decodificado como Latin-1 em vez de Windows-1252. |
| `winfind-providers` | `system.rs:73, 169-182, 212-224` | Faltam aliases EN (`"disk management"`, `"uninstall"`) e espaços múltiplos perdem `EXACT_ALIAS_BONUS`. |
| `winfind-providers` | `winrun.rs:255-257, 567, 730-762` | `path_id` diferencia barra final e usa `to_ascii_lowercase()`; 2 testes dependem de `C:\Windows\System32` real. |
| `winfind-win` | `actions.rs:4-7`, `AGENTS.md:40` | Comentários mencionam `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`, mas o código usa `CreateProcessWithTokenW` com token duplicado do Explorer. |
| `winfind-win` | `window.rs:680-684` | `force_foreground` chama `AttachThreadInput(..., 0)` mesmo quando o attach inicial falhou. |
| `winfind-win` | `window.rs:505-513`, `actions.rs:599-604` | `Ctrl+Enter` em itens sem caminho (Calculadora, URL, `>`, sistema) oculta a janela e grava *frecency* sem executar nada. |
| `winfind-win` | `icons.rs:207, 262-277`, `window.rs:988-991` | Ícones monocromáticos são descartados; `BITMAPINFO` reutilizado entre chamadas `GetDIBits`; UNC offline bloqueia a fila única de ícones; `notify_hwnd` não é zerado antes de `DestroyWindow`. |
| `winfind-win` | `render.rs:400-402, 604` | `Renderer::set_translucent` nunca é chamado; `INPUT_RIGHT_PAD` (112 DIPs) fica reservado mesmo sem badge visível. |
| `winfind-win` | `input.rs:98-108` | Colar `\r\n` substitui por dois espaços (`"  "`) em vez de um. |
| `scripts/` | `instalar.ps1:189`, `desinstalar.ps1:36, 86` | Filtro regex de `Start-Transcript` é acoplado a Windows PT-BR e pode ocultar mensagens reais começando por `Configuração`, `Nome`, `Processo`, etc. |
| `scripts/` | `instalar.ps1:9, 48-55, 148-150` | `%TEMP%\winfind_build` não é limpo após instalar; `-Desinstalar` não é documentado no `README.md` nem repassa `-ApagarDados`. |

---

## 6. Pontos Positivos Confirmados

- **Calculadora sem panics:** profundidade limitada (`MAX_DEPTH = 64`), tamanho limitado (`MAX_INPUT_LEN = 512`, `MAX_TOKENS = 512`), divisão/módulo por zero e `i64::MIN.unsigned_abs()` tratados corretamente.
- **Core resiliente:** `CancelToken` (geração atômica `AcqRel`/`Relaxed`), `fuzzy_match` operando em `Vec<char>` (sem slicing inválido de UTF-8), `FrecencyStore` protegido contra timestamps futuros, overflow e arquivos corrompidos/gigantes (>16 MiB).
- **Configuração alinhada ao `README.md`:** todos os valores padrão e intervalos de clamp (`max_visible_results` 4..12, `window_width` 480..1100, `max_results` 10..100, `backdrop`, `shell`, `toggle`) correspondem exatamente à documentação.
- **Testes isolados:** nenhum teste do workspace altera o Registro do Windows nem grava no perfil real do usuário.
- **Perfil de release e metadados:** `Cargo.toml` e `winfind-app/build.rs` seguem todas as diretrizes de `AGENTS.md` e `PLANO.md`.

---

## 7. Ordem Recomendada de Correção

1. **Segurança imediata (P0):** CRIT-01 (eliminar fallbacks elevados em `actions.rs`), CRIT-06 (tornar validação do `instalar.ps1` *fail-closed* com rollback), CRIT-05 (proteção para ações destrutivas), ALTO-14 (quoting/injeção em `actions.rs`) e ALTO-16 (`GlobalSize` no clipboard).
2. **Estabilidade e usabilidade crítica (P1):** CRIT-02 (reentrância `RefCell` + `WM_PAINT`), CRIT-03 (`AltGr` ABNT2), CRIT-04 (panic UTF-8 em `path_matches_segment`), ALTO-10 (`D2DERR_RECREATE_TARGET`), ALTO-11 (`regedit.exe`), ALTO-12 (`Win+Shift+S` no hook) e ALTO-28 (atalho Menu Iniciar + `MultipleInstances`).
3. **Motor NTFS e Fallback (P2):** ALTO-01 (`shortlist` vs `WinSxS`/`node_modules`), ALTO-02 (`HighUsn`), ALTO-03 (`FSCTL_CREATE_USN_JOURNAL`), ALTO-04 (`OVERLAPPED` manual-reset), ALTO-05/06 (corrida no reindex e `JournalReset`), ALTO-07/08/09 (subárvore, off-by-2 e exclusões no fallback).
4. **Provedores, Core e Polimento (P3):** ALTO-13 (`[terminal] shell`), ALTO-15 (`TaskbarCreated` UIPI), ALTO-17 (`WM_MOUSEWHEEL`), ALTO-18..27 (`apps.rs`, `calc.rs`, `winrun.rs`), ALTO-29..32 (corrida de status no startup, `frecency` com prefixo, `desinstalar.ps1` e escrita atômica).
