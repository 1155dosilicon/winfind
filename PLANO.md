# Plano de Projeto — `winfind`

> **Instrução para o agente nesta nova conversa:**
> Vamos construir do zero o **`winfind`**, um launcher nativo ultraleve para Windows x86_64 estilo **macOS Spotlight + `Win+R`** com indexação NTFS direta (MFT + USN Journal), permitindo desativar o serviço Windows Search (`WSearch`) definitivamente.
>
> **Antes de começar a codar:**
> 1. Leia as skills `anvil-toolkit` e `rust-systems` e use o MCP do `anvil` (`rust_cargo`, `lsp_*`, `run_program`) — **nunca** tente instalar MSVC/rustup/winget.
> 2. Confirme apenas o **atalho padrão** (`Alt+Espaço` vs interceptar `Win+R`) caso o usuário não tenha informado na abertura da conversa, e já parta para a Etapa 0.
> 3. Inspecione `D:\roleta\src\windows\acoes.rs`, `D:\roleta\src\windows\hook.rs`, `D:\roleta\Cargo.toml` e `D:\roleta\instalar.ps1` para reaproveitar os padrões já validados nesta máquina (Windows 11 IoT Enterprise LTSC).

---

## 1. Contexto do Ambiente e Filosofia

- **Pasta do projeto:** `D:\winfind`
- **SO alvo:** Windows 11 IoT Enterprise LTSC (x86_64), sistema modificado/enxuto sem bloatware.
- **Toolchain:** Anvil (`x86_64-pc-windows-gnullvm`, Rust 1.100+, Clang/LLVM, binário único estático, zero DLLs extras).
- **Estilo dos projetos em `D:\`:** um único `.exe` nativo (`winfind.exe`, ~1,5–3 MB), zero dependências em runtime (.NET/WebView/Electron), 100% offline, abertura instantânea, consumo mínimo de RAM e CPU ~0% em idle.
- **Lint obrigatório:** `[lints.clippy] undocumented_unsafe_blocks = "warn"` — todo bloco `unsafe` deve ter comentário `// SAFETY: ...`.

---

## 2. Estratégia Híbrida de Execução (Agente Principal + Siliconflower via MCP)

Use o MCP do `siliconflower` (`ask`) para delegar módulos bem delimitados e economizar custo, **mantendo a arquitetura e o núcleo crítico sob seu controle direto** (você tem liberdade para escolher/ajustar `model` e `reasoning` no `ask` conforme a complexidade de cada tarefa):

- **Agente Principal (Arquiteto, Núcleo Crítico e Revisor):**
  - Cria o workspace Cargo, os contratos/traits em `winfind-core` e um `AGENTS.md` claro na raiz do projeto.
  - Implementa todas as partes críticas de baixo nível: **NTFS MFT + USN Journal**, **janela Win32 + Direct2D/DirectWrite + DWM**, **hotkey/hook global**, **execução des-elevada**, **threading/cancelamento** e **cache assíncrono de ícones**.
  - Revisa todas as entregas do Siliconflower (`cargo test`, `cargo clippy`, revisão de `unsafe` e performance).
- **Siliconflower (via MCP `ask` — Construtor de módulos isolados):**
  - Recebe sempre: `cwd = "D:\\winfind"`, contrato já compilando (traits/structs), escopo restrito aos arquivos daquele módulo e critérios de testes.
  - Nunca altera a arquitetura core, FFI de NTFS ou loop Win32.
  - Fica responsável por: fuzzy matcher + *frecency*, provedores (`apps`, `calc`, `winrun`, `system`), config/serialização, scripts de instalação e testes unitários.

---

## 3. Especificação Funcional (V1)

### Ativação e Janela
- Atalho global padrão: `Alt+Espaço` (`RegisterHotKey`), com opção no arquivo de configuração para interceptar `Win+R` ou `Win+S` via `WH_KEYBOARD_LL` (hook só é instalado se habilitado).
- Janela flutuante centralizada no monitor onde está o cursor, sem barra de título, cantos arredondados e Mica/Acrylic opcional via DWM (com fallback sólido limpo), texto nítido com suporte completo a HiDPI.
- Instância única via Named Mutex; se iniciado novamente, exibe/foca a janela existente. Fecha automaticamente ao perder foco ou apertar `Esc`.
- Ícone discreto na bandeja (abrir, reindexar, editar config, status do índice NTFS, sair).

### Busca Unificada (Spotlight) + Modo `Win+R`
- **Sem prefixo (busca unificada):**
  - **Apps:** Menu Iniciar (usuário + comum), `App Paths` no Registro e executáveis no `PATH`.
  - **Arquivos e Pastas:** todos os volumes NTFS locais indexados via MFT + atualizados ao vivo via USN Journal.
  - **Calculadora inline:** ao detectar expressão válida (`1920/16*9`, `0xFF`, `25% de 800`, etc.), exibe o resultado no topo; `Enter` copia o resultado.
  - **Ações rápidas do Windows:** comandos úteis (`servicos`, `gerenciador`, `dispositivos`, `env`, `desligar`, `reiniciar`, `suspender`, `bloquear`, `lixeira`).
  - **Ranking inteligente (*frecency*):** combina pontuação de fuzzy match + tipo do item + frequência/recência de uso por query (salvo localmente em `%LOCALAPPDATA%\winfind\`).
- **Modo `Win+R` nativo:**
  - Reconhece caminhos diretos (`D:\anvil-ai`, `%APPDATA%`, `\\rede`), URLs/URIs, `.msc`/`.cpl` e comandos no `PATH`.
  - `Tab` autocompleta diretórios no campo de busca.
- **Prefixos opcionais:**
  - `>` executa comando no terminal (PowerShell / cmd / ferramentas do `posixbox`).
  - `:` filtra somente ações do sistema.
  - `/` filtra somente pastas.
  - `=` força modo calculadora.

### Atalhos de Ação no Item Selecionado
- `Enter`: abre/executa (sempre **des-elevado**).
- `Ctrl+Enter`: abre a pasta no Explorer selecionando o item (`explorer /select,` ou `SHOpenFolderAndSelectItems`).
- `Ctrl+Shift+Enter`: executa como Administrador.
- `Ctrl+C`: copia o caminho completo (ou resultado da conta).
- `↑` / `↓` / `PageUp` / `PageDown`: navegação na lista (máx. 8–10 itens visíveis).

### Privilégios e Segurança (Padrão 1 binário — igual `roleta`)
- O binário roda elevado via **Tarefa Agendada** (`HighestAvailable`, sem prompt UAC no login) para abrir handles de volume NTFS (`\\.\C:`, `\\.\D:`) e abrir sobre janelas elevadas.
- **Regra de segurança obrigatória:** todo arquivo/programa aberto pelo usuário (exceto `Ctrl+Shift+Enter`) é lançado **des-elevado** usando o token do Explorer (mesmo padrão validado em `D:\roleta\src\windows\acoes.rs`).
- **Fallback automático:** se executado sem privilégio de admin (ou para volumes não-NTFS como pendrives FAT32/exFAT), cai para varredura de diretórios configurados + `ReadDirectoryChangesW`, mostrando aviso discreto no tooltip da bandeja.

### Fora da V1 (deixar arquitetura pronta para V2)
- Painel de preview lateral (imagens/texto/Markdown).
- Busca dentro do conteúdo de arquivos.

---

## 4. Arquitetura do Workspace Cargo

Usar `edition = "2024"`, `windows-sys = "0.61.2"` (já no cache offline do Anvil) e `[profile.release]` com `opt-level = 3`, `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`.

```text
D:\winfind\
├── Cargo.toml                  # workspace
├── AGENTS.md                   # regras rígidas para principal e Siliconflower
├── PLANO.md                    # este plano
├── scripts/
│   ├── instalar.ps1            # cria Tarefa Agendada sem UAC + atalho
│   └── desinstalar.ps1
└── crates/
    ├── winfind-core/           # tipos, traits, config, fuzzy matcher, frecency
    ├── winfind-ntfs/           # MFT reader, USN Journal watcher, arena compacta, fallback
    ├── winfind-providers/      # apps, calc, winrun, system
    ├── winfind-win/            # janela D2D/DWrite/DWM, hotkey/hook, tray, de-elevation, ícones
    └── winfind-app/            # binário final (winfind.exe), wiring de threads, CLI (--bench-ntfs, etc.)
```

### Contratos Chave (`winfind-core`)
- `SearchItem { id, title, subtitle, kind, score, action, icon_key }`
- `Provider` trait: `fn name(&self) -> &str; fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>);`
- `CancelToken`: wrapper leve em cima de `Arc<AtomicU64>` (generation counter); toda busca checa `cancel.is_cancelled()` periodicamente para abortar em <1 ms quando o usuário digita a próxima letra.

### Estrutura Compacta do Índice NTFS (`winfind-ntfs`)
- **Arena única de nomes** (`Vec<u8>` em UTF-8 + versão lowercase ou folding ASCII/Unicode pré-calculado) para evitar milhões de `String` alocadas no heap.
- **Tabela compacta de entradas:** `{ file_ref: u64, parent_ref: u64, name_offset: u32, name_len: u16, volume_idx: u8, flags: u8 }`.
- **Reconstrução lazy de caminho:** só monta o caminho completo (`C:\...\arquivo.ext`) para os **top-K candidatos** que passam no filtro do nome — economiza centenas de MB de RAM.
- Exclusões configuráveis (ex: `$Recycle.Bin`, `System Volume Information`, `.git\objects`, `node_modules` se desejado, ou manter tudo com penalidade de ranking para pastas de sistema/cache).

### Modelo de Threading e Metas de Performance
1. **UI Thread (Win32 Message Loop):** zero I/O, zero lock pesado; só renderiza o snapshot atual dos top-K resultados.
2. **Search Worker Thread:** escuta mudanças de `query_gen`, roda provedores instantâneos + varredura do índice NTFS com cancelamento cooperativo, posta `WM_APP_RESULTS` na UI.
3. **NTFS Indexer / USN Watcher Thread:** carrega MFT em background ao iniciar (launcher já responde Apps/Calc/Win+R mesmo durante os 1–2 s iniciais), depois bloqueia em `FSCTL_READ_USN_JOURNAL` aplicando atualizações incrementais.
4. **Icon Loader Thread:** resolve ícones (`SHGetFileInfoW`) assincronamente com cache LRU e dispara repaint.

**Metas não-negociáveis:**
- Abertura da janela: **< 15 ms**
- Latência por tecla em 500k arquivos: **< 10 ms**
- RAM em idle (com ~500k arquivos): **< 50 MB**
- CPU em idle: **~0%**
- Binário release: **< 3 MB**, zero DLLs externas

---

## 5. Plano de Execução por Etapas

### Etapa 0 — Fundação e Contratos (Agente Principal)
- Confirmar atalho padrão (`Alt+Espaço` vs `Win+R`) se ainda não definido.
- Inspecionar `D:\roleta` para reaproveitar padrões de elevação/des-elevação e hook.
- Criar workspace Cargo em `D:\winfind`, `AGENTS.md` e `crates/winfind-core` com todos os tipos, traits (`Provider`, `Action`, `CancelToken`) e `Config` compilando.

### Etapa 1 — Janela Nativa + Hotkey + Des-elevação (Agente Principal)
- Implementar `winfind-win`: janela overlay Win32 + Direct2D/DirectWrite + DWM (cantos arredondados, dark mode, Mica/Acrylic), input de texto completo (cursor, seleção, Ctrl+Backspace, colar), hotkey global, tray icon, single-instance mutex e execução des-elevada (referência: `D:\roleta\src\windows\acoes.rs`).
- Ligar em `winfind-app` com resultados mockados e validar abertura instantânea e foco.

### Etapa 2 — Motor NTFS MFT + USN Journal (Agente Principal)
- Implementar `winfind-ntfs`: detecção de volumes NTFS locais, leitura via `FSCTL_ENUM_USN_DATA`, armazenamento em arena compacta, reconstrução lazy de caminho, busca rápida com `CancelToken`, listener em tempo real via `FSCTL_READ_USN_JOURNAL` e fallback sem admin.
- Criar subcomando `--bench-ntfs` para medir tempo de carga inicial, consumo de RAM e latência de busca nos volumes reais `C:\` e `D:\`.

### Etapa 3 — Provedores e Ranking (Delegar ao Siliconflower via MCP + Revisão do Principal)
Delegar em tarefas independentes, revisando cada entrega (`cargo test` + `cargo clippy`):
- **Tarefa SF-1 (`winfind-core`):** Fuzzy matcher (estilo Sublime/fzf com bônus em início de palavra, camelCase, separadores e nome exato) + persistência de *frecency* + bateria de testes unitários.
- **Tarefa SF-2 (`winfind-providers`):** `calc.rs` (parser recursivo seguro, hex/bin/dec, porcentagens, unidades) + `system.rs` (ações rápidas do Windows) + testes.
- **Tarefa SF-3 (`winfind-providers`):** `apps.rs` (Menu Iniciar, parser leve de `.lnk`, `App Paths`, `PATH`) + `winrun.rs` (expansão `%VAR%`, caminhos diretos, autocompletar diretórios, prefixo `>`) + testes.
- **Tarefa SF-4 (empacotamento):** `scripts/instalar.ps1`, `scripts/desinstalar.ps1` (Tarefa Agendada sem UAC, padrão `roleta`) e `README.md`.

### Etapa 4 — Integração Final, Polimento e Validação (Agente Principal)
- Integrar todos os provedores + índice NTFS + cache assíncrono de ícones na UI.
- Rodar `cargo clippy`, `cargo test`, `cargo build --release` via Anvil MCP.
- Validar com o usuário na máquina real: abertura sobre janelas elevadas, lançamento des-elevado de apps, criação/renomeação de arquivo refletida em tempo real via USN Journal, consumo de RAM/CPU.
- Fornecer comandos seguros para desativar o serviço `WSearch` (Windows Search) e como reverter caso um dia precise.
