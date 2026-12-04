use std::sync::{Arc, RwLock};

use axum::Router;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

pub mod agent_log;
pub mod agent_management;
pub mod agent_runtime_impl;
pub mod agent_schedule;
pub mod api;
pub mod caller_identity;
pub mod config;
pub mod heartbeat_fire;
pub mod hot_reload;
pub mod intake;
pub mod llm_adapter;
pub mod llm_log_archive;
pub mod memory_condense;
pub mod memory_declare;
pub mod memory_maintenance;
pub mod memory_organize;
pub mod offload_cleanup;
pub mod openclaw_archive;
pub mod process;
pub mod schedule_cron;
pub mod skill_consolidation;
pub mod subtask_registries;
pub mod subtask_spawn;
pub mod system_actions;
pub mod transcript;

/// per-agent MCP 接続マネージャの共有ハンドル。
pub type SharedMcpManager = Arc<opencrab_mcp::McpClientManager>;

use opencrab_llm::router::LlmRouter;

/// ホットスワップ可能な LlmRouter の共有ハンドル。
///
/// ダッシュボードのプロバイダー設定変更時に、再起動なしでルーターを
/// 差し替えるために使う。読み手は `get()` でその時点のスナップショットを
/// 取得する（実行中のリクエストは古いルーターで完走する — 破壊的でない）。
#[derive(Clone)]
pub struct SharedLlmRouter(Arc<std::sync::RwLock<Arc<LlmRouter>>>);

impl SharedLlmRouter {
    pub fn new(router: LlmRouter) -> Self {
        Self(Arc::new(std::sync::RwLock::new(Arc::new(router))))
    }

    /// 現在のルーターのスナップショットを返す。
    pub fn get(&self) -> Arc<LlmRouter> {
        self.0.read().unwrap().clone()
    }

    /// ルーターを差し替える（プロバイダー設定変更時）。
    pub fn swap(&self, router: LlmRouter) {
        *self.0.write().unwrap() = Arc::new(router);
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: opencrab_db::Db,
    pub llm_router: SharedLlmRouter,
    /// The config file, live: the hot-reload watcher swaps it whole when `config/*.toml`
    /// changes, so every reader sees the current value at the point of use (D-1113).
    pub config: LiveConfig,
    /// エージェント単位のインデックスビルド in-flight フラグ（post-run トリガーと
    /// メンテナンスループの二重 LLM 支出防止）。
    pub index_build_inflight: memory_maintenance::IndexBuildInflight,
    pub mcp_manager: Option<SharedMcpManager>,
    /// The gate socket's live state (set at startup when the gate socket is configured). Read
    /// by the setup status to show which gateway instances are connected now.
    pub extgate: Option<Arc<opencrab_extgate::ExtgateState>>,
    /// 非ブロック dispatch（#152 S3a）の subtask registry 置き場（#169）。
    /// REST は session_id キー、heartbeat は agent_id キーで貸し借りし、
    /// dispatcher と `cancel_subtask`（#161）が同一 registry を見るようにする。
    pub subtask_registries: Arc<subtask_registries::SubtaskRegistries>,
    /// プロセス全体で 1 つの per-session 直列化ロック表（#588 Stage 2）。
    ///
    /// 時間トリガー（heartbeat）のターンと通常メッセージ処理のターンを**同一セッション上で
    /// 直列化**するための共有実体。各ゲートウェイの受信ループ（Discord）や per-session
    /// ランタイム（Nostr の `SessionRuntime::with_locks`）・scheduler・heartbeat runner は、
    /// ローカルに `SessionLocks::new()` を作るのをやめてこの 1 つを clone して共有する。
    /// `AgentRuntime::session_locks` がこれを返す（gateway 非依存層からの参照口）。
    pub session_locks: Arc<opencrab_actions::SessionLocks>,
    /// #588 TimedFire: 時刻発火の受け口登録簿。各ゲートウェイのループが起動時に自分の受け口を
    /// 登録し、scheduler が発火時にここを引いてイベントを 1 本流す（配送・ロック・記録はループ側）。
    pub timed_fire_router: Arc<opencrab_actions::TimedFireRouter>,
    /// `report_progress`（#175 S1）のデバウンス世代カウンタ。
    ///
    /// `SystemGatewayActions` は run ごとに作り直されるため、そのフィールドに置くと
    /// デバウンスが毎回リセットされ全ての進捗報告が発火する。プロセス寿命の共有状態
    /// である `AppState` に置いて、gateway の生成を跨いで間引きが効くようにする。
    pub progress_debounce: Arc<subtask_registries::ProgressDebounce>,
    /// 受信箱消化ループ（`intake_process`）の起床通知（#499）。
    ///
    /// `scheduler_wake` と同じ `Notify` パターン。webhook（`POST /api/hooks/{source}`）で
    /// **新規イベントを積んだ直後**に鳴らし、消化ループがポーリング間隔を待たずに即処理する。
    /// **payload を載せない**（取りこぼしてもポーリングが安全網として拾う自己回復）。消化ループは
    /// 単一タスクで inbox を直列に処理するため、通知が処理中に複数来ても permit は 1 つに畳まれ、
    /// 現在の処理が終わったあと 1 回だけ再消化される（多重ターンにならない）。受信箱が空なら
    /// 消化ループ側の非空ゲートで LLM を呼ばない（空振り wake は no-op）。
    pub intake_wake: Arc<tokio::sync::Notify>,
    /// 中央スケジューラの起床通知（#437 / #439 / 設計 §3.5）。
    ///
    /// スケジューラは `notified()` で起きて DB から発火予定を組み直す（rebuild）。
    /// **payload を載せない**（取りこぼしても次ウェイクで収束する自己回復）。鳴らす源:
    /// (a) schedule CRUD・(b) **発火ターンの完了**（in-flight 除去と同じ箇所で鳴らし、走行中に
    /// 眠っていたスケジューラを即座に rebuild させる）。
    pub scheduler_wake: Arc<tokio::sync::Notify>,
}

impl AppState {
    /// The one way an `AppState` is built (bootstrap and every test helper). Everything that
    /// comes from the config file lives in `config`; the rest is process-lifetime runtime state.
    pub fn new(db: opencrab_db::Db, llm_router: LlmRouter, config: config::AppConfig) -> Self {
        Self {
            db,
            llm_router: SharedLlmRouter::new(llm_router),
            config: LiveConfig::new(config),
            index_build_inflight: Arc::new(dashmap::DashMap::new()),
            mcp_manager: None,
            extgate: None,
            subtask_registries: Arc::new(subtask_registries::SubtaskRegistries::new()),
            session_locks: Arc::new(opencrab_actions::SessionLocks::new()),
            timed_fire_router: Arc::new(opencrab_actions::TimedFireRouter::new()),
            progress_debounce: Arc::new(subtask_registries::ProgressDebounce::new()),
            intake_wake: Arc::new(tokio::sync::Notify::new()),
            scheduler_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// The current config (a snapshot: one turn or tick reads one consistent version).
    pub fn config(&self) -> Arc<config::AppConfig> {
        self.config.get()
    }

    /// The effective default model spec `provider:model` from the current `[llm]`.
    pub fn default_model(&self) -> String {
        config::default_model_spec(&self.config().llm)
    }

    /// #826-A: 設定から費目別水位政策を組む。入口固有の再計算はしない。
    pub fn context_budget_policy(&self) -> opencrab_core::context_budget::ContextBudgetPolicy {
        let llm = &self.config().llm;
        opencrab_core::context_budget::ContextBudgetPolicy {
            input_high_ratio: llm.compaction_ratio,
            input_low_ratio: llm.input_low_ratio,
            absolute_cap_a: llm.absolute_input_cap,
            memory_index_token_cap: llm.memory_index_token_cap,
            functions_token_cap: llm.functions_token_cap,
        }
    }
}

/// The config file as one live value (D-1113): readers take a snapshot with [`LiveConfig::get`];
/// the hot-reload watcher replaces the whole value with [`LiveConfig::replace`].
#[derive(Clone)]
pub struct LiveConfig(Arc<RwLock<Arc<config::AppConfig>>>);

impl LiveConfig {
    pub fn new(config: config::AppConfig) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(config))))
    }

    pub fn get(&self) -> Arc<config::AppConfig> {
        self.0.read().unwrap().clone()
    }

    pub fn replace(&self, config: config::AppConfig) {
        *self.0.write().unwrap() = Arc::new(config);
    }

    /// Changes a copy of the current config and makes it current (tests and API handlers).
    pub fn update(&self, change: impl FnOnce(&mut config::AppConfig)) {
        let mut next = (*self.get()).clone();
        change(&mut next);
        self.replace(next);
    }
}

/// 最小構成の `AppState`（in-memory DB、LLM プロバイダ 0 件、gateway マネージャ無し）。
///
/// crate 内のユニットテストで共用。`AppState` にフィールドが増えたときの
/// 追随箇所を 1 つに保つ（テスト／採取器ごとの構造体リテラル複製を避ける）。
#[cfg(test)]
pub(crate) fn test_app_state() -> AppState {
    AppState::new(
        opencrab_db::Db::from_connection(opencrab_db::init_memory().unwrap()),
        LlmRouter::new(),
        test_config("mock", "test"),
    )
}

/// The config every test state starts from: defaults, the given default model, and the
/// workspace in the temp dir.
pub fn test_config(provider: &str, model: &str) -> config::AppConfig {
    let mut cfg = config::AppConfig::default();
    cfg.llm.default_provider = provider.to_string();
    cfg.llm.default_model = model.to_string();
    cfg.agent.workspace_path = std::env::temp_dir().to_string_lossy().to_string();
    cfg
}

/// Router 構築と外形 inventory が共有する production route 宣言。
macro_rules! production_routes {
    ($apply:ident, $target:ident) => {
        $apply!($target, "/health", get => health_check);
        $apply!($target, "/api/health", get => api_health_check);
        $apply!($target, "/api/hooks/{source}", post => api::hooks::receive_hook);
        $apply!($target, "/api/agents", get => api::agents::list_agents, post => api::agents::create_agent);
        $apply!($target, "/api/agents/{id}", get => api::agents::get_agent, put => api::agents::put_agent, patch => api::agents::patch_agent, delete => api::agents::delete_agent);
        $apply!($target, "/api/agents/{id}/sleep-logs", get => api::sleep::get_sleep_logs);
        $apply!($target, "/api/agents/{id}/memory/condense/replay", get => api::sleep::get_condense_replay, post => api::sleep::start_condense_replay);
        $apply!($target, "/api/setup/status", get => api::setup::get_setup_status);
        $apply!($target, "/api/agents/{id}/skills/seed-standard", post => api::setup::seed_standard_skills);
        $apply!($target, "/api/llm/model-choices", get => api::llm::model_choices);
        $apply!($target, "/api/llm/model-pricing", get => api::model_pricing::list_model_pricing, put => api::model_pricing::put_model_pricing);
        $apply!($target, "/api/llm/providers", get => api::providers::list_providers);
        $apply!($target, "/api/llm/providers/reload", post => api::providers::reload_providers);
        $apply!($target, "/api/llm/codex/diagnostics", get => api::providers::codex_diagnostics);
        $apply!($target, "/api/llm/cursor/diagnostics", get => api::providers::cursor_diagnostics);
        $apply!($target, "/api/llm/acp/diagnostics", get => api::providers::acp_diagnostics);
        $apply!($target, "/api/llm/providers/{name}", put => api::providers::update_provider);
        $apply!($target, "/api/llm/providers/{name}/override", delete => api::providers::delete_provider_override);
        $apply!($target, "/api/llm/providers/{name}/test", post => api::providers::test_provider_endpoint);
        $apply!($target, "/api/agents/{id}/soul/presets", get => api::agents::list_soul_presets, post => api::agents::create_soul_preset);
        $apply!($target, "/api/agents/{id}/soul/presets/{preset_id}", delete => api::agents::delete_soul_preset);
        $apply!($target, "/api/agents/{id}/soul/presets/{preset_id}/apply", post => api::agents::apply_soul_preset);
        $apply!($target, "/api/agents/{id}/skills", get => api::skills::list_skills, post => api::skills::add_skill);
        $apply!($target, "/api/agents/{id}/skills/{skill_id}", put => api::skills::update_skill);
        $apply!($target, "/api/agents/{id}/skills/{skill_id}/toggle", post => api::skills::toggle_skill);
        $apply!($target, "/api/agents/{id}/skills/{skill_id}/archive", post => api::skills::archive_skill);
        $apply!($target, "/api/agents/{id}/skills/{skill_id}/restore", post => api::skills::restore_skill);
        $apply!($target, "/api/agents/{id}/skills/unused", get => api::skills::list_unused);
        $apply!($target, "/api/agents/{id}/memory/curated", get => api::memory::list_curated_memory);
        $apply!($target, "/api/agents/{id}/memory/curated/{entry_id}", delete => api::memory::delete_curated_memory_entry);
        $apply!($target, "/api/agents/{id}/memory/search", post => api::memory::search_memory);
        $apply!($target, "/api/agents/{id}/memory/index", get => api::agents::get_memory_index_status, post => api::agents::trigger_memory_index_build, delete => api::agents::delete_memory_index);
        $apply!($target, "/api/agents/{id}/memory/index/tree", get => api::memory::get_memory_index_tree);
        $apply!($target, "/api/agents/{id}/memory/index/config", put => api::agents::update_memory_index_config);
        $apply!($target, "/api/agents/{id}/memory/index/rebuild", post => api::agents::rebuild_memory_index);
        $apply!($target, "/api/agents/{id}/daily-log-index/status", get => api::daily_log_index::get_status);
        $apply!($target, "/api/agents/{id}/daily-log-index/rebuild", post => api::daily_log_index::rebuild);
        $apply!($target, "/api/agents/{id}/daily-log-index/run", post => api::daily_log_index::run);
        $apply!($target, "/api/agents/{id}/memory/index/merge", post => api::agents::merge_memory_index_topics);
        $apply!($target, "/api/agents/{id}/messages", post => api::agents_messages::send_agent_message);
        $apply!($target, "/api/sessions", get => api::sessions::list_sessions, post => api::sessions::create_session);
        $apply!($target, "/api/sessions/{id}", get => api::sessions::get_session);
        $apply!($target, "/api/sessions/{id}/logs", get => api::sessions::list_session_logs);
        $apply!($target, "/api/agents/{id}/analytics", get => api::analytics::get_metrics_summary);
        $apply!($target, "/api/agents/{id}/analytics/detail", get => api::analytics::get_metrics_detail);
        $apply!($target, "/api/agents/{id}/workspace", get => api::workspace::list_workspace);
        $apply!($target, "/api/agents/{id}/workspace/{*path}", get => api::workspace::read_file, put => api::workspace::write_file);
        $apply!($target, "/api/agents/{id}/mcp", get => api::mcp::list_mcp_servers, put => api::mcp::put_mcp_server);
        $apply!($target, "/api/agents/{id}/mcp/{name}", delete => api::mcp::delete_mcp_server);
        $apply!($target, "/api/agents/{id}/mcp/{name}/enabled", post => api::mcp::set_mcp_enabled);
        $apply!($target, "/api/agents/{id}/mcp/{name}/test", post => api::mcp::test_mcp_server);
        $apply!($target, "/api/agents/{id}/schedules", get => api::schedules::list_schedules, post => api::schedules::create_schedule);
        $apply!($target, "/api/schedules/{sid}", patch => api::schedules::update_schedule, delete => api::schedules::delete_schedule);
        $apply!($target, "/api/agents/{id}/allowed-commands", get => api::allowed_commands::list_allowed_commands, post => api::allowed_commands::add_allowed_command);
        $apply!($target, "/api/agents/{id}/allowed-commands/{command}", delete => api::allowed_commands::remove_allowed_command);
        $apply!($target, "/api/agents/{id}/llm-logs", get => api::llm_logs::list_llm_logs);
        $apply!($target, "/api/agents/{id}/llm-logs/stats", get => api::llm_logs::llm_logs_stats);
        $apply!($target, "/api/agents/{id}/llm-logs/{log_id}/tool-history", get => api::llm_logs::llm_log_tool_history);
        $apply!($target, "/api/agents/{id}/tool-logs", get => api::tool_logs::list_tool_logs);
        $apply!($target, "/api/import/scan", post => api::import::scan_workspace_handler);
        $apply!($target, "/api/import/execute", post => api::import::execute_import_handler);
        $apply!($target, "/api/agents/{id}/import/sync/status", get => api::import_sync::get_sync_status);
        $apply!($target, "/api/agents/{id}/import/sync", post => api::import_sync::execute_import_sync);
        $apply!($target, "/api/agents/{id}/import/sync/history", get => api::import_sync::get_import_sync_history);
        $apply!($target, "/api/agents/{id}/import/openclaw-sessions", post => api::import_sessions::import_openclaw_sessions);
        $apply!($target, "/api/system/log-level", get => api::system::get_log_level_handler, patch => api::system::patch_log_level_handler);
    };
}

macro_rules! mount_route {
    ($router:ident, $path:literal, $first_method:ident => $first_handler:expr $(, $method:ident => $handler:expr)*) => {
        $router = $router.route(
            $path,
            axum::routing::$first_method($first_handler)$(.$method($handler))*,
        );
    };
}

pub fn create_router(state: AppState) -> Router {
    let mut router = Router::new();
    production_routes!(mount_route, router);
    router
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health_check() -> &'static str {
    "ok"
}

async fn api_health_check() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({"status": "ok"}))
}
