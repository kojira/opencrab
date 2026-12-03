// ---- 時間トリガー（#455 / #612）: 間隔（@every）も定時（cron）も同じ 1 行。同じセッションに
// 複数登録でき、行ごとに message（発火時のプロンプト）を持つ。エージェントは自分の全セッションの
// スケジュールを扱える（D-1147）。
fn get_my_schedules_definition() -> GatewayActionDef {
    GatewayActionDef {
                name: "get_my_schedules".to_string(),
                class: opencrab_gateway::ToolClass { dispatch: opencrab_gateway::DispatchMode::MainTurn, sub_engine: opencrab_gateway::SubEngineAccess::NotExposed, sharing: opencrab_gateway::ToolSharing::AgentBound },
                description: "自分（呼び出し元エージェント）の定時実行スケジュールを、自分の全セッション分まとめて一覧で読み出す。session_id を渡すとそのセッションのものだけに絞る。応答の current_session_id がいま話しているセッション。各要素: id、session_id（発火するセッション）、session_title（セッション名。無ければ null）、is_current_session、cron_expr（cron 式、@every 形式、または一回だけの予定なら @at <時刻>）、one_shot（一回だけの予定なら true）、timezone、message（発火時に自分へ渡される指示文）、enabled、next_fire_at（次に発火する予定時刻。照会時に anchor と最終発火時刻から算出する UTC の RFC3339 文字列。無効・式が不正・発火済みの一回だけの予定などでは null）、gated / gated_reason（enabled なのに発火しない状態とその理由）、anchor_at / last_fired_at。他のエージェントのスケジュールは読めない。「毎朝 7 時」のような定時実行も「30 分ごと」のような定期（間隔）実行も同じスケジュールで表す（@every 形式が定期実行）。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "session_id": {
                            "type": "string",
                            "description": "このセッションのスケジュールだけを返す。省略すると全セッション分。"
                        }
                    }
                }),
            }
}

fn set_my_schedule_definition() -> GatewayActionDef {
    GatewayActionDef {
                name: "set_my_schedule".to_string(),
                class: opencrab_gateway::ToolClass { dispatch: opencrab_gateway::DispatchMode::Inline, sub_engine: opencrab_gateway::SubEngineAccess::NotExposed, sharing: opencrab_gateway::ToolSharing::AgentBound },
                description: "自分（呼び出し元エージェント）の定時実行スケジュールを登録する。登録先は既定でいま話しているセッション。session_id を渡すと自分の別のセッション（get_my_schedules の session_id など）に登録でき、発火はそのセッションで起きる。登録できるのは自分の、発火経路のあるセッションだけ。定時実行も定期（間隔）実行もこのツールで登録する。同じセッションに複数登録でき、スケジュールごとに message を持つ。cron_expr は「標準 5 フィールド cron」（例: `0 7 * * *` = 毎朝 7 時、`0 */3 * * *` = 3 時間ごとの 0 分）か「@every 形式」（例: `@every 30m`、`@every 3h`、`@every 1h30m`）で指定する。間隔実行は `@every 30m` のように書く。timezone は cron の評価に使う IANA 名で、省略時は Asia/Tokyo。message は発火時に自分へ渡される指示文（例: ニュースを巡回して要約を書く）。cron 式が不正なら登録は拒否され、その場でエラーが返る（実行時に黙って発火しないことはない）ので、エラーが出たら直して呼び直すこと。enabled は省略時 true（登録するとそのまま定期実行が始まる）。登録直後から次回発火時刻が算出され、再起動を待たず即時に反映される。登録直後に即発火はしない（最初の発火は次のスロット）。今すぐ試したいなら run_my_schedule を使う（オーナー / co_agent のみ）。一回だけ発火させたいときは cron_expr の代わりに at に時刻を渡す（例: at=\"2026-11-26 09:00\"。timezone の時刻として読む。RFC3339 でもよい）。一回だけの予定は発火すると自動で無効になる（自分で止めなくてよい）。過ぎた時刻は登録できない。session_id を渡せば自分の別のセッションで発火させられる。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "cron_expr": {
                            "type": "string",
                            "description": "繰り返しの予定。標準 5 フィールド cron（例: 0 7 * * *）または @every 形式（例: @every 3h / @every 1h30m）。at と同時には指定しない。"
                        },
                        "at": {
                            "type": "string",
                            "description": "一回だけの予定の時刻（例: 2026-11-26 09:00 を timezone の時刻として読む。2026-11-26T09:00:00+09:00 も可）。発火すると自動で無効になる。cron_expr と同時には指定しない。"
                        },
                        "message": {
                            "type": "string",
                            "description": "発火時に自分へ渡される指示文。"
                        },
                        "enabled": {
                            "type": "boolean",
                            "description": "有効にするか。省略時 true（登録すると定期実行が始まる）。false で登録だけして止めておける。"
                        },
                        "timezone": {
                            "type": "string",
                            "description": "cron と at の時刻を読むタイムゾーン（IANA 名・例 Asia/Tokyo）。省略時 Asia/Tokyo。@every では未使用。"
                        },
                        "session_id": {
                            "type": "string",
                            "description": "登録先にする自分のセッション。省略するといま話しているセッション。"
                        }
                    },
                    "required": ["message"]
                }),
            }
}

// 更新・削除（#477）。set_my_schedule は (session, cron, message) キーの冪等作成なので、
// 既存スケジュールの cron/message を「変える」経路が無い（別行になる）。id 指定の
// update/delete でそれを塞ぐ。id は get_my_schedules が返したもの。自分のどのセッションの
// id でもよく、**他エージェントの id は触れない**（所属チェック）。
fn update_my_schedule_definition() -> GatewayActionDef {
    GatewayActionDef {
                name: "update_my_schedule".to_string(),
                class: opencrab_gateway::ToolClass { dispatch: opencrab_gateway::DispatchMode::Inline, sub_engine: opencrab_gateway::SubEngineAccess::NotExposed, sharing: opencrab_gateway::ToolSharing::AgentBound },
                description: "自分（呼び出し元エージェント）の定時実行スケジュールを、id 指定で部分更新する。id は get_my_schedules が返したもの（自分のどのセッションのものでもよい。変更はそのスケジュールのセッションに効く。他のエージェントのスケジュールは触れない）。変更したい項目だけ渡す（省略した項目は現在の値を保つ）: cron_expr（cron 式または @every 形式に変える＝間隔を変える）、at（一回だけの予定の時刻を変える。繰り返しの予定に渡すと一回だけの予定になる）、message（発火時の指示文を変える）、timezone、enabled（false にすると止まるが行は残る＝履歴が追える。true で再開）。cron_expr / timezone を変えたときや無効→有効に変えたときは、次回発火が「今」を起点に取り直される。cron 式が不正ならその場でエラーが返る（直して呼び直すこと）。変更項目を 1 つも指定しない呼び出しは拒否される。完全に消したいなら delete_my_schedule を使う。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "integer",
                            "description": "更新するスケジュールの id（get_my_schedules が返した値）。"
                        },
                        "cron_expr": {
                            "type": "string",
                            "description": "新しい cron 式（例: 0 7 * * *）または @every 形式（例: @every 6h）。省略すると現在の値を保つ。"
                        },
                        "at": {
                            "type": "string",
                            "description": "一回だけの予定の新しい時刻（例: 2026-11-26 09:00）。cron_expr と同時には指定しない。省略すると現在の値を保つ。"
                        },
                        "message": {
                            "type": "string",
                            "description": "発火時に自分へ渡される新しい指示文。省略すると現在の値を保つ。"
                        },
                        "timezone": {
                            "type": "string",
                            "description": "cron の評価に使うタイムゾーン（IANA 名・例 Asia/Tokyo）。省略すると現在の値を保つ。"
                        },
                        "enabled": {
                            "type": "boolean",
                            "description": "有効にするか。false で止める（行は残り履歴が追える）。true で再開。省略すると現在の値を保つ。"
                        }
                    },
                    "required": ["id"]
                }),
            }
}

fn delete_my_schedule_definition() -> GatewayActionDef {
    GatewayActionDef {
                name: "delete_my_schedule".to_string(),
                class: opencrab_gateway::ToolClass { dispatch: opencrab_gateway::DispatchMode::Inline, sub_engine: opencrab_gateway::SubEngineAccess::NotExposed, sharing: opencrab_gateway::ToolSharing::AgentBound },
                description: "自分（呼び出し元エージェント）の定時実行スケジュールを、id 指定で削除する。id は get_my_schedules が返したもの（自分のどのセッションのものでもよい。他のエージェントのスケジュールは削除できない）。行ごと消えるので履歴は残らない。止めるだけで履歴を残したいなら、代わりに update_my_schedule に enabled=false を渡すこと。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "integer",
                            "description": "削除するスケジュールの id（get_my_schedules が返した値）。"
                        }
                    },
                    "required": ["id"]
                }),
            }
}


// #612 D2: 時間を待たずに自分のスケジュールを手動発火する（オーナー / co_agent 限定）。
// 定時発火と同じ経路を通り、last_fired_at は更新しない（定時発火の位相を保つ）。
fn run_my_schedule_definition() -> GatewayActionDef {
    GatewayActionDef {
                name: "run_my_schedule".to_string(),
                class: opencrab_gateway::ToolClass { dispatch: opencrab_gateway::DispatchMode::Inline, sub_engine: opencrab_gateway::SubEngineAccess::NotExposed, sharing: opencrab_gateway::ToolSharing::AgentBound },
                description: "自分（呼び出し元エージェント）の定時実行スケジュールを、id 指定で、次の発火時刻を待たずに今すぐ手動で発火する。id は get_my_schedules が返したもの（自分のどのセッションのものでもよい。他のエージェントのスケジュールは発火できない）。テストや動作確認に使う（定時発火とまったく同じ経路を通る）。実際のターンはそのスケジュールのセッションで走り、いまのセッションなら今のターンが終わってから走る（すぐに投げて返る）。定時発火の位相をずらさないため last_fired_at は更新しない（次回の定期発火時刻は変わらない）。一回だけの予定に使っても無効にはならず、予定の時刻にまた発火する。オーナーまたは co_agent のみ実行できる。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "integer",
                            "description": "発火するスケジュールの id（get_my_schedules が返した値）。"
                        }
                    },
                    "required": ["id"]
                }),
            }
}
