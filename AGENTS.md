# AGENTS.md — `winfind`

Regras de engenharia e arquitetura do workspace `D:\winfind`. Todo agente (principal ou Siliconflower via MCP) deve seguir este documento estritamente.

## 1. Ambiente e Toolchain (Obrigatório)

- **SO alvo:** Windows 11 x86_64 (`x86_64-pc-windows-gnullvm`, UCRT, binário estático único).
- **Toolchain:** Anvil offline (`cargo`, `rustc`, `clippy`, `rustfmt`, `clang`). **Nunca** invoque `rustup`, `winget`, `choco` ou tente instalar MSVC.
- **Dependências:** Usar somente crates já presentes no cache offline do Anvil declaradas no `[workspace.dependencies]` da raiz. Não adicionar dependências novas sem aprovação explícita do agente principal.
- **Edição:** Rust `2024` (`edition = "2024"`).
- **Lint obrigatório:** `[workspace.lints.clippy] undocumented_unsafe_blocks = "warn"`. Todo bloco `unsafe` deve ter um comentário `// SAFETY: ...` explicando a invariante exata.
- **Validação antes de concluir qualquer tarefa:**
  - `cargo fmt --all`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`

## 2. Arquitetura do Workspace

```text
D:\winfind\
├── Cargo.toml                  # Workspace Cargo e profile release
├── AGENTS.md                   # Este documento
├── PLANO.md                    # Plano funcional e etapas
├── scripts/
│   ├── instalar.ps1            # Tarefa Agendada (HighestAvailable, sem UAC) + atalho
│   └── desinstalar.ps1         # Remoção limpa da tarefa, binário e atalho
└── crates/
    ├── winfind-core/           # Tipos, traits, parser de query, config, fuzzy matcher, frecency
    ├── winfind-ntfs/           # Índice NTFS (MFT + USN Journal), arena compacta, fallback
    ├── winfind-providers/      # Provedores: apps, calc, winrun, system
    ├── winfind-win/            # UI Win32 + Direct2D/DirectWrite + DWM, hotkey/hook, tray, des-elevação, ícones
    └── winfind-app/            # Binário winfind.exe, wiring de threads, CLI (--bench-ntfs, --teste-usuario)
```

## 3. Fronteiras de Responsabilidade

### Núcleo Crítico (Agente Principal)
- Contratos públicos em `winfind-core` (`model.rs`, `provider.rs`, `cancel.rs`, `query.rs`, `config.rs`, `error.rs`).
- Todo código de `crates/winfind-ntfs/` (FFI de volume NTFS, `FSCTL_ENUM_USN_DATA`, `FSCTL_READ_USN_JOURNAL`, arena compacta).
- Todo código de `crates/winfind-win/` (janela overlay, Direct2D/DirectWrite, DWM, hotkey/hook global, tray, des-elevação via token duplicado do Explorer com `CreateProcessWithTokenW`, ícones assíncronos).
- Wiring de threads e CLI em `crates/winfind-app/`.

### Módulos Delegáveis (Siliconflower via MCP)
O Siliconflower deve editar **somente os arquivos listados explicitamente em cada tarefa** e **nunca** alterar:
- Assinaturas públicas existentes de `model.rs`, `provider.rs`, `cancel.rs`, `query.rs`, `config.rs` (a menos que pedido explicitamente).
- Qualquer arquivo dentro de `crates/winfind-ntfs/`, `crates/winfind-win/` ou `crates/winfind-app/`.

## 4. Regras de Qualidade e Performance

- **Sem `panic!` em entrada do usuário:** toda entrada arbitrária (query, expressão matemática, `.lnk` corrompido, config malformada) deve retornar `Option` ou `Result`.
- **Cancelamento cooperativo:** provedores potencialmente lentos devem checar `cancel.is_cancelled()` periodicamente.
- **Segurança de privilégios:** o executável pode rodar elevado para acesso MFT; nenhuma ação aberta pelo usuário pode herdar privilégio elevado (exceto ação explícita "Executar como Administrador").
- **Testes isolados:** testes de filesystem usam exclusivamente `tempfile::tempdir()`; nunca ler/gravar no perfil real do usuário nem alterar o Registro do Windows em testes.
- **Idioma da UI e mensagens ao usuário:** Português do Brasil (ex.: rótulos de ações do sistema aceitam termos em PT-BR e EN como `"servicos"`/`"services"`, `"gerenciador"`/`"taskmgr"`).
