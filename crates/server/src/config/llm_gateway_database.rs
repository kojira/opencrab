#[derive(Debug, Deserialize, Clone)]
pub struct LlmConfig {
    #[serde(default = "default_provider")]
    pub default_provider: String,
    #[serde(default = "default_model")]
    pub default_model: String,
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
    #[serde(default)]
    pub fallback: FallbackConfig,
    #[serde(default)]
    pub aliases: HashMap<String, AliasConfig>,
    /// 高水位比: `input_high = min(floor(W * この比), A)`。既定 0.50。
    #[serde(default = "default_compaction_ratio")]
    pub compaction_ratio: f64,
    /// 低水位比: `input_low = min(floor(W * この比), floor(A / 2))`。既定 0.25。
    #[serde(default = "default_input_low_ratio")]
    pub input_low_ratio: f64,
    /// 絶対上限 A（token）。較正前は 80_000（85–90K 劣化開始点より安全側）。
    #[serde(default = "default_absolute_input_cap")]
    pub absolute_input_cap: usize,
    /// Memory Index の個別上限（token）。会話の余りを暗黙に流用しない。
    #[serde(default = "default_memory_index_token_cap")]
    pub memory_index_token_cap: usize,
    /// functions の個別上限（token）。縮約せず、超過は `context_budget_exhausted`。
    #[serde(default = "default_functions_token_cap")]
    pub functions_token_cap: usize,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            default_provider: "openai".to_string(),
            default_model: "gpt-4o".to_string(),
            providers: HashMap::new(),
            fallback: FallbackConfig::default(),
            aliases: HashMap::new(),
            compaction_ratio: default_compaction_ratio(),
            input_low_ratio: default_input_low_ratio(),
            absolute_input_cap: default_absolute_input_cap(),
            memory_index_token_cap: default_memory_index_token_cap(),
            functions_token_cap: default_functions_token_cap(),
        }
    }
}

fn default_compaction_ratio() -> f64 {
    opencrab_core::context_budget::DEFAULT_INPUT_HIGH_RATIO
}

fn default_input_low_ratio() -> f64 {
    opencrab_core::context_budget::DEFAULT_INPUT_LOW_RATIO
}

fn default_absolute_input_cap() -> usize {
    opencrab_core::context_budget::DEFAULT_ABSOLUTE_CAP_A
}

fn default_memory_index_token_cap() -> usize {
    opencrab_core::context_budget::DEFAULT_MEMORY_INDEX_TOKEN_CAP
}

fn default_functions_token_cap() -> usize {
    opencrab_core::context_budget::DEFAULT_FUNCTIONS_TOKEN_CAP
}

fn default_provider() -> String {
    "openai".to_string()
}
fn default_model() -> String {
    "gpt-4o".to_string()
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct ProviderConfig {
    /// API 形式（どのクライアント実装で喋るか）。セクションキーが「名乗り名」
    /// （接続先の実体）であるのに対し、これは「形式」を表す。省略時はセクション
    /// キーと同値とみなす（`build_llm_router` の解決規則）。同じ形式の接続先を
    /// 別名で 2 つ以上持てるようにするための分離。
    #[serde(default, rename = "type")]
    pub provider_type: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub organization: String,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub site_url: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub binary_path: String,
    /// 起動引数（ACP 等、コマンド + フラグでプロバイダを起こすもの向け）。
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub sandbox: String,
    #[serde(default)]
    pub working_dir: String,
    #[serde(default = "default_codex_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub auth_file: String,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default)]
    pub include_reasoning_encrypted_content: bool,
    /// `type = "openai"` の接続先へ Anthropic のプロンプトキャッシュ目印（`cache_control`）を
    /// 載せる（D-1056）。hermit-shell のように Anthropic へ中継する接続先だけで true にする。
    /// 本物の OpenAI は未知パラメータとして 400 を返すので既定 false。
    #[serde(default)]
    pub anthropic_cache_control: bool,
    /// 同じ文字ばかりになった出力を途中で打ち切る（D-1158）。`type = "chatgpt"` だけが使う。
    /// 省略時は既定値で有効。`enabled = false` で止める。
    #[serde(default)]
    pub repetition_guard: RepetitionGuardSettings,
    /// 応答が何も届かない（サーバの keep-alive も無い）まま この秒数たったら諦めて、router の
    /// リトライに回す（D-1160）。`type = "chatgpt"` だけが使う。0 で見張らない。既定は実測
    /// （長考中も 5 秒ごとに keep-alive が届き、最大の間隔は 5.0 秒）の 6 倍。
    #[serde(default = "default_stall_timeout")]
    pub stall_timeout_secs: u64,
    /// D-1162: the most image data (MB) one request to a `type = "openai"` endpoint may carry.
    /// Images a turn looked at are sent again on every call of the turn; beyond this, the oldest
    /// are dropped (the newest message's images always stay). `0`: no limit. The default stays
    /// under hermit-shell's 32MB body limit with room for the conversation.
    #[serde(default = "default_max_request_image_mb")]
    pub max_request_image_mb: usize,
}

fn default_max_request_image_mb() -> usize {
    24
}

fn default_stall_timeout() -> u64 {
    30
}

fn default_codex_timeout() -> u64 {
    300
}

/// `[llm.providers.<name>.repetition_guard]`（D-1158）。既定値は本番の記録（普通の出力
/// 17,305 件、SVG・音符 586 件、暴走 20 件）で、普通の出力と SVG・音符を止めずに暴走を
/// すべて止める値として選んだ。
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct RepetitionGuardSettings {
    pub enabled: bool,
    /// この文字数を超えてから判定を始める。
    pub min_chars: usize,
    /// 直近この文字数で文字の散らばりを測る。
    pub window_chars: usize,
    /// この文字数ごとに測り直す。
    pub check_every_chars: usize,
    /// 数字以外の文字のエントロピー（ビット）がこれ未満なら止める。
    pub min_entropy_bits: f64,
    /// 数字の割合が `max_digit_ratio` 以下で、エントロピーがこれ未満なら止める。
    pub low_digit_min_entropy_bits: f64,
    pub max_digit_ratio: f64,
    /// 窓の中の数字以外の文字がこれ未満なら判定しない。
    pub min_non_digit_chars: usize,
}

impl Default for RepetitionGuardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            min_chars: 100,
            window_chars: 800,
            check_every_chars: 20,
            min_entropy_bits: 1.5,
            low_digit_min_entropy_bits: 3.8,
            max_digit_ratio: 0.05,
            min_non_digit_chars: 50,
        }
    }
}

impl RepetitionGuardSettings {
    pub fn to_guard(&self) -> Option<opencrab_llm::RepetitionGuardConfig> {
        self.enabled.then_some(opencrab_llm::RepetitionGuardConfig {
            min_chars: self.min_chars,
            window_chars: self.window_chars,
            check_every_chars: self.check_every_chars,
            min_entropy_bits: self.min_entropy_bits,
            low_digit_min_entropy_bits: self.low_digit_min_entropy_bits,
            max_digit_ratio: self.max_digit_ratio,
            min_non_digit_chars: self.min_non_digit_chars,
        })
    }
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct FallbackConfig {
    #[serde(default)]
    pub chain: Vec<String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct AliasConfig {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct GatewayConfig {
    #[serde(default)]
    pub rest: RestGatewayConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RestGatewayConfig {
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for RestGatewayConfig {
    fn default() -> Self {
        Self { port: 8080 }
    }
}

fn default_port() -> u16 {
    8080
}

#[derive(Debug, Deserialize, Clone)]
pub struct DatabaseConfig {
    #[serde(default = "default_db_path")]
    pub path: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_db_path(),
        }
    }
}

fn default_db_path() -> String {
    "data/opencrab.db".to_string()
}

