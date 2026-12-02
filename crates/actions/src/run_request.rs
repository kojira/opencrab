//! エージェント実行要求（#33）。
//!
//! `run_agent_response` は13個の位置引数を取り、呼び出し側が `None, 0, None, None`
//! を並べる形になっていた（`depth` と `trigger_message_id` の取り違え等が型で
//! 検出できない）。必須項目をコンストラクタ、省略可能項目を builder で受ける
//! 構造体に置き換える。

use std::collections::BTreeMap;
use std::sync::Arc;

use opencrab_gateway::GatewayActions;

use crate::bridge::ToolEventSink;
use crate::subtask::{SubtaskCompletionSink, SubtaskRegistry};
use crate::traits::CallerIdentity;

/// #898: 継続分岐の途中発話を配送・保存する非同期フック（core の同名型と一致させる）。
/// 失敗（Err）は継続を止めてターンを失敗させる（§13.1 j）。
pub type ContinuationSpeechHook = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

/// #964: 次の LLM request に新しく含める said の origin を read state（👀）として gateway へ
/// 通知する非同期フック。best-effort（Result を返さない）。
pub type ReadOriginHook = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// 走行中注入（#289）の対象範囲（#323 / B2）。
///
/// #289 の走行中注入はターン開始後に届いたユーザー発言を、走っているターンの入力へ
/// 差分で足す。session スコープ（`speaker_id != agent_id`）で引くため、ゲートウェイ既定は
/// 「自分以外の全発言」（[`Self::AllOthers`]）。
///
/// Nostr は #323 で **1 エージェント = 1 セッション**になり、全ての相手が 1 本の履歴に
/// 同居する。ここで走行中注入を session スコープのまま使うと、`reply_target`（返信先）を
/// 相手 A のノートに固定したターンの最中に相手 B の新着が注入され、**B に答えた本文が
/// A のノートへの返信として公開リレーへ飛ぶ**（誤爆）。旧規約（`nostr-{agent}-{pubkey}`）
/// では session が相手ごとに分かれていたため「同じ相手の連投」しか注入されず、注入内容と
/// 返信先が常に一致していた。その性質を範囲で復元する:
/// - [`Self::OnlySpeaker`]: inbound は返信中の相手（`event.pubkey`）の連投だけ注入する
///   （旧 per-相手 挙動の復元）。
/// - [`Self::Silent`]: resume は生きた相手の識別子を持たない（`SubtaskSettled` に相手
///   pubkey は載っていない）ので、何も注入しない。相手の連投は転記済みで、次の inbound
///   ターンで自然に拾われるため取りこぼしにはならない。
#[derive(Debug, Clone, Default)]
pub enum LiveInboundScope {
    /// 自分（agent_id）以外の全発言を注入する（Discord / heartbeat / REST の既定）。
    #[default]
    AllOthers,
    /// この `speaker_id` の発言だけ注入する（Nostr inbound = 返信中の相手）。
    OnlySpeaker(String),
    /// 何も注入しない（Nostr resume = 生きた相手が不定）。
    Silent,
}

/// 1回のエージェント応答実行の要求。
///
/// `RunRequest::new(...)` が必須項目、`with_*` が省略可能項目。
pub struct RunRequest {
    pub agent_id: String,
    pub agent_name: String,
    pub session_id: String,
    pub system_prompt: String,
    pub conversation: String,
    /// 呼び出し元ゲートウェイ名（"discord" / "rest" / "heartbeat" 等。RuntimeInfo 用）。
    pub gateway: String,
    pub caller: CallerIdentity,
    pub gateway_actions: Option<Arc<dyn GatewayActions>>,
    pub image_urls: Vec<String>,
    /// sub-engine のネスト深さ（メインエンジン = 0）。
    pub depth: u32,
    /// この実行のトリガーになった外部メッセージID（LLM ログの相関用）。
    pub trigger_message_id: Option<String>,
    /// 応答テキスト確定時の即時コールバック（Discord への先行送信等）。
    pub on_response_text: Option<Arc<dyn Fn(String) + Send + Sync>>,
    /// 明示終了前の text-only iteration の途中発話を、次iteration前に配送・保存する
    /// 非同期フック。RESTはresponsesへの追加、extgate V3は途中発話配送、intakeは保存を行う。
    /// 配送失敗（Err）はターンを失敗させる。
    pub on_continuation_speech: Option<ContinuationSpeechHook>,
    /// #964: 次の LLM request に新しく含める said の origin を、`llm.chat` の直前に read state
    /// （👀）として通知するフック。extgate V3 だけが渡す。None なら通知しない。
    pub on_read_origin: Option<ReadOriginHook>,
    /// D-1083: receiver of complete sentences released while each LLM call is running. Only the
    /// extgate realtime-profile turn sets it. None keeps the unobserved LLM call.
    pub on_partial_text: Option<opencrab_core::PartialTextHook>,
    /// #964: 初回 LLM request に含まれる発端 said の origin。said の無い resume / heartbeat と
    /// extgate 以外は None。通知は [`Self::on_read_origin`] がある場合だけ request 直前に行う。
    pub initial_read_origin: Option<String>,
    /// 自動 dispatch（非ブロック / RFC #152 S3a）の完了再注入 sink（gateway 別）。
    /// Some のとき `run_agent_response` は depth0 でメインエンジンへ dispatcher を
    /// 注入し、dispatch 対象ツールを background subtask 化する。None なら従来どおり
    /// 全ツール inline 実行（後方互換・非破壊）。
    pub completion_sink: Option<Arc<dyn SubtaskCompletionSink>>,
    /// dispatch した単一ツール subtask を追跡する registry（cancel/list 用に共有）。
    /// None のとき `run_agent_response` が run 内でフレッシュに生成する。
    pub subtask_registry: Option<SubtaskRegistry>,
    /// この実行を起こした inbound メッセージの返信先（gateway 不透明 token / #167）。
    /// dispatch 有効時に `SubtaskToolDispatcher` → `SpawnedSubtask` へ引き継がれ、
    /// settle 時に `SubtaskSettled.reply_target` として sink へ届く。session_id から
    /// 返信先を復元できない gateway（Nostr など）用。None なら指定なし。
    pub reply_target: Option<String>,
    /// 走行中注入（#289）の対象範囲（#323 / B2）。既定は [`LiveInboundScope::AllOthers`]
    /// （Discord / heartbeat / REST の従来挙動）。Nostr だけが相手を絞る。
    pub live_inbound_scope: LiveInboundScope,
    /// この run で使えるツール名の許可リスト（#368）。`Some` のとき、可視性と実行の
    /// 両方をここに載る名前だけに絞る（全スロット = dispatcher / gateway own / MCP に効く。
    /// caller/depth ゲートの**上乗せ**で、既存の権限は弱めない）。
    ///
    /// `None`（既定）は無制限で従来どおり。対話ターン・heartbeat・subtask は `None` の
    /// ままで一切変わらない。**sleep 整理ラン（`memory_organize`）だけ**が `Some` を渡し、
    /// 「眠っている間に外へ手が出る」ツール（`execute_shell` / `nostr_run` / `ws_write` 等）を
    /// 落とす。
    pub tool_allowlist: Option<Vec<String>>,
    /// このランのターン（speech / tool_call / tool_result）を生ログ（`memory_sessions`）へ
    /// 記録するか（#393）。既定 `true` = 従来どおり全て記録する。
    ///
    /// `false` にするのは **sleep のメンテナンスラン**（記憶の宣言 `memory_declare` /
    /// タグ整理 `memory_organize`）だけ。あれらは本人が生きた体験をしたターンではなく
    /// **整備作業**であり、記録すると次の宣言ランがそれを材料にして「記憶を整理した」という
    /// 記憶を作り始める（#375 でアイドルのハートビートが topic を量産したのと同じ構造）。
    ///
    /// **落とすのは「記憶の材料としての扱い」だけで、何を行ったかの運用記録は残す**（#393）:
    /// - `llm_logs`: `run_agent_response` が LLM コールごとに ChatRequest 全体（累積した
    ///   messages ＝ ツール結果込み）・応答・`tool_calls`・トークン数・レイテンシを記録する。
    ///   `session_id` でランを特定できる。**このフラグは `llm_logs` の配線に一切触らない。**
    /// - `agent_logs`: 各ランが 1 ラン 1 行の構造化監査（context="sleep"）を自分で書く。
    ///
    /// 対話ターン・heartbeat・subtask は `true` のままで一切変わらない。
    pub persist_turn_logs: bool,
    /// D-1080: the model this whole turn uses (envelopes, output cap, engine). `None` = resolve
    /// once at process entry with session > agent > server default.
    pub pinned_model: Option<String>,
    /// D-1085: a lightweight turn. No per-agent reasoning effort (the provider default
    /// applies). §13.1: its tools are
    /// limited by [`RunRequest::as_lightweight`]; web search follows the agent setting.
    pub lightweight: bool,
    /// D-1085: a provisional (speculative) run. It is not a turn yet: nothing is persisted, and
    /// the depth-0 post-run block (snapshot, memory index build, skill usage) does not run.
    /// LLM metrics carry purpose `provisional`. Set with [`RunRequest::as_provisional`].
    pub provisional: bool,
    /// D-1085 §12: the promotion gate of a provisional run. At a tool outside
    /// [`PROVISIONAL_READ_ONLY_TOOLS`] the run stops without running it and aborts the gate.
    /// From the promotion on, the run's turn logs are recorded: the ones buffered before it first. Set with [`RunRequest::as_provisional`].
    pub promotion_gate: Option<opencrab_core::PromotionGate>,
    /// D-1087: the observer of every tool execution of this run (started, then its terminal
    /// state), in occurrence order. The extgate turn installs one so a connected gateway can
    /// follow what the agent is doing. `None` = nobody observes; the run behaves and records
    /// exactly as before.
    pub tool_event_sink: Option<Arc<dyn ToolEventSink>>,
    /// D-1091: the environment this run's gateway declares for its own binding (name → value).
    /// `execute_shell` passes it to the child verbatim, after the inherited/allow-listed
    /// variables, so an explicit declaration wins. Core interprets neither the names nor the
    /// values; a gateway declares them because only it knows which account the binding is for.
    /// Empty (the default) keeps today's behaviour exactly. Set with [`RunRequest::with_run_env`].
    pub run_env: BTreeMap<String, String>,
    /// D-1151: the origin of the said the work of this run is for. A said's turn uses its own
    /// origin ([`Self::initial_read_origin`]); a completion turn passes the origin of the work it
    /// completes. It is recorded on the `subtask_spawned` row of a work subtask this run starts.
    pub work_origin: Option<String>,
}

/// D-1085 §12: the tools a provisional run may run before its promotion: memory reads and
/// loading tool schemas. Web search is a provider option, not a tool call, and is not gated.
pub const PROVISIONAL_READ_ONLY_TOOLS: &[&str] = &[
    "search_memory_index",
    "retrieve_memory_nodes",
    "browse_memory_index",
    "search_my_history",
    "describe_tools",
];

/// D-1085 §13.1: the tools of a lightweight turn besides the operations its gateway declares
/// (see [`RunRequest::as_lightweight`]): memory reads, subtasks, loading tool schemas, and the
/// owner's instructions update and shell (D-1109). Web
/// search is a provider option and follows the agent setting.
pub const LIGHTWEIGHT_TURN_TOOLS: &[&str] = &[
    "search_memory_index",
    "retrieve_memory_nodes",
    "browse_memory_index",
    "search_my_history",
    "spawn_subtask",
    "cancel_subtask",
    "steer_subtask",
    "describe_tools",
    // D-1109: the owner asks for these in VC too. Both stay owner-only at dispatch.
    "update_instructions",
    "execute_shell",
];

impl RunRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent_id: impl Into<String>,
        agent_name: impl Into<String>,
        session_id: impl Into<String>,
        system_prompt: impl Into<String>,
        conversation: impl Into<String>,
        gateway: impl Into<String>,
        caller: CallerIdentity,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            agent_name: agent_name.into(),
            session_id: session_id.into(),
            system_prompt: system_prompt.into(),
            conversation: conversation.into(),
            gateway: gateway.into(),
            caller,
            gateway_actions: None,
            image_urls: Vec::new(),
            depth: 0,
            trigger_message_id: None,
            on_response_text: None,
            on_continuation_speech: None,
            on_read_origin: None,
            on_partial_text: None,
            initial_read_origin: None,
            completion_sink: None,
            subtask_registry: None,
            reply_target: None,
            live_inbound_scope: LiveInboundScope::AllOthers,
            tool_allowlist: None,
            persist_turn_logs: true,
            pinned_model: None,
            lightweight: false,
            provisional: false,
            promotion_gate: None,
            tool_event_sink: None,
            run_env: BTreeMap::new(),
            work_origin: None,
        }
    }

    /// D-1087: observe every tool execution of this run (see
    /// [`RunRequest::tool_event_sink`]).
    pub fn with_tool_event_sink(mut self, sink: Arc<dyn ToolEventSink>) -> Self {
        self.tool_event_sink = Some(sink);
        self
    }

    /// D-1091: declare this run's per-binding environment (see [`RunRequest::run_env`]).
    pub fn with_run_env(mut self, run_env: BTreeMap<String, String>) -> Self {
        self.run_env = run_env;
        self
    }

    /// D-1151: the origin of the said this run's work is for (see [`RunRequest::work_origin`]).
    pub fn with_work_origin(mut self, origin: Option<String>) -> Self {
        self.work_origin = origin;
        self
    }

    pub fn with_gateway_actions(mut self, ga: Arc<dyn GatewayActions>) -> Self {
        self.gateway_actions = Some(ga);
        self
    }

    pub fn with_image_urls(mut self, urls: Vec<String>) -> Self {
        self.image_urls = urls;
        self
    }

    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_trigger_message_id(mut self, id: impl Into<String>) -> Self {
        self.trigger_message_id = Some(id.into());
        self
    }

    pub fn with_on_response_text(mut self, cb: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        self.on_response_text = Some(cb);
        self
    }

    /// #898: 継続分岐専用の途中発話フック（配送・保存・失敗伝播）を設定する。
    pub fn with_on_continuation_speech(mut self, cb: ContinuationSpeechHook) -> Self {
        self.on_continuation_speech = Some(cb);
        self
    }

    /// #964: LLM request 直前の read state（👀）通知フックを設定する。
    pub fn with_on_read_origin(mut self, cb: ReadOriginHook) -> Self {
        self.on_read_origin = Some(cb);
        self
    }

    /// D-1083: observe each LLM call and deliver released partial text to `cb`.
    pub fn with_on_partial_text(mut self, cb: opencrab_core::PartialTextHook) -> Self {
        self.on_partial_text = Some(cb);
        self
    }

    /// #964: 初回 LLM request に含まれる発端 said の origin を設定する。
    pub fn with_initial_read_origin(mut self, origin: impl Into<String>) -> Self {
        self.initial_read_origin = Some(origin.into());
        self
    }

    /// 非ブロック自動 dispatch（RFC #152 S3a）を有効化する。`sink` は完了再注入の
    /// gateway 別配送口（Discord=LoopEvent / Nostr=reply ...）。`registry` は走行中
    /// subtask の共有 registry（None なら run 内でフレッシュ生成）。
    ///
    /// 「dispatch は有効にしたいが即時の再注入は不要」な経路（heartbeat 等）は
    /// `sink` に `Arc::new(NoopCompletionSink)` を渡せばよい（完了本文は
    /// `settle_completed` が DB へ永続化するので、次 tick の会話再構築で拾える）。
    pub fn with_dispatch(
        mut self,
        registry: Option<SubtaskRegistry>,
        sink: Arc<dyn SubtaskCompletionSink>,
    ) -> Self {
        self.completion_sink = Some(sink);
        self.subtask_registry = registry;
        self
    }

    /// inbound メッセージの返信先（gateway 不透明 token）を渡す（#167）。
    ///
    /// dispatch 有効時（`with_dispatch`）に `SubtaskToolDispatcher` へ引き継がれ、
    /// dispatch した subtask の `SpawnedSubtask.reply_target` に載る。settle 時に
    /// `SubtaskSettled.reply_target` として sink へ届くため、session_id から返信先を
    /// 復元できない gateway（Nostr の event id など）でも完了を返信できる。
    /// Discord のように session_id から復元する gateway は呼ばなくてよい。
    pub fn with_reply_target(mut self, reply_target: impl Into<String>) -> Self {
        self.reply_target = Some(reply_target.into());
        self
    }

    /// 走行中注入（#289）の対象範囲を指定する（#323 / B2）。既定は `AllOthers`。
    /// Nostr の inbound は返信中の相手（`OnlySpeaker`）に、resume は `Silent` に絞る。
    pub fn with_live_inbound_scope(mut self, scope: LiveInboundScope) -> Self {
        self.live_inbound_scope = scope;
        self
    }

    /// この run のツール許可リストを指定する（#368）。`Some` のとき可視性と実行の両方を
    /// 渡した名前だけに絞る（全スロットに効く / caller ゲートの上乗せ）。既定 `None`（無制限）。
    /// sleep 整理ランだけが使う。
    pub fn with_tool_allowlist(mut self, tools: Vec<String>) -> Self {
        self.tool_allowlist = Some(tools);
        self
    }

    /// このランのターンを生ログ（`memory_sessions`）へ**記録しない**（#393）。
    ///
    /// sleep のメンテナンスラン（`memory_declare` / `memory_organize`）専用。詳細と理由は
    /// [`RunRequest::persist_turn_logs`] を参照。
    pub fn without_turn_logs(mut self) -> Self {
        self.persist_turn_logs = false;
        self
    }

    /// D-1080: pins the model resolved at turn start for the whole turn.
    pub fn with_pinned_model(mut self, model: impl Into<String>) -> Self {
        self.pinned_model = Some(model.into());
        self
    }

    /// D-1085: marks this run as a lightweight turn (see [`RunRequest::lightweight`]).
    /// §13.1: its tool allowlist becomes [`LIGHTWEIGHT_TURN_TOOLS`] plus every operation the
    /// run's own gateway ([`RunRequest::gateway_actions`]) declares, within any allowlist the
    /// run already has.
    pub fn as_lightweight(mut self) -> Self {
        self.lightweight = true;
        let mut tools: Vec<String> = LIGHTWEIGHT_TURN_TOOLS
            .iter()
            .map(|name| name.to_string())
            .collect();
        if let Some(gateway) = &self.gateway_actions {
            tools.extend(gateway.definitions().into_iter().map(|def| def.name));
        }
        if let Some(existing) = &self.tool_allowlist {
            tools.retain(|name| existing.contains(name));
        }
        self.tool_allowlist = Some(tools);
        self
    }

    /// D-1085: marks this run as provisional (see [`RunRequest::provisional`]); `gate` decides
    /// its promotion (see [`RunRequest::promotion_gate`]).
    pub fn as_provisional(mut self, gate: opencrab_core::PromotionGate) -> Self {
        self.provisional = true;
        self.promotion_gate = Some(gate);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> RunRequest {
        RunRequest::new(
            "a1",
            "persona",
            "s1",
            "sys",
            "conv",
            "discord",
            CallerIdentity::Owner,
        )
    }

    /// 既定は「記録する」。対話ターン・heartbeat・subtask は `new` のままなので、
    /// #393 の追加でそれらの生ログが落ちないことをここで固定する。
    #[test]
    fn turn_logs_are_persisted_by_default() {
        assert!(req().persist_turn_logs);
    }

    /// opt-out はメンテナンスラン用の明示的な 1 手だけ（#393）。
    #[test]
    fn without_turn_logs_opts_out() {
        assert!(!req().without_turn_logs().persist_turn_logs);
    }
}
