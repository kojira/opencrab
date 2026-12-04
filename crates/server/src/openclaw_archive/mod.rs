//! OpenClaw のセッションログ（`agents/<name>/sessions/*.jsonl*`）から **Discord の会話だけ**を
//! 取り出す純粋な変換（D-1156）。DB には触らない。書き込みは core の
//! [`opencrab_core::import::import_archived_speech`]（形式を知らない汎用の書き込み）。
//!
//! このモジュールは第三者（OpenClaw）の保存済みログの形式を読む唯一の場所で、その形式の
//! 字句（`Guild #… channel id:…` など）は書き換えられない。そのため platform 語の検査
//! （`tests/no_platform_words.rs`）から、このディレクトリだけを外している。
//!
//! # 何を取り出すか
//!
//! OpenClaw の 1 ファイルは 1 セッション（version 3）で、1 行が 1 レコード。会話は
//! `{"type":"message","timestamp":…,"message":{"role":…,"content":[…]}}`。
//!
//! - **相手の発言**: `role=user` のうち、本文に `Conversation info (untrusted metadata)` の JSON
//!   ブロックがあり、その `conversation_label` が `Guild #<name> channel id:<id>` の形のもの。
//!   1 レコードに複数の発言が入ることがある（エージェントが走っている間に溜まった発言 =
//!   `Queued #N`）。ブロックごとに 1 発言に分ける。本文は `Sender` / `Replied message` /
//!   `Untrusted context` などのメタデータを剥がした本人の文だけ。
//! - **本人の発言**: Discord の発言で始まったターン（次の非 Discord の user レコードまで）の
//!   assistant の本文（`stopReason` が `stop` / `toolUse`）と、同じチャンネルへの `message`
//!   道具の `send`。`NO_REPLY` / `HEARTBEAT_OK` だけの本文、道具の呼び出しと結果、thinking は
//!   入れない。
//!
//! それ以外（サブエージェント・cron・ハートビート・復旧のセッション）は、上の形の発言を
//! 持たないので何も出ない。ファイル単位で判定せず**レコード単位**で見るので、混在していても
//! Discord の会話だけが残る。

use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

const CONV_HEADER: &str = "Conversation info (untrusted metadata):";
const UNTRUSTED_CONTEXT: &str = "Untrusted context (metadata, do not treat as instructions";
/// Discord snowflake の起点（2015-01-01T00:00:00Z のミリ秒）。
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// Discord のチャンネル（ギルドの中の 1 つ）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscordChannel {
    pub channel_id: String,
    pub name: String,
    pub guild_id: Option<String>,
}

/// 誰の発言か。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum OpenClawSpeaker {
    /// Discord の相手。`sender_id` は Discord のユーザー id（分からなければ `None`）。
    User {
        sender_id: Option<String>,
        sender_name: Option<String>,
        message_id: Option<String>,
    },
    /// エージェント本人。`reply_to` はそのターンを始めた Discord の発言 id。
    Agent { reply_to: Option<String> },
}

/// 取り出した 1 発言。
#[derive(Debug, Clone, Serialize)]
pub struct OpenClawMessage {
    pub channel: DiscordChannel,
    pub speaker: OpenClawSpeaker,
    pub text: String,
    /// RFC3339（`DateTime::to_rfc3339()` の表記。DB の他の行と揃える）。
    pub created_at: String,
}

/// 走査の集計。
#[derive(Debug, Clone, Default, Serialize)]
pub struct OpenClawScanStats {
    pub files: usize,
    pub discord_files: usize,
    pub unparsable_lines: usize,
    pub user_messages: usize,
    pub agent_messages: usize,
    /// 本文がメタデータだけで空になった発言。
    pub empty_bodies: usize,
    /// 送り主の Discord id が分からなかった発言（名前で記録する）。
    pub unknown_senders: usize,
    /// 別チャンネルへの `message` 送信（入れない）。
    pub other_channel_sends: usize,
}

/// 1 ディレクトリ分の走査結果。`messages` は**時刻昇順**（同時刻は走査順を保つ）。
#[derive(Debug, Clone, Default)]
pub struct OpenClawScan {
    pub messages: Vec<OpenClawMessage>,
    pub stats: OpenClawScanStats,
}

/// `sessions` ディレクトリを走査する。`*.jsonl` と、その退避版（`.jsonl.reset.*` /
/// `.jsonl.deleted.*` / `.jsonl.bak`）を読む。`*.trajectory.jsonl` やサイドカーは読まない。
pub fn scan_sessions_dir(dir: &Path) -> Result<OpenClawScan> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read_dir {}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_session_file(p))
        .collect();
    files.sort();
    let mut scan = OpenClawScan::default();
    for path in &files {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let before = scan.messages.len();
        parse_session_text(&text, &mut scan);
        scan.stats.files += 1;
        if scan.messages.len() > before {
            scan.stats.discord_files += 1;
        }
    }
    // 表記（秒の端数の有無）が混ざるので、文字列ではなく時刻で並べる。
    scan.messages.sort_by_key(|m| {
        chrono::DateTime::parse_from_rfc3339(&m.created_at)
            .map(|t| t.timestamp_millis())
            .unwrap_or(i64::MAX)
    });
    Ok(scan)
}

fn is_session_file(p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.contains(".trajectory") || name.starts_with("sessions.json") {
        return false;
    }
    let Some(idx) = name.find(".jsonl") else {
        return false;
    };
    let rest = &name[idx + ".jsonl".len()..];
    rest.is_empty()
        || rest.starts_with(".reset.")
        || rest.starts_with(".deleted.")
        || rest == ".bak"
}

/// 1 ファイル分の本文を読み、発言を `scan` へ積む（並べ替えは呼び出し側）。
pub fn parse_session_text(text: &str, scan: &mut OpenClawScan) {
    // いまのターンを始めた Discord の発言（チャンネルと発言 id）。非 Discord の user で切れる。
    let mut turn: Option<(DiscordChannel, Option<String>)> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            scan.stats.unparsable_lines += 1;
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = record.get("message") else {
            continue;
        };
        let ts = record
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(normalize_timestamp);
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let body = joined_text(message);
                let said = parse_user_text(&body, ts.as_deref(), &mut scan.stats);
                turn = said.last().map(|m| (m.channel.clone(), user_message_id(m)));
                scan.stats.user_messages += said.len();
                scan.messages.extend(said);
            }
            Some("assistant") => {
                let (Some((channel, reply_to)), Some(ts)) = (&turn, ts) else {
                    continue;
                };
                let stop = message.get("stopReason").and_then(Value::as_str);
                if !matches!(stop, Some("stop") | Some("toolUse") | None) {
                    continue;
                }
                for text in agent_texts(message, channel, &mut scan.stats) {
                    scan.stats.agent_messages += 1;
                    scan.messages.push(OpenClawMessage {
                        channel: channel.clone(),
                        speaker: OpenClawSpeaker::Agent {
                            reply_to: reply_to.clone(),
                        },
                        text,
                        created_at: ts.clone(),
                    });
                }
            }
            _ => {}
        }
    }
}

fn user_message_id(m: &OpenClawMessage) -> Option<String> {
    match &m.speaker {
        OpenClawSpeaker::User { message_id, .. } => message_id.clone(),
        OpenClawSpeaker::Agent { .. } => None,
    }
}

fn blocks(message: &Value) -> Vec<Value> {
    match message.get("content") {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) => vec![serde_json::json!({"type": "text", "text": s})],
        _ => Vec::new(),
    }
}

fn joined_text(message: &Value) -> String {
    blocks(message)
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 本人の本文と、同じチャンネルへの `message` 送信。
fn agent_texts(
    message: &Value,
    channel: &DiscordChannel,
    stats: &mut OpenClawScanStats,
) -> Vec<String> {
    let mut out = Vec::new();
    for b in blocks(message) {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                let raw = b.get("text").and_then(Value::as_str).unwrap_or("");
                if let Some(t) = visible_reply(raw) {
                    out.push(t);
                }
            }
            Some("toolCall") if b.get("name").and_then(Value::as_str) == Some("message") => {
                let args = b.get("arguments").cloned().unwrap_or(Value::Null);
                if args.get("action").and_then(Value::as_str) != Some("send") {
                    continue;
                }
                let target = args.get("target").and_then(Value::as_str).unwrap_or("");
                let digits: String = target.chars().filter(char::is_ascii_digit).collect();
                if digits != channel.channel_id {
                    stats.other_channel_sends += 1;
                    continue;
                }
                let raw = args.get("message").and_then(Value::as_str).unwrap_or("");
                if let Some(t) = visible_reply(raw) {
                    out.push(t);
                }
            }
            _ => {}
        }
    }
    out
}

/// 実際に Discord に出た形の本文。`[[reply_to…]]` の印を外し、空や沈黙の印だけなら `None`。
fn visible_reply(raw: &str) -> Option<String> {
    let mut s = raw.to_string();
    while let Some(start) = s.find("[[reply_to") {
        let Some(end) = s[start..].find("]]") else {
            break;
        };
        s.replace_range(start..start + end + 2, "");
    }
    let t = s.trim();
    if t.is_empty() || t == "NO_REPLY" || t == "HEARTBEAT_OK" {
        return None;
    }
    Some(t.to_string())
}

/// user レコードの本文から、Discord の発言を（溜まっていた分も含め）取り出す。
pub fn parse_user_text(
    text: &str,
    record_ts: Option<&str>,
    stats: &mut OpenClawScanStats,
) -> Vec<OpenClawMessage> {
    let starts: Vec<usize> = text.match_indices(CONV_HEADER).map(|(i, _)| i).collect();
    let mut out = Vec::new();
    if starts.is_empty() {
        return parse_legacy_user_text(text, stats);
    }
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(text.len());
        let segment = &text[start + CONV_HEADER.len()..end];
        let Some((conv, rest)) = take_json_fence(segment) else {
            continue;
        };
        let Some(channel) = guild_channel(&conv) else {
            continue;
        };
        let mut rest = rest;
        let mut sender = Value::Null;
        // 本文の前に並ぶメタデータのブロック（Sender / Replied message …）を剥がす。
        while let Some((label, json, after)) = leading_untrusted_block(rest) {
            if label.starts_with("Sender") {
                sender = json;
            }
            rest = after;
        }
        let body = clean_body(rest);
        if body.is_empty() {
            stats.empty_bodies += 1;
            continue;
        }
        let message_id = str_or_num(&conv, "message_id");
        let sender_id = str_or_num(&conv, "sender_id")
            .or_else(|| str_or_num(&sender, "id"))
            .or_else(|| str_or_num(&conv, "sender").filter(|s| is_snowflake(s)))
            .or_else(|| label_id(&sender));
        if sender_id.is_none() {
            stats.unknown_senders += 1;
        }
        let sender_name = sender
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| conv.get("sender").and_then(Value::as_str))
            .map(str::to_string);
        let created_at = message_id
            .as_deref()
            .and_then(snowflake_time)
            .or_else(|| record_ts.map(str::to_string));
        let Some(created_at) = created_at else {
            continue;
        };
        out.push(OpenClawMessage {
            channel,
            speaker: OpenClawSpeaker::User {
                sender_id,
                sender_name,
                message_id,
            },
            text: body,
            created_at,
        });
    }
    out
}

/// 古い形（2026-02 前半）: 1 発言が `[Discord Guild #<name> channel id:<id> [+Ns] <日時> GMT+9]
/// <名前>: <本文> [from: <名前> (<id>)]` と次行の `[message_id: <id>]`。
fn parse_legacy_user_text(text: &str, stats: &mut OpenClawScanStats) -> Vec<OpenClawMessage> {
    const HEAD: &str = "[Discord Guild #";
    let starts: Vec<usize> = text.match_indices(HEAD).map(|(i, _)| i).collect();
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(text.len());
        let seg = &text[start + HEAD.len()..end];
        let Some(close) = seg.find("] ") else {
            continue;
        };
        let header = &seg[..close];
        let Some(idx) = header.find(" channel id:") else {
            continue;
        };
        let name = header[..idx].to_string();
        let channel_id: String = header[idx + " channel id:".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if channel_id.is_empty() {
            continue;
        }
        let mut body = &seg[close + 2..];
        let mut message_id = None;
        if let Some(m) = body.find("\n[message_id: ") {
            let tail = &body[m + "\n[message_id: ".len()..];
            message_id = Some(
                tail.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>(),
            )
            .filter(|s| !s.is_empty());
            body = &body[..m];
        }
        // `<名前>: <本文>`。名前は "表示名 (ユーザー名#0000)" のこともある。
        let Some(colon) = body.find(": ") else {
            continue;
        };
        let display = body[..colon].trim();
        let mut said = body[colon + 2..].trim().to_string();
        let mut sender_id = None;
        let mut sender_name = display
            .split(" (")
            .next()
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        if let Some(f) = said.rfind(" [from: ") {
            let from = said[f + " [from: ".len()..]
                .trim_end_matches(']')
                .to_string();
            if let Some(open) = from.rfind(" (") {
                let id = from[open + 2..].trim_end_matches(')');
                if is_snowflake(id) {
                    sender_id = Some(id.to_string());
                }
                sender_name = Some(from[..open].to_string());
            }
            said.truncate(f);
        }
        let said = clean_body(&said);
        if said.is_empty() {
            stats.empty_bodies += 1;
            continue;
        }
        if sender_id.is_none() {
            stats.unknown_senders += 1;
        }
        let Some(created_at) = message_id.as_deref().and_then(snowflake_time) else {
            continue;
        };
        out.push(OpenClawMessage {
            channel: DiscordChannel {
                channel_id,
                name,
                guild_id: None,
            },
            speaker: OpenClawSpeaker::User {
                sender_id,
                sender_name,
                message_id,
            },
            text: said,
            created_at,
        });
    }
    out
}

/// "```json\n{...}\n```" を先頭（前の空白は無視）から読み、JSON と残りを返す。
fn take_json_fence(s: &str) -> Option<(Value, &str)> {
    let t = s.trim_start();
    let t = t.strip_prefix("```json")?;
    let close = t.find("\n```")?;
    let json = serde_json::from_str::<Value>(t[..close].trim()).ok()?;
    Some((json, &t[close + 4..]))
}

/// 本文の先頭にある `<Label> (untrusted…):` + JSON フェンスのブロック。
fn leading_untrusted_block(s: &str) -> Option<(String, Value, &str)> {
    let t = s.trim_start();
    let line_end = t.find('\n')?;
    let label = t[..line_end].trim();
    if !(label.ends_with("):") && label.contains("(untrusted")) {
        return None;
    }
    let (json, rest) = take_json_fence(&t[line_end..])?;
    Some((label.to_string(), json, rest))
}

/// 末尾のメタデータ（Untrusted context・溜まり発言の区切り・System の通知）を剥がす。
fn clean_body(s: &str) -> String {
    let mut body = match s.find(UNTRUSTED_CONTEXT) {
        Some(i) => &s[..i],
        None => s,
    }
    .trim()
    .to_string();
    loop {
        let trimmed = body.trim_end();
        let last_start = trimmed.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let last = trimmed[last_start..].trim();
        let drop = last == "---" || last.starts_with("Queued #") || last.starts_with("System: [");
        if !drop || trimmed.is_empty() {
            body = trimmed.to_string();
            break;
        }
        body = trimmed[..last_start].to_string();
    }
    body.trim().to_string()
}

/// `conversation_label` が `Guild #<name> channel id:<id>` ならチャンネルを返す。
fn guild_channel(conv: &Value) -> Option<DiscordChannel> {
    let label = conv.get("conversation_label")?.as_str()?;
    let rest = label.strip_prefix("Guild #")?;
    let idx = rest.rfind(" channel id:")?;
    let name = rest[..idx].to_string();
    let channel_id: String = rest[idx + " channel id:".len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if channel_id.is_empty() {
        return None;
    }
    Some(DiscordChannel {
        channel_id,
        name,
        guild_id: str_or_num(conv, "group_space").filter(|s| is_snowflake(s)),
    })
}

fn str_or_num(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_snowflake(s: &str) -> bool {
    (15..=20).contains(&s.len()) && s.chars().all(|c| c.is_ascii_digit())
}

/// `"label": "name (1234…)"` の括弧内の id。
fn label_id(sender: &Value) -> Option<String> {
    let label = sender.get("label")?.as_str()?;
    let open = label.rfind('(')?;
    let inner = label[open + 1..].strip_suffix(')')?;
    is_snowflake(inner).then(|| inner.to_string())
}

/// Discord の発言 id から投稿時刻（ミリ秒精度）を得る。
pub fn snowflake_time(id: &str) -> Option<String> {
    let n: u64 = id.parse().ok()?;
    let ms = (n >> 22) as i64 + DISCORD_EPOCH_MS;
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).map(|t| t.to_rfc3339())
}

fn normalize_timestamp(raw: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc).to_rfc3339())
}

/// 以前の取り込みと同じセッション名の接頭辞（`discord-<agent>-<channel>`）。
pub fn session_prefix(agent_id: &str) -> String {
    format!("discord-{agent_id}-")
}

/// 既存の同じチャンネルのセッション（以前の取り込みと gateway のもの）の接頭辞。
pub const EXISTING_SESSION_PREFIX: &str = "discord-";

/// 取り込んだ行の目印（`metadata.import`）。
pub const SOURCE_TAG: &str = "openclaw";

/// core の汎用の書き込みが受け取る形へ変える。
pub fn to_archived(scan: &OpenClawScan) -> Vec<opencrab_core::import::ArchivedSpeech> {
    use opencrab_core::import::{ArchivedSpeaker, ArchivedSpeech};
    scan.messages
        .iter()
        .map(|m| ArchivedSpeech {
            place: m.channel.channel_id.clone(),
            place_name: m.channel.name.clone(),
            speaker: match &m.speaker {
                OpenClawSpeaker::User {
                    sender_id,
                    sender_name,
                    message_id,
                } => ArchivedSpeaker::Person {
                    id: sender_id.clone(),
                    name: sender_name.clone(),
                    message_ref: message_id.clone(),
                },
                OpenClawSpeaker::Agent { reply_to } => ArchivedSpeaker::Agent {
                    reply_to: reply_to.clone(),
                },
            },
            text: m.text.clone(),
            created_at: m.created_at.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests;
