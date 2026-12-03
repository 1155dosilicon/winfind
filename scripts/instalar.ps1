<#
  Instala o winfind (launcher nativo com índice NTFS), compilando se precisar.

  Uso (PowerShell normal, NÃO precisa abrir como administrador):
      powershell -ExecutionPolicy Bypass -File scripts\instalar.ps1

  Opções:
      -Recompilar     ignora exe existente e roda cargo build --release
      -Desinstalar    delega a remoção para scripts\desinstalar.ps1
      -ApagarDados    usado com -Desinstalar para também apagar %LOCALAPPDATA%\winfind

  O que faz:
    1. Usa o winfind.exe que vem ao lado do script (pacote da release) ou
       ..\target\release\winfind.exe; sem nenhum dos dois, compila
       (cargo build --release na raiz do projeto).
    2. Pede permissão de administrador (UAC) uma única vez e:
         - encerra um winfind em execução
         - instala C:\Program Files\winfind\winfind.exe (um arquivo só)
         - valida (fail-closed) que o que o winfind abre roda como usuário normal (nível Médio)
           ANTES de registrar as tarefas agendadas (fazendo rollback se falhar)
         - cria a Tarefa Agendada "winfind" (logon, RunLevel Highest, MultipleInstances Parallel)
           e "winfind-abrir" (sob demanda com --show para o atalho do Menu Iniciar)
         - inicia o winfind
    3. Cria o atalho "winfind" no Menu Iniciar.

  Config e histórico ficam em %LOCALAPPDATA%\winfind (config.toml, frecency.json)
  e NÃO são apagados ao reinstalar.
  Desinstalar: powershell -ExecutionPolicy Bypass -File scripts\desinstalar.ps1
#>
#Requires -Version 5.1
param(
    [string]$Exe,          # uso interno: winfind.exe já compilado (etapa de administrador)
    [string]$Usuario,      # uso interno
    [string]$Log,          # uso interno
    [string]$Teste,        # uso interno: arquivo de teste acessível ao usuário padrão
    [switch]$Desinstalar,
    [switch]$ApagarDados,
    [switch]$Recompilar
)

$ErrorActionPreference = 'Stop'

$Destino = Join-Path $env:ProgramFiles 'winfind'
$Publisher = '1155dosilicon'
$ChaveUninstall = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\1155dosilicon.winfind'
$Tarefa = 'winfind'
$TarefaAbrir = 'winfind-abrir'
$Aqui = $PSScriptRoot
$Raiz = Split-Path -Parent $Aqui
$Dados = Join-Path $env:LOCALAPPDATA 'winfind'
$ehAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)

function Write-InstallLog {
    param([string]$Mensagem)
    Write-Output $Mensagem
    if ($Log) {
        Add-Content -LiteralPath $Log -Value $Mensagem -Encoding UTF8
    }
}

# ------------------------------------------------------------ desinstalação (delega)
if ($Desinstalar -and -not $Exe) {
    $desinstalador = Join-Path $Aqui 'desinstalar.ps1'
    if (-not (Test-Path -LiteralPath $desinstalador)) {
        throw "desinstalar.ps1 não encontrado em $Aqui"
    }
    & $desinstalador -ApagarDados:$ApagarDados
    return
}

# ------------------------------------------------------------ etapa de administrador
if ($ehAdmin -and $Exe) {
    if (-not $Usuario) { $Usuario = "$env:USERDOMAIN\$env:USERNAME" }
    $testePath = if ($Teste) { $Teste } else { Join-Path $env:TEMP 'winfind_teste_usuario.txt' }
    $copiado = $false
    $tarefasRegistradas = $false
    try {
        Get-Process winfind -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 1

        # reinstala somente a pasta do programa; %LOCALAPPDATA%\winfind é preservado
        if (Test-Path -LiteralPath $Destino) {
            Remove-Item -LiteralPath $Destino -Recurse -Force
        }
        New-Item -ItemType Directory -Force -Path $Destino | Out-Null
        $exeFinal = Join-Path $Destino 'winfind.exe'
        Copy-Item -LiteralPath $Exe -Destination $exeFinal -Force
        $desinstOrigem = Join-Path $Aqui 'desinstalar.ps1'
        $desinstFinal = Join-Path $Destino 'desinstalar.ps1'
        if (Test-Path -LiteralPath $desinstOrigem) {
            Copy-Item -LiteralPath $desinstOrigem -Destination $desinstFinal -Force
        }
        $copiado = $true
        Write-InstallLog "Copiado para $Destino"

        # Validação fail-closed da des-elevação ANTES de registrar qualquer tarefa agendada:
        # exige ExitCode 0, arquivo não vazio, ausência de ERRO_DESELEVACAO/SID elevado e
        # presença explícita do nível de integridade Médio (S-1-16-8192).
        $nivelOk = $false
        Remove-Item -LiteralPath $testePath -Force -ErrorAction SilentlyContinue
        $pTeste = Start-Process -FilePath $exeFinal -ArgumentList @('--teste-usuario', "`"$testePath`"") -Wait -PassThru
        if ($pTeste.ExitCode -ne 0) {
            Write-InstallLog "ERRO: --teste-usuario encerrou com código $($pTeste.ExitCode)."
        } elseif (-not (Test-Path -LiteralPath $testePath)) {
            Write-InstallLog "ERRO: teste de des-elevação não gerou resultado em $testePath."
        } else {
            $linhas = @(Get-Content -LiteralPath $testePath -ErrorAction SilentlyContinue)
            $linhaErro = $linhas | Where-Object { $_ -match '^ERRO_DESELEVACAO:' } | Select-Object -First 1
            $linhaSid = $linhas | Where-Object { $_ -match '\bS-1-16-\d+\b' } | Select-Object -First 1
            if ($linhaErro) {
                Write-InstallLog $linhaErro
            } elseif (-not $linhaSid) {
                Write-InstallLog 'ERRO: não foi possível ler o nível de integridade (whoami /groups).'
            } else {
                $nivel = ($linhaSid -replace '\s{2,}.*$', '').Trim()
                Write-InstallLog "Programas abertos pelo winfind rodam com: $nivel"
                if ($linhaSid -match '\bS-1-16-8192\b' -and $linhaSid -notmatch '\bS-1-16-(12288|16384|20480)\b') {
                    Write-InstallLog 'OK: nível de integridade Médio (usuário padrão, não administrador).'
                    $nivelOk = $true
                } else {
                    Write-InstallLog "ERRO: nível de integridade inválido ou elevado ($nivel). Instalação abortada."
                }
            }
        }
        Remove-Item -LiteralPath $testePath -Force -ErrorAction SilentlyContinue

        if (-not $nivelOk) {
            throw 'Des-elevação não validada (exige S-1-16-8192). Instalação revertida.'
        }

        Stop-ScheduledTask -TaskName $Tarefa -ErrorAction SilentlyContinue
        Stop-ScheduledTask -TaskName $TarefaAbrir -ErrorAction SilentlyContinue

        $princ = New-ScheduledTaskPrincipal -UserId $Usuario -LogonType Interactive -RunLevel Highest
        # sem limite de tempo, roda na bateria, prioridade normal (4) —
        # MultipleInstances Parallel permite ao Named Mutex do winfind acordar/focar a janela existente
        $conf = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) `
                    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
                    -MultipleInstances Parallel -Priority 4

        $acaoLogon = New-ScheduledTaskAction -Execute $exeFinal -WorkingDirectory $Destino
        $gat = New-ScheduledTaskTrigger -AtLogOn -User $Usuario
        Register-ScheduledTask -TaskName $Tarefa -Action $acaoLogon -Trigger $gat `
            -Principal $princ -Settings $conf -Force `
            -Description 'winfind - launcher (Spotlight + Win+R) com indice NTFS' | Out-Null

        # Tarefa sob demanda usada pelo atalho do Menu Iniciar (abre com --show ou foca a instância ativa)
        $acaoAbrir = New-ScheduledTaskAction -Execute $exeFinal -Argument '--show' -WorkingDirectory $Destino
        Register-ScheduledTask -TaskName $TarefaAbrir -Action $acaoAbrir `
            -Principal $princ -Settings $conf -Force `
            -Description 'winfind - abrir janela sob demanda pelo Menu Iniciar' | Out-Null

        $tarefasRegistradas = $true
        Write-InstallLog 'Tarefas agendadas criadas'

        # Registro em Programas e Recursos / Aplicativos Instalados (HKLM)
        $versao = (Get-Item -LiteralPath $exeFinal).VersionInfo.ProductVersion
        $tamanhoKb = [int]((Get-ChildItem -LiteralPath $Destino -File -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum / 1KB)
        $cmdDesinst = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$desinstFinal`""
        New-Item -Path $ChaveUninstall -Force | Out-Null
        Set-ItemProperty -Path $ChaveUninstall -Name 'DisplayName' -Value 'winfind'
        if ($versao) { Set-ItemProperty -Path $ChaveUninstall -Name 'DisplayVersion' -Value $versao }
        Set-ItemProperty -Path $ChaveUninstall -Name 'Publisher' -Value $Publisher
        Set-ItemProperty -Path $ChaveUninstall -Name 'DisplayIcon' -Value "`"$exeFinal`",0"
        Set-ItemProperty -Path $ChaveUninstall -Name 'InstallLocation' -Value $Destino
        Set-ItemProperty -Path $ChaveUninstall -Name 'UninstallString' -Value $cmdDesinst
        Set-ItemProperty -Path $ChaveUninstall -Name 'QuietUninstallString' -Value $cmdDesinst
        Set-ItemProperty -Path $ChaveUninstall -Name 'EstimatedSize' -Type DWord -Value $tamanhoKb
        Set-ItemProperty -Path $ChaveUninstall -Name 'NoModify' -Type DWord -Value 1
        Set-ItemProperty -Path $ChaveUninstall -Name 'NoRepair' -Type DWord -Value 1
        Write-InstallLog "Registrado em Programas e Recursos ($Publisher)"

        try {
            Start-ScheduledTask -TaskName $Tarefa
            Write-InstallLog 'winfind iniciado'
        } catch {
            Write-InstallLog "AVISO: não foi possível iniciar a tarefa agora ($_). Use o atalho do Menu Iniciar."
        }
        Write-InstallLog 'INSTALADO'
    } catch {
        Write-InstallLog "ERRO: $_"
        # Rollback completo para nunca deixar binário ou tarefa elevada rejeitada no sistema.
        if ($tarefasRegistradas) {
            Stop-ScheduledTask -TaskName $Tarefa -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $Tarefa -Confirm:$false -ErrorAction SilentlyContinue
            Stop-ScheduledTask -TaskName $TarefaAbrir -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $TarefaAbrir -Confirm:$false -ErrorAction SilentlyContinue
        }
        if (Test-Path -LiteralPath $ChaveUninstall) {
            Remove-Item -LiteralPath $ChaveUninstall -Recurse -Force -ErrorAction SilentlyContinue
        }
        if ($copiado -and (Test-Path -LiteralPath $Destino)) {
            Get-Process winfind -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath $Destino -Recurse -Force -ErrorAction SilentlyContinue
        }
        Remove-Item -LiteralPath $testePath -Force -ErrorAction SilentlyContinue
        exit 1
    }
    return
}

# ------------------------------------------------------------ etapa de usuário
$logAdmin = Join-Path $env:TEMP 'winfind_instalar.log'
$testeUsuario = Join-Path $env:TEMP 'winfind_teste_usuario.txt'
$usuarioAtual = "$env:USERDOMAIN\$env:USERNAME"
$atalhoMenu = Join-Path ([Environment]::GetFolderPath('Programs')) 'winfind.lnk'
$atalhoInicio = Join-Path ([Environment]::GetFolderPath('Startup')) 'winfind.lnk'

# pacote da release: o winfind.exe já vem pronto ao lado deste script
$pronto = Join-Path $Aqui 'winfind.exe'
$compilado = if ($Raiz) { Join-Path $Raiz 'target\release\winfind.exe' } else { $null }
# cópia fora da pasta do projeto para a etapa de administrador (limpa no finally)
$build = Join-Path $env:TEMP 'winfind_build'
New-Item -ItemType Directory -Force -Path $build | Out-Null
$exeTemp = Join-Path $build 'winfind.exe'

try {
    if (-not $Recompilar -and (Test-Path -LiteralPath $pronto)) {
        Write-Output 'Usando o winfind.exe que veio junto com o script.'
        Copy-Item -LiteralPath $pronto -Destination $exeTemp -Force
    } elseif (-not $Recompilar -and $compilado -and (Test-Path -LiteralPath $compilado)) {
        Write-Output 'Usando winfind.exe já compilado em target\release.'
        Copy-Item -LiteralPath $compilado -Destination $exeTemp -Force
    } else {
        if (-not $Raiz -or -not (Test-Path -LiteralPath (Join-Path $Raiz 'Cargo.toml'))) {
            throw "winfind.exe não encontrado ao lado do script nem em target\release (e não há Cargo.toml na pasta pai de $Aqui)."
        }
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            throw 'cargo não encontrado no PATH. Use o pacote da release (winfind.exe ao lado do script) ou abra o shell do Anvil.'
        }
        Write-Output 'Compilando winfind.exe (cargo build --release)...'
        # o cargo escreve o progresso no stderr: no PowerShell 5.1 isso viraria
        # "erro", então o log vai para um arquivo e só o resultado é conferido
        $logBuild = Join-Path $env:TEMP 'winfind_build.log'
        $p = Start-Process cargo -NoNewWindow -Wait -PassThru -WorkingDirectory $Raiz `
                -RedirectStandardError $logBuild -ArgumentList @('build', '--release')
        if ($p.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $compilado)) {
            if (Test-Path -LiteralPath $logBuild) { Get-Content -LiteralPath $logBuild -Tail 20 }
            throw "Falha ao compilar (log: $logBuild)"
        }
        Copy-Item -LiteralPath $compilado -Destination $exeTemp -Force
    }
    Write-Output ('winfind.exe pronto ({0:N1} MB).' -f ((Get-Item -LiteralPath $exeTemp).Length / 1MB))

    Remove-Item -LiteralPath $logAdmin -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $testeUsuario -Force -ErrorAction SilentlyContinue

    Write-Output 'Instalando (vai pedir permissão de administrador)...'
    try {
        $pAdmin = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList @(
            '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
            '-Exe', "`"$exeTemp`"", '-Usuario', "`"$usuarioAtual`"",
            '-Log', "`"$logAdmin`"", '-Teste', "`"$testeUsuario`"")
    } catch {
        throw "Instalação cancelada ou permissão de administrador negada: $_"
    }
    if (Test-Path -LiteralPath $logAdmin) {
        Get-Content -LiteralPath $logAdmin -Encoding UTF8
    }
    if ($pAdmin.ExitCode -ne 0) {
        throw "Etapa de administrador falhou (código $($pAdmin.ExitCode)). Veja o log em $logAdmin"
    }

    # atalho do Menu Iniciar dispara a tarefa sob demanda (abre com --show ou foca a janela existente sem UAC)
    $ws = New-Object -ComObject WScript.Shell
    $lnk = $ws.CreateShortcut($atalhoMenu)
    $lnk.TargetPath = Join-Path $env:SystemRoot 'System32\schtasks.exe'
    $lnk.Arguments = "/run /tn `"$TarefaAbrir`""
    $lnk.IconLocation = "$Destino\winfind.exe,0"
    $lnk.WindowStyle = 7          # minimizado (não pisca janela)
    $lnk.Description = 'winfind - launcher (Spotlight + Win+R)'
    $lnk.Save()
    # a tarefa agendada já inicia no logon: o atalho antigo da Inicialização sai
    Remove-Item -LiteralPath $atalhoInicio -Force -ErrorAction SilentlyContinue
    Write-Output 'Atalho do Menu Iniciar atualizado.'

    if (Test-Path -LiteralPath $Dados) {
        Write-Output "Configuração e histórico preservados em $Dados"
    }
    Write-Output 'Pronto. Abra com Alt+Espaço ou pelo atalho "winfind" do Menu Iniciar.'
} finally {
    Remove-Item -LiteralPath $build -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $testeUsuario -Force -ErrorAction SilentlyContinue
}
