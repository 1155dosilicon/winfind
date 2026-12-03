//! Ações rápidas do sistema Windows (prefixo `:` ou busca unificada).
//!
//! O catálogo é estático: cada [`SystemCommand`] tem um `id` estável (usado por
//! *frecency*/deduplicação), título curto em PT-BR, subtítulo descritivo e uma lista de
//! aliases PT-BR + EN. Nenhuma ação é executada aqui — apenas itens são emitidos com
//! [`Action::System`], e a camada de UI/App é quem executa o comando.

use winfind_core::{
    Action, BuiltinIcon, CancelToken, IconKey, ItemKind, ParsedQuery, Provider, QueryMode,
    SearchItem, SystemCommand, fold_str, fuzzy_match_terms,
};

/// Bônus quando a consulta casa exatamente um alias (`taskmgr`, `regedit`, `lock`).
///
/// Aliases são curtos e funcionais: um match exato neles deve vencer qualquer match
/// fuzzy acidental contra títulos longos de outras ações.
const EXACT_ALIAS_BONUS: i64 = 400;
/// Bônus aplicado a qualquer match via alias (o título descritivo é o caminho principal).
const ALIAS_BONUS: i64 = 15;
/// Menor texto aceito no modo unificado antes de sugerir ações do sistema.
const UNIFIED_MIN_CHARS: usize = 2;
/// Menor texto aceito no modo unificado para ações destrutivas (evita disparo com 2 letras).
const UNIFIED_DESTRUCTIVE_MIN_CHARS: usize = 5;
/// Pontuação do primeiro item do catálogo completo (a ordem de declaração é preservada).
const CATALOG_BASE_SCORE: i64 = 800;
/// Passo de pontuação entre itens consecutivos do catálogo completo.
const CATALOG_STEP: i64 = 10;

/// Entrada estática do catálogo de ações do sistema.
struct SystemAction {
    /// Variante executada ao confirmar o item.
    command: SystemCommand,
    /// Identificador estável (`sys:services`).
    id: &'static str,
    /// Rótulo principal exibido na lista (PT-BR).
    title: &'static str,
    /// Linha secundária descritiva.
    subtitle: &'static str,
    /// Termos alternativos PT-BR + EN aceitos na busca.
    aliases: &'static [&'static str],
}

impl SystemAction {
    /// Monta o [`SearchItem`] correspondente a esta ação.
    fn to_item(&self, score: i64, match_positions: Vec<u16>) -> SearchItem {
        SearchItem {
            id: self.id.to_string(),
            title: self.title.to_string(),
            subtitle: self.subtitle.to_string(),
            kind: ItemKind::SystemAction,
            score,
            match_positions,
            action: Action::System(self.command),
            icon_key: IconKey::Builtin(BuiltinIcon::System),
        }
    }

    /// Melhor pontuação contra `q` (título ou aliases) e as posições casadas no título.
    ///
    /// Retorna `None` quando nenhum alias nem o título casam com todos os termos.
    fn score_for(&self, q: &ParsedQuery) -> Option<(i64, Vec<u16>)> {
        let normalized_query = q.terms.join(" ");
        let is_unified = q.mode == QueryMode::Unified;

        if is_unified && self.command.is_destructive() {
            // Ações destrutivas no modo unificado exigem match exato ou prefixo longo (>= 5 chars)
            // de um alias/título, nunca fuzzy acidental com 2 caracteres ("re", "de", "sh").
            let query_chars = normalized_query.chars().count();
            let title_folded = fold_str(self.title);
            let strong_match = self.aliases.iter().any(|alias| {
                let a = fold_str(alias);
                a == normalized_query
                    || (query_chars >= UNIFIED_DESTRUCTIVE_MIN_CHARS
                        && a.starts_with(&normalized_query))
            }) || (query_chars >= UNIFIED_DESTRUCTIVE_MIN_CHARS
                && title_folded.starts_with(&normalized_query));
            if !strong_match {
                return None;
            }
        }

        let mut best: Option<i64> = None;
        let mut positions: Vec<u16> = Vec::new();
        let mut exact_alias = false;

        if let Some(m) = fuzzy_match_terms(&q.terms, self.title) {
            best = Some(m.score);
            positions = m.positions;
        }

        for alias in self.aliases {
            let Some(m) = fuzzy_match_terms(&q.terms, alias) else {
                continue;
            };
            let mut score = m.score + ALIAS_BONUS;
            if fold_str(alias) == normalized_query {
                score += EXACT_ALIAS_BONUS;
                exact_alias = true;
            }
            if best.is_none_or(|current| score > current) {
                best = Some(score);
            }
        }

        // Em busca unificada, ações destrutivas não recebem o type_boost (+500) sobre arquivos/apps
        // a menos que o usuário tenha digitado um alias exato completo (ex.: "desligar").
        let boost = if is_unified && self.command.is_destructive() && !exact_alias {
            0
        } else {
            ItemKind::SystemAction.type_boost()
        };
        best.map(|score| (boost + score, positions))
    }
}

/// Catálogo completo, em ordem de utilidade para o usuário.
const ACTIONS: [SystemAction; 18] = [
    SystemAction {
        command: SystemCommand::Services,
        id: "sys:services",
        title: "Serviços do Windows",
        subtitle: "Abrir o gerenciador de serviços (services.msc)",
        aliases: &[
            "servicos",
            "serviços",
            "servico",
            "services",
            "services.msc",
        ],
    },
    SystemAction {
        command: SystemCommand::TaskManager,
        id: "sys:taskmgr",
        title: "Gerenciador de Tarefas",
        subtitle: "Processos, desempenho e inicialização (Ctrl+Shift+Esc)",
        aliases: &[
            "gerenciador de tarefas",
            "gerenciador",
            "tarefas",
            "taskmgr",
            "task manager",
            "processos",
        ],
    },
    SystemAction {
        command: SystemCommand::DeviceManager,
        id: "sys:devmgmt",
        title: "Gerenciador de Dispositivos",
        subtitle: "Hardware, drivers e dispositivos (devmgmt.msc)",
        aliases: &[
            "gerenciador de dispositivos",
            "dispositivos",
            "device manager",
            "devmgmt",
            "devmgmt.msc",
            "drivers",
        ],
    },
    SystemAction {
        command: SystemCommand::EnvironmentVars,
        id: "sys:envvars",
        title: "Variáveis de Ambiente",
        subtitle: "Editar variáveis do usuário e do sistema (inclui PATH)",
        aliases: &[
            "variaveis de ambiente",
            "variaveis",
            "env",
            "environment variables",
            "environment",
            "path",
        ],
    },
    SystemAction {
        command: SystemCommand::ControlPanel,
        id: "sys:control",
        title: "Painel de Controle",
        subtitle: "Configurações clássicas do Windows (control)",
        aliases: &[
            "painel de controle",
            "painel",
            "control panel",
            "control",
            "configuracoes classicas",
        ],
    },
    SystemAction {
        command: SystemCommand::RegistryEditor,
        id: "sys:regedit",
        title: "Editor do Registro",
        subtitle: "Abrir o regedit (requer elevação)",
        aliases: &[
            "editor do registro",
            "registro",
            "regedit",
            "registry",
            "registry editor",
        ],
    },
    SystemAction {
        command: SystemCommand::DiskManagement,
        id: "sys:diskmgmt",
        title: "Gerenciamento de Disco",
        subtitle: "Particionar, formatar e montar volumes (diskmgmt.msc)",
        aliases: &[
            "gerenciamento de disco",
            "gerenciamento de discos",
            "discos",
            "disco",
            "disk management",
            "diskmgmt",
            "diskmgmt.msc",
            "particoes",
        ],
    },
    SystemAction {
        command: SystemCommand::EventViewer,
        id: "sys:eventvwr",
        title: "Visualizador de Eventos",
        subtitle: "Logs de sistema, aplicativos e segurança (eventvwr.msc)",
        aliases: &[
            "visualizador de eventos",
            "eventos",
            "event viewer",
            "eventvwr",
            "eventvwr.msc",
            "logs",
        ],
    },
    SystemAction {
        command: SystemCommand::NetworkConnections,
        id: "sys:ncpa",
        title: "Conexões de Rede",
        subtitle: "Adaptadores e conexões de rede (ncpa.cpl)",
        aliases: &[
            "conexoes de rede",
            "rede",
            "network connections",
            "ncpa",
            "ncpa.cpl",
            "adaptadores",
        ],
    },
    SystemAction {
        command: SystemCommand::ProgramsAndFeatures,
        id: "sys:appwiz",
        title: "Programas e Recursos",
        subtitle: "Desinstalar ou alterar programas instalados (appwiz.cpl)",
        aliases: &[
            "programas e recursos",
            "programas",
            "desinstalar",
            "uninstall",
            "programs and features",
            "appwiz",
            "appwiz.cpl",
        ],
    },
    SystemAction {
        command: SystemCommand::Shutdown,
        id: "sys:shutdown",
        title: "Desligar o computador",
        subtitle: "Encerrar o Windows agora",
        aliases: &[
            "desligar",
            "desligar o computador",
            "shutdown",
            "power off",
            "encerrar",
        ],
    },
    SystemAction {
        command: SystemCommand::Restart,
        id: "sys:restart",
        title: "Reiniciar o computador",
        subtitle: "Reiniciar o Windows agora",
        aliases: &["reiniciar", "reiniciar o computador", "restart", "reboot"],
    },
    SystemAction {
        command: SystemCommand::Sleep,
        id: "sys:sleep",
        title: "Suspender o computador",
        subtitle: "Entrar em modo de baixo consumo (pede confirmação)",
        aliases: &["suspender", "suspender o computador", "dormir", "sleep"],
    },
    SystemAction {
        command: SystemCommand::Hibernate,
        id: "sys:hibernate",
        title: "Hibernar o computador",
        subtitle: "Salvar estado em disco e desligar (pede confirmação)",
        aliases: &["hibernar", "hibernar o computador", "hibernate"],
    },
    SystemAction {
        command: SystemCommand::Lock,
        id: "sys:lock",
        title: "Bloquear a sessão",
        subtitle: "Bloquear o Windows (Win+L)",
        aliases: &[
            "bloquear",
            "bloquear a sessao",
            "lock",
            "lock screen",
            "win+l",
        ],
    },
    SystemAction {
        command: SystemCommand::EmptyRecycleBin,
        id: "sys:recyclebin",
        title: "Esvaziar a Lixeira",
        subtitle: "Remover permanentemente os itens da lixeira",
        aliases: &[
            "esvaziar a lixeira",
            "esvaziar",
            "lixeira",
            "recycle bin",
            "recycle",
            "empty recycle bin",
        ],
    },
    SystemAction {
        command: SystemCommand::ReindexNtfs,
        id: "sys:reindex",
        title: "Reindexar o índice NTFS",
        subtitle: "Reconstruir o índice de arquivos do winfind",
        aliases: &[
            "reindexar",
            "reindexar o indice",
            "reindexar ntfs",
            "reindex",
            "indice",
            "index",
        ],
    },
    SystemAction {
        command: SystemCommand::OpenConfig,
        id: "sys:config",
        title: "Abrir a configuração do winfind",
        subtitle: "Editar preferências, atalho e aparência",
        aliases: &[
            "abrir a configuracao",
            "configuracao",
            "configuracoes",
            "config",
            "settings",
            "preferencias",
        ],
    },
];

#[derive(Default)]
pub struct SystemProvider;

impl SystemProvider {
    pub fn new() -> Self {
        Self
    }

    /// Emite o catálogo completo na ordem de declaração; retorna `false` se foi cancelado.
    fn push_catalog(&self, cancel: &CancelToken, out: &mut Vec<SearchItem>) -> bool {
        for (index, action) in ACTIONS.iter().enumerate() {
            if cancel.is_cancelled() {
                return false;
            }
            let score = ItemKind::SystemAction.type_boost() + CATALOG_BASE_SCORE
                - index as i64 * CATALOG_STEP;
            out.push(action.to_item(score, Vec::new()));
        }
        true
    }
}

impl Provider for SystemProvider {
    fn name(&self) -> &str {
        "system"
    }

    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        match q.mode {
            // `:` mostra o catálogo completo sem texto e filtra com texto.
            QueryMode::System => {}
            // Busca unificada: só sugere ações a partir de 2 caracteres, para não poluir
            // a primeira tecla digitada.
            QueryMode::Unified => {
                if q.text.is_empty() || q.folded.chars().count() < UNIFIED_MIN_CHARS {
                    return;
                }
            }
            QueryMode::Terminal | QueryMode::Folders | QueryMode::Calculator => return,
        }

        if cancel.is_cancelled() {
            return;
        }

        let start = out.len();
        if q.text.is_empty() {
            if self.push_catalog(cancel, out) {
                sort_by_score(&mut out[start..]);
            }
            return;
        }

        for action in &ACTIONS {
            if cancel.is_cancelled() {
                return;
            }
            let Some((score, positions)) = action.score_for(q) else {
                continue;
            };
            out.push(action.to_item(score, positions));
        }
        sort_by_score(&mut out[start..]);
    }
}

/// Ordena por pontuação decrescente, preservando a ordem original em caso de empate.
fn sort_by_score(items: &mut [SearchItem]) {
    items.sort_by_key(|item| std::cmp::Reverse(item.score));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Executa o provedor e devolve as ações do sistema emitidas.
    fn commands(query: &str) -> Vec<SystemCommand> {
        let q = ParsedQuery::parse(query);
        let mut out = Vec::new();
        SystemProvider::new().search(&q, &CancelToken::never(), &mut out);
        out.into_iter()
            .filter_map(|item| match item.action {
                Action::System(cmd) => Some(cmd),
                _ => None,
            })
            .collect()
    }

    fn items(query: &str) -> Vec<SearchItem> {
        let q = ParsedQuery::parse(query);
        let mut out = Vec::new();
        SystemProvider::new().search(&q, &CancelToken::never(), &mut out);
        out
    }

    #[test]
    fn provider_name_is_stable() {
        assert_eq!(SystemProvider::new().name(), "system");
    }

    #[test]
    fn catalog_covers_every_variant_once() {
        let cmds = commands(":");
        assert_eq!(cmds.len(), 18, "catálogo incompleto: {cmds:?}");
        let mut unique: Vec<SystemCommand> = cmds.clone();
        unique.sort_by_key(|c| format!("{c:?}"));
        unique.dedup();
        assert_eq!(unique.len(), 18, "variante duplicada no catálogo");
        assert_eq!(cmds[0], SystemCommand::Services);
    }

    #[test]
    fn catalog_items_are_well_formed() {
        let out = items(":");
        for item in &out {
            assert!(item.id.starts_with("sys:"), "id inválido: {}", item.id);
            assert_eq!(item.kind, ItemKind::SystemAction);
            assert!(!item.title.is_empty());
            assert!(!item.subtitle.is_empty());
            assert_eq!(item.icon_key, IconKey::Builtin(BuiltinIcon::System));
            assert!(matches!(item.action, Action::System(_)));
        }
        // Catálogo é ordenado da ação mais útil para a menos útil.
        for pair in out.windows(2) {
            assert!(pair[0].score > pair[1].score);
        }
    }

    #[test]
    fn empty_system_mode_lists_all_actions() {
        assert_eq!(items(":").len(), 18);
        assert_eq!(items(":   ").len(), 18);
    }

    #[test]
    fn services_matches_accented_and_plain() {
        assert!(commands(":servicos").contains(&SystemCommand::Services));
        assert!(commands(":serviços").contains(&SystemCommand::Services));
        assert!(commands(":services").contains(&SystemCommand::Services));
        assert_eq!(commands(":servicos")[0], SystemCommand::Services);
    }

    #[test]
    fn task_manager_matches_aliases() {
        assert_eq!(commands(":taskmgr")[0], SystemCommand::TaskManager);
        assert_eq!(commands(":gerenciador")[0], SystemCommand::TaskManager);
        assert!(commands(":tarefas").contains(&SystemCommand::TaskManager));
    }

    #[test]
    fn environment_vars_matches_env() {
        assert_eq!(commands(":env")[0], SystemCommand::EnvironmentVars);
        assert!(commands(":variaveis").contains(&SystemCommand::EnvironmentVars));
    }

    #[test]
    fn lock_matches_pt_and_en() {
        assert_eq!(commands(":bloquear")[0], SystemCommand::Lock);
        assert_eq!(commands(":lock")[0], SystemCommand::Lock);
    }

    #[test]
    fn other_shortcuts_are_reachable() {
        assert_eq!(commands(":regedit")[0], SystemCommand::RegistryEditor);
        assert_eq!(commands(":discos")[0], SystemCommand::DiskManagement);
        assert_eq!(commands(":eventos")[0], SystemCommand::EventViewer);
        assert_eq!(commands(":lixeira")[0], SystemCommand::EmptyRecycleBin);
        assert_eq!(commands(":reindexar")[0], SystemCommand::ReindexNtfs);
        assert_eq!(commands(":config")[0], SystemCommand::OpenConfig);
        assert_eq!(commands(":desligar")[0], SystemCommand::Shutdown);
        assert_eq!(commands(":reiniciar")[0], SystemCommand::Restart);
    }

    #[test]
    fn unmatched_text_emits_nothing() {
        assert!(commands(":zzzzqqqq").is_empty());
    }

    #[test]
    fn unified_mode_suggests_actions() {
        assert!(commands("taskmgr").contains(&SystemCommand::TaskManager));
        assert!(commands("bloquear").contains(&SystemCommand::Lock));
    }

    #[test]
    fn unified_mode_needs_two_chars() {
        assert!(commands("t").is_empty());
        assert!(commands("").is_empty());
    }

    #[test]
    fn other_modes_never_emit_system_actions() {
        for query in [">shutdown", "/config", "=shutdown", "=1+1"] {
            assert!(
                commands(query).is_empty(),
                "modo não deveria emitir ações: {query}"
            );
        }
    }

    #[test]
    fn cancellation_aborts_emission() {
        let source = winfind_core::CancelSource::new();
        let token = source.next_token();
        source.cancel_all();
        let mut out = Vec::new();
        SystemProvider::new().search(&ParsedQuery::parse(":"), &token, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn match_positions_point_into_the_title() {
        let out = items(":servicos");
        let first = &out[0];
        assert!(!first.match_positions.is_empty());
        let title_len = first.title.chars().count() as u16;
        for position in &first.match_positions {
            assert!(*position < title_len);
        }
    }

    #[test]
    fn destructive_actions_blocked_on_short_unified_queries() {
        for short in ["re", "de", "sh", "sl", "do", "hi", "reini"] {
            let cmds = commands(short);
            if short.len() < 5 {
                assert!(
                    !cmds.iter().any(|c| c.is_destructive()),
                    "query curta {short:?} não deve sugerir ação destrutiva: {cmds:?}"
                );
            } else {
                assert!(cmds.contains(&SystemCommand::Restart));
            }
        }
        // Prefixo `:` continua encontrando tudo rapidamente.
        assert!(commands(":de").contains(&SystemCommand::Shutdown));
        assert!(commands(":hibernar").contains(&SystemCommand::Hibernate));
        assert!(!commands(":hibernar").contains(&SystemCommand::Sleep));
    }

    #[test]
    fn en_aliases_and_multiple_spaces_work() {
        assert_eq!(
            commands(":disk   management")[0],
            SystemCommand::DiskManagement
        );
        assert_eq!(
            commands(":uninstall")[0],
            SystemCommand::ProgramsAndFeatures
        );
    }
}
