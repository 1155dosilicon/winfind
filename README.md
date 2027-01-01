<div align="center">

<img src="assets/winfind.svg" alt="" width="96">

# 🔍 winfind

**Launcher nativo para Windows 11 no estilo Spotlight + `Win+R`, com indexador direto na MFT do NTFS.**

Atualizado ao vivo pelo USN Journal, abertura em `< 15 ms`, calculadora inline e execução des-elevada — um único executável em Rust + Direct2D, sem `.NET` e sem Electron.

[![Rust](https://img.shields.io/badge/Rust-edi%C3%A7%C3%A3o_2024-orange?logo=rust)](https://www.rust-lang.org/pt-BR)
[![Plataforma](https://img.shields.io/badge/plataforma-Windows%2011%20x64-0078D6)](https://github.com/1155dosilicon/winfind)
[![UI](https://img.shields.io/badge/UI-Win32%20%2B%20Direct2D-1f6feb)](https://github.com/1155dosilicon/winfind)
[![Licença](https://img.shields.io/badge/licen%C3%A7a-No--OpenAI_1.0-22c55e)](LICENSE)
[![Release](https://img.shields.io/github/v/release/1155dosilicon/winfind?label=vers%C3%A3o&color=22c55e)](https://github.com/1155dosilicon/winfind/releases/latest)

[**⬇️ Baixar**](https://github.com/1155dosilicon/winfind/releases/latest) · [**⌨️ Atalhos**](#atalhos) · [**🔎 Prefixos**](#prefixos-da-barra-de-busca) · [**🚀 Instalação**](#instala%C3%A7%C3%A3o) · [**📝 Configuração**](#configura%C3%A7%C3%A3o)

<img src="docs/img/busca.png" alt="winfind — Busca instantânea em centenas de milhares de arquivos" width="640">

</div>

---

Feito para quem quer desativar o serviço Windows Search sem perder busca instantânea de arquivos e aplicativos:

- **Um único `winfind.exe` estático** (~1,5–3 MB), sem .NET, sem WebView, sem Electron, **zero DLLs extras**.
- Abertura instantânea (`< 15 ms`), latência por tecla `< 10 ms` em centenas de milhares de arquivos.
- RAM em idle `< 50 MB`, CPU ~0% (só reage a eventos do USN Journal).
- 100% offline, sem telemetria. Configuração e histórico ficam em `%LOCALAPPDATA%\winfind`.

<p align="center">
  <img src="docs/img/acoes.png" alt="winfind — Ações rápidas do sistema (:)" width="49%">
  <img src="docs/img/calc.png" alt="winfind — Calculadora inline (=)" width="49%">
</p>

## Atalhos

| Tecla | Ação |
| --- | --- |
| `Alt+Espaço` | Abre/fecha a janela (configurável em `[hotkey] toggle`) |
| `Enter` | Abre o item selecionado **des-elevado** |
| `Ctrl+Enter` | Abre a pasta no Explorer com o item selecionado |
| `Ctrl+Shift+Enter` | Executa **como Administrador** (única ação elevada, explícita) |
| `Ctrl+C` | Copia o caminho completo (ou o resultado da conta) |
| `Tab` | Autocompleta caminhos/`%VAR%` no estilo `Win+R` |
| `Esc` | Fecha a janela (também fecha ao perder o foco) |
| `↑` / `↓` / `PageUp` / `PageDown` | Navegação na lista de resultados |

Edição de texto completa: `Ctrl+A/C/X/V`, `Ctrl+Backspace`, `Ctrl+Setas`, `Home`/`End`, seleção com `Shift`.

## Prefixos da barra de busca

| Prefixo | Modo | Exemplo |
| --- | --- | --- |
| *(nenhum)* | Busca unificada: apps, arquivos, pastas, calculadora automática, ações do Windows, `Win+R` | `relatorio` |
| `>` | Executa o comando no terminal (shell de `[terminal] shell`) | `> ipconfig /all` |
| `:` | Filtra apenas ações do sistema | `: servicos` |
| `/` | Filtra apenas pastas | `/ projetos` |
| `=` | Força o modo calculadora | `= 1920/16*9` |

A calculadora aceita decimais, hex (`0xFF`), binário e porcentagem (`25% de 800`).
Ações do sistema aceitam PT-BR e EN: `servicos`/`services`, `gerenciador`/`taskmgr`,
`dispositivos`, `env`, `desligar`, `reiniciar`, `suspender`, `hibernar`, `bloquear`, `lixeira`
(ações destrutivas exigem confirmação em 2º `Enter`).

## Configuração

Arquivo: `%LOCALAPPDATA%\winfind\config.toml` (criado automaticamente no primeiro start, com comentários).
Também é possível abrir pelo ícone da bandeja → **Editar configuração (config.toml)**.
Depois de editar, feche e reabra o winfind (bandeja → **Sair** e reabra pelo atalho, ou reinicie a tarefa).

```toml
[hotkey]
# Atalho global (RegisterHotKey). Exemplos: "Alt+Space", "Ctrl+Space"
toggle = "Alt+Space"
# Hook leve (WH_KEYBOARD_LL) instalado apenas se algum destes estiver true
intercept_win_r = false   # true = Win+R abre o winfind
intercept_win_s = false   # true = Win+S abre o winfind

[appearance]
# "mica" (padrão) | "acrylic" | "solid"
backdrop = "mica"
max_visible_results = 9   # 4..12
window_width = 680        # 480..1100 (DIPs)
show_extensions = true

[search]
max_results = 30          # 10..100
# Vazio = indexa automaticamente todos os volumes NTFS fixos
index_volumes = []
excluded_dirs = ["$Recycle.Bin", "System Volume Information", "$WinREAgent", 'Windows\WinSxS']
deprioritized_dirs = ["node_modules", ".git", "target", 'AppData\Local\Temp', "Windows"]
fallback_dirs = ["C:\\Users\\<voce>\\Desktop", "C:\\Users\\<voce>\\Documents", "C:\\Users\\<voce>\\Downloads"]

[terminal]
# "powershell" (padrão) | "pwsh" | "cmd" | caminho completo
shell = "powershell"
```

`backdrop = "solid"` evita qualquer transparência (útil em GPU/RDP fraca).
Habilitar `intercept_win_r`/`intercept_win_s` só faz sentido depois de desativar o Windows Search,
para o `Win+R`/`Win+S` nativo não competir com o winfind.

## Instalação

### Baixar pronto (sem precisar do Rust)

1. Baixe `winfind-<versão>-windows-x86_64.zip` na [página de Releases](https://github.com/1155dosilicon/winfind/releases/latest) e extraia para qualquer pasta.
2. Dê dois cliques em **`Instalar.cmd`** (não precisa abrir como administrador — ele pede UAC uma única vez quando precisa).

> Se o Windows SmartScreen mostrar "O Windows protegeu o computador", clique em **Mais informações → Executar assim mesmo** (ou clique direito no `.zip` → **Propriedades** → marque **Desbloquear** antes de extrair).

### Pelo código-fonte (PowerShell normal)

```powershell
powershell -ExecutionPolicy Bypass -File scripts\instalar.ps1
```

O script localiza o `winfind.exe` ao lado dele (pacote da release) ou em
`target\release\winfind.exe`; se não existir — ou se passar `-Recompilar` — compila com
`cargo build --release` na raiz do projeto. Em seguida pede UAC **uma única vez** e:

1. encerra um `winfind` em execução;
2. instala `C:\Program Files\winfind\winfind.exe`;
3. valida (fail-closed) `winfind.exe --teste-usuario <temp>` conferindo que o nível de
   integridade dos programas abertos é **Médio** (`S-1-16-8192`, usuário padrão); se falhar,
   reverte tudo e aborta antes de registrar tarefas;
4. cria a Tarefa Agendada **`winfind`** (`AtLogOn`, `RunLevel Highest`, sem limite de tempo,
   roda na bateria, `MultipleInstances Parallel`, prioridade 4) — que inicia no logon **sem UAC** —
   e a tarefa sob demanda **`winfind-abrir`** (`--show`) para o atalho do Menu Iniciar;
5. inicia a tarefa.

Depois cria o atalho `winfind` no Menu Iniciar, que dispara
`schtasks.exe /run /tn "winfind-abrir"` (abre a janela ou foca a instância já ativa, sem UAC).
Também aceita `-Desinstalar` (com opcional `-ApagarDados`) para delegar ao desinstalador.

Requisitos: Windows 11 x86_64 com volumes NTFS. `config.toml` e `frecency.json` em
`%LOCALAPPDATA%\winfind` são **preservados** ao reinstalar.

## Desinstalação

Vá em **Configurações → Aplicativos → winfind → Desinstalar**, dê dois cliques em **`Desinstalar.cmd`** na pasta extraída, ou rode no PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\desinstalar.ps1
```

Remove a tarefa agendada, `C:\Program Files\winfind` e o atalho do Menu Iniciar,
mantendo `%LOCALAPPDATA%\winfind`. Para apagar também config e histórico:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\desinstalar.ps1 -ApagarDados
```

## Modelo de segurança

- O `winfind.exe` roda **elevado** (via Tarefa Agendada `HighestAvailable`), porque abrir
  `\\.\C:`, `\\.\D:` e ler a MFT exige administrador. O prompt UAC aparece **só na instalação**.
- **Tudo o que você abre pelo winfind é lançado des-elevado**: o processo filho é criado com o
  token primário duplicado do Explorer (`CreateProcessWithTokenW`), então roda com nível **Médio**.
  Isso vale para arquivos, pastas, URLs, comandos do `>` e apps. Em caso de falha na des-elevação,
  o winfind retorna erro e **nunca** cai em fallback elevado.
- A única exceção é `Ctrl+Shift+Enter` ("executar como Administrador"), que é uma escolha explícita sua.
- Sem admin (ou em volumes FAT32/exFAT e pendrives), o índice NTFS entra em **fallback**:
  varredura das `fallback_dirs` + `ReadDirectoryChangesW`, com aviso discreto na bandeja.
- Nenhuma ação aberta pelo winfind herda o privilégio da tarefa agendada.

## CLI e benchmarks

```powershell
winfind.exe                      # inicia normal (instância única); se já houver uma, foca a existente
winfind.exe --show               # inicia já com a janela visível
winfind.exe --bench-ntfs         # mede carga da MFT, RAM do índice e latência de busca reais
winfind.exe --bench-ntfs --synthetic   # mesmo benchmark com 500k entradas sintéticas (sem admin)
winfind.exe --teste-usuario C:\temp\saida.txt   # grava whoami /groups des-elevado (usado pelo instalador)
winfind.exe --help               # ajuda curta na linha de comando
```

O `--bench-ntfs` imprime, por volume, o número de entradas, a RAM usada e o tempo de carga,
além da latência de algumas queries. Sem administrador ele avisa e cai no fallback.

## Desativar o Windows Search (`WSearch`)

O serviço `WSearch` (Windows Search) é o que indexa arquivos/Outlook para a busca do Menu
Iniciar e da barra do Explorer e mantém a `Windows.edb`. Com o winfind instalado e indexando a MFT,
ele costuma ser desnecessário. Execute em **PowerShell como Administrador**:

```powershell
# opcional: conferir estado atual
Get-Service -Name WSearch | Format-Table Name, Status, StartType -AutoSize

# parar agora e impedir que volte no boot
Stop-Service -Name WSearch -Force
Set-Service  -Name WSearch -StartupType Disabled
```

Consequências esperadas: sem indexação de conteúdo do Outlook, a busca da barra do Explorer passa
a varrer as pastas (mais lenta) e o `Win+S` deixa de trazer resultados. A busca no Menu Iniciar
continua listando aplicativos; para arquivos, use o winfind.

### Reverter (restaurar o padrão)

```powershell
Set-Service  -Name WSearch -StartupType Automatic
# o padrão do Windows 11 é "Automático (Início atrasado)":
sc.exe config WSearch start= delayed-auto
Start-Service -Name WSearch
Get-Service -Name WSearch | Format-Table Name, Status, StartType -AutoSize
```

> Observação: no `sc.exe` é obrigatório o espaço após o sinal de igual (`start= delayed-auto`).
> Nenhuma dessas alterações é feita automaticamente pelos scripts do winfind.

## Compilando do zero

Toolchain offline (Anvil, `x86_64-pc-windows-gnullvm`), Rust `2024`:

```powershell
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release        # -> target\release\winfind.exe
```

Workspace: `winfind-core` (tipos, config, fuzzy, frecency) · `winfind-ntfs` (MFT + USN Journal,
arena compacta, fallback) · `winfind-providers` (apps, calc, winrun, system) ·
`winfind-win` (UI Win32 + Direct2D/DirectWrite + DWM, hotkey/hook, bandeja, des-elevação, ícones) ·
`winfind-app` (binário e wiring de threads).

## Problemas comuns

| Sintoma | Causa provável / solução |
| --- | --- |
| Atalho do Menu Iniciar não abre nada | Tarefa agendada removida: rode `scripts\instalar.ps1` de novo |
| `Alt+Espaço` não responde | Outro app capturou o atalho; troque `[hotkey] toggle` no `config.toml` |
| Bandeja mostra "Fallback" | Sem admin ou volume não-NTFS; confira privilégios da tarefa `winfind` |
| `Win+R`/`Win+S` abrem o nativo | `intercept_win_r`/`intercept_win_s` estão `false` no `config.toml` |
| Janela sem transparência | GPU/RDP sem suporte a Mica; use `backdrop = "solid"` |

## Estado do desenvolvimento

V1 completa: índice NTFS (MFT + USN Journal com fallback automático), UI/overlay Direct2D +
DirectWrite + DWM (Mica/Acrylic/Sólido, HiDPI), hotkey global + hook opcional `Win+R`/`Win+S`,
bandeja, instância única, des-elevação validada, fuzzy matcher ótimo + *frecency*, calculadora
inline, ações rápidas do sistema, provedor de aplicativos (Menu Iniciar/`.lnk` + `App Paths` +
`PATH`), modo `Win+R` com autocompletar (`Tab`) e scripts de instalação/desinstalação.

## Licença

[No-OpenAI Source-Available License 1.0](LICENSE): licença de protesto, *source-available*, sem direitos para a OpenAI nem para uso com os modelos dela ([sobre](https://github.com/1155dosilicon/no-openai-license)). Versões publicadas antes desta mudança continuam sob a licença anterior.
