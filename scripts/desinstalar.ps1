<#
  Desinstala o winfind.

  Uso (PowerShell normal, NÃO precisa abrir como administrador):
      powershell -ExecutionPolicy Bypass -File scripts\desinstalar.ps1

  Opções:
      -ApagarDados    também remove %LOCALAPPDATA%\winfind
                      (config.toml e frecency.json); por padrão são mantidos

  O que faz:
    1. Pede permissão de administrador (UAC) uma única vez e:
         - encerra o winfind em execução
         - remove as Tarefas Agendadas "winfind" e "winfind-abrir"
         - remove C:\Program Files\winfind
    2. Remove o atalho "winfind" do Menu Iniciar (contexto do usuário).
    3. Com -ApagarDados, apaga %LOCALAPPDATA%\winfind.
#>
#Requires -Version 5.1
param(
    [switch]$ApagarDados,
    [switch]$Elevado,     # uso interno: indica que este processo já pediu elevação
    [string]$Log          # uso interno
)

$ErrorActionPreference = 'Stop'

$Destino = Join-Path $env:ProgramFiles 'winfind'
$ChaveUninstall = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\1155dosilicon.winfind'
$Tarefa = 'winfind'
$TarefaAbrir = 'winfind-abrir'
$Dados = Join-Path $env:LOCALAPPDATA 'winfind'
$atalhoMenu = Join-Path ([Environment]::GetFolderPath('Programs')) 'winfind.lnk'
$atalhoInicio = Join-Path ([Environment]::GetFolderPath('Startup')) 'winfind.lnk'
$ehAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)

function Write-UninstallLog {
    param([string]$Mensagem)
    Write-Output $Mensagem
    if ($Log) {
        Add-Content -LiteralPath $Log -Value $Mensagem -Encoding UTF8
    }
}

# ------------------------------------------------------------ etapa de administrador
if ($ehAdmin) {
    try {
        # Sai de C:\Program Files\winfind caso tenha sido aberto de dentro dela (ex.: Aplicativos instalados)
        Set-Location -LiteralPath $env:TEMP
        Get-Process winfind -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 1

        foreach ($nomeTarefa in @($Tarefa, $TarefaAbrir)) {
            Stop-ScheduledTask -TaskName $nomeTarefa -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $nomeTarefa -Confirm:$false -ErrorAction SilentlyContinue
        }
        Write-UninstallLog 'Tarefas agendadas removidas'

        if (Test-Path -LiteralPath $ChaveUninstall) {
            Remove-Item -LiteralPath $ChaveUninstall -Recurse -Force -ErrorAction SilentlyContinue
            Write-UninstallLog 'Entrada removida de Programas e Recursos'
        }
        if (Test-Path -LiteralPath $Destino) {
            Remove-Item -LiteralPath $Destino -Recurse -Force
            Write-UninstallLog "Removido $Destino"
        }
        Write-UninstallLog 'DESINSTALADO'
    } catch {
        Write-UninstallLog "ERRO: $_"
        exit 1
    }
    # Se foi chamado via UAC interno (-Elevado), a etapa do usuário abaixo limpa os atalhos.
    # Se o usuário já abriu um PowerShell como admin direto, continuamos para limpar atalhos/dados.
    if ($Elevado) {
        return
    }
}

# ------------------------------------------------------------ etapa de usuário
if (-not $ehAdmin) {
    if ($Elevado) {
        throw 'A elevação falhou: este processo não está como administrador.'
    }

    Set-Location -LiteralPath $env:TEMP
    $logAdmin = Join-Path $env:TEMP 'winfind_desinstalar.log'
    Remove-Item -LiteralPath $logAdmin -Force -ErrorAction SilentlyContinue
    Write-Output 'Desinstalando (vai pedir permissão de administrador)...'
    $argumentos = @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
        '-Elevado', '-Log', "`"$logAdmin`"")
    try {
        $pAdmin = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList $argumentos
    } catch {
        Write-Output "ERRO: desinstalação cancelada ou permissão de administrador negada: $_"
        exit 1
    }
    if (Test-Path -LiteralPath $logAdmin) {
        Get-Content -LiteralPath $logAdmin -Encoding UTF8
    }
    if ($pAdmin.ExitCode -ne 0) {
        Write-Output "ERRO: etapa de administrador falhou (código $($pAdmin.ExitCode)). Atalhos e dados não foram alterados."
        exit $pAdmin.ExitCode
    }
}

# atalhos pertencem ao usuário: removidos aqui, sem precisar do processo elevado
$falhaRemocao = $false
if (Test-Path -LiteralPath $atalhoMenu) {
    try {
        Remove-Item -LiteralPath $atalhoMenu -Force
        Write-Output 'Atalho do Menu Iniciar removido.'
    } catch {
        Write-Output "AVISO: não foi possível remover o atalho $atalhoMenu ($_)."
        $falhaRemocao = $true
    }
}
if (Test-Path -LiteralPath $atalhoInicio) {
    try {
        Remove-Item -LiteralPath $atalhoInicio -Force
    } catch {
        Write-Output "AVISO: não foi possível remover o atalho $atalhoInicio ($_)."
        $falhaRemocao = $true
    }
}

if ($ApagarDados) {
    if (Test-Path -LiteralPath $Dados) {
        try {
            Remove-Item -LiteralPath $Dados -Recurse -Force
            Write-Output "Dados removidos: $Dados"
        } catch {
            Write-Output "ERRO: não foi possível remover os dados em $Dados ($_)."
            exit 1
        }
    } else {
        Write-Output "Nada para apagar em $Dados"
    }
} else {
    Write-Output "Configuração e histórico mantidos em $Dados (use -ApagarDados para remover)."
}

if ($falhaRemocao) {
    exit 1
}
