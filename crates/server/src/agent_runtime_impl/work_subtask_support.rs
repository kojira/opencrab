// D-1151 test support: a real `AppState` behind the real extgate socket, a scripted LLM, and a
// gateway that answers `say` and holds `invoke` until told.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use opencrab_llm::message::{ChatRequest, ChatResponse, Choice, FinishReason, Message, Role};
use opencrab_llm::traits::{LlmProvider, ModelInfo};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

type When = Box<dyn Fn(&ChatRequest) -> bool + Send + Sync>;
type Reply = Box<dyn Fn(&ChatRequest) -> Message + Send + Sync>;

/// One scripted answer: the first rule whose `when` matches a request answers it (once).
pub(super) struct Rule {
    when: When,
    hold: Option<oneshot::Receiver<()>>,
    reply: Reply,
}

pub(super) fn rule(
    when: impl Fn(&ChatRequest) -> bool + Send + Sync + 'static,
    reply: impl Fn(&ChatRequest) -> Message + Send + Sync + 'static,
) -> Rule {
    Rule {
        when: Box::new(when),
        hold: None,
        reply: Box::new(reply),
    }
}

struct ScriptedProvider {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    rules: Arc<Mutex<Vec<Rule>>>,
}

#[async_trait]
impl LlmProvider for ScriptedProvider {
    fn name(&self) -> &str {
        "pa"
    }

    async fn available_models(&self) -> anyhow::Result<Vec<ModelInfo>> {
        Ok(vec![ModelInfo {
            id: "small".to_string(),
            name: "small".to_string(),
            context_window: 0,
            supports_function_calling: true,
            supports_vision: false,
        }])
    }

    async fn chat_completion(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.requests.lock().unwrap().push(request.clone());
        let picked = {
            let mut rules = self.rules.lock().unwrap();
            let at = rules.iter().position(|r| (r.when)(&request));
            at.map(|at| rules.remove(at))
        };
        let message = match picked {
            Some(mut rule) => {
                if let Some(hold) = rule.hold.take() {
                    let _ = hold.await;
                }
                (rule.reply)(&request)
            }
            None => Message::assistant("ok\nNO_REPLY"),
        };
        Ok(ChatResponse {
            id: "r".to_string(),
            model: request.model,
            choices: vec![Choice {
                index: 0,
                message,
                finish_reason: Some(FinishReason::Stop),
            }],
            usage: Default::default(),
            created: 0,
        })
    }
}

pub(super) fn tool_call(id: &str, name: &str, args: Value) -> Message {
    let mut message = Message::assistant("");
    message.content = None;
    message.tool_calls = Some(vec![opencrab_llm::message::ToolCall {
        id: id.to_string(),
        call_type: "function".to_string(),
        function: opencrab_llm::message::FunctionCall {
            name: name.to_string(),
            arguments: args.to_string(),
        },
    }]);
    message
}

/// The conversation history the request carries (its first user message).
pub(super) fn history(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .find(|m| m.role == Role::User)
        .and_then(|m| m.text_content())
        .unwrap_or_default()
        .to_string()
}

/// A request of a work subtask (its note follows the handed-off results).
pub(super) fn is_work(req: &ChatRequest) -> bool {
    req.messages.iter().any(|m| {
        m.text_content()
            .is_some_and(|t| t.contains("[work subtask"))
    })
}

/// The request's last non-user message is the result of tool call `id` (a work note or steer
/// may follow it).
pub(super) fn after_result(req: &ChatRequest, id: &str) -> bool {
    req.messages
        .iter()
        .rev()
        .find(|m| m.role != Role::User)
        .is_some_and(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(id))
}

/// All text the request carries.
pub(super) fn all_text(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .filter_map(|m| m.text_content())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) struct Harness {
    pub state: crate::AppState,
    pub requests: Arc<Mutex<Vec<ChatRequest>>>,
    pub frames: Arc<Mutex<Vec<Value>>>,
    /// Held `invoke` answers, released in order by [`Harness::release_invoke`].
    pub invoke_holds: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
    writer: Arc<tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>>,
    _workspace: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
}

const SLOW_OP: &str = r#"{"name":"slow_op","description":"a slow gateway operation",
 "input_schema":{"type":"object"},"output_schema":null,"callback_schema":null,
 "authorization":{"allowed_callers":["owner"]},"dispatch":"inline",
 "sub_engine":"not_exposed","sharing":"agent_bound","effect":"state_change"}"#;

/// An utterance operation (a like), answered at once.
const LIKE_OP: &str = r#"{"name":"like","description":"like a message",
 "input_schema":{"type":"object","properties":{"target":{"type":"string"}}},
 "output_schema":null,"callback_schema":null,
 "authorization":{"allowed_callers":["co_agent","guest","owner","trusted"]},
 "dispatch":"utterance","sub_engine":"not_exposed","sharing":"conversation_bound",
 "effect":"utterance"}"#;

impl Harness {
    pub(super) async fn start(rules: Vec<Rule>) -> Self {
        let state = crate::test_app_state();
        let workspace = tempfile::tempdir().unwrap();
        let template = workspace.path().join("{agent_id}");
        state.config.update(|c| {
            c.agent.workspace_path = template.to_string_lossy().to_string();
            c.tools.enabled = true;
            c.tools.shell = Some(opencrab_actions::tools::ShellToolConfig {
                enabled: true,
                ..Default::default()
            });
        });
        std::fs::create_dir_all(workspace.path().join("a1")).unwrap();
        std::fs::write(workspace.path().join("a1/notes.txt"), "NOTE-BODY\n").unwrap();
        {
            let conn = state.db.lock().unwrap();
            opencrab_db::queries::upsert_model_pricing(
                &conn,
                &opencrab_db::queries::ModelPricingRow {
                    provider: "pa".to_string(),
                    model: "small".to_string(),
                    input_price_per_1m: 0.0,
                    output_price_per_1m: 0.0,
                    context_window: Some(200_000),
                    max_output_tokens: Some(4_000),
                    cached_input_price_per_1m: None,
                    cache_write_price_per_1m: None,
                },
            )
            .unwrap();
            opencrab_db::queries::upsert_agent(
                &conn,
                &opencrab_db::queries::AgentRow {
                    agent_id: "a1".to_string(),
                    name: "Kani".to_string(),
                    job_title: None,
                    organization: None,
                    image_url: None,
                    persona_name: "kani".to_string(),
                    personality: None,
                    instructions: String::new(),
                    model: Some("pa:small".to_string()),
                    reasoning_effort: None,
                    web_search: None,
                    metadata_json: None,
                },
            )
            .unwrap();
            opencrab_db::queries::add_agent_allowed_command(&conn, "a1", "printenv", "test")
                .unwrap();
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let rules = Arc::new(Mutex::new(rules));
        let mut router = opencrab_llm::router::LlmRouter::new();
        router.add_provider(Arc::new(ScriptedProvider {
            requests: requests.clone(),
            rules,
        }));
        state.llm_router.swap(router);

        let sock_dir = tempfile::tempdir().unwrap();
        let sock = sock_dir.path().join("gate.sock");
        let gate = Arc::new(opencrab_extgate::ExtgateState::new(state.db.clone()));
        let (listen, runtime, path) = (gate, state.clone(), sock.clone());
        tokio::spawn(async move {
            let _ = opencrab_extgate::serve_uds(listen, runtime, path).await;
        });
        for _ in 0..200 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let (read, write_half) = stream.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(write_half));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let invoke_holds: Arc<Mutex<Vec<oneshot::Sender<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let h = Self {
            state,
            requests,
            frames: frames.clone(),
            invoke_holds: invoke_holds.clone(),
            writer: writer.clone(),
            _workspace: workspace,
            _sock_dir: sock_dir,
        };
        let (gate_writer, gate_frames) = (writer.clone(), frames.clone());
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: Value = serde_json::from_str(&line).unwrap();
                gate_frames.lock().unwrap().push(frame.clone());
                let id = frame["id"].clone();
                match frame["m"].as_str() {
                    Some("say") => write(&gate_writer, &json!({"id": id, "m": "ok"})).await,
                    Some("invoke") if frame["effect"] == "utterance" => {
                        write(&gate_writer, &json!({"id": id, "m": "ok"})).await
                    }
                    Some("invoke") => {
                        let (tx, rx) = oneshot::channel::<()>();
                        invoke_holds.lock().unwrap().push(tx);
                        let w = gate_writer.clone();
                        tokio::spawn(async move {
                            let _ = rx.await;
                            let ok = json!({"id": id, "m": "ok", "result": {"done": true}});
                            write(&w, &ok).await;
                        });
                    }
                    _ => {}
                }
            }
        });
        let ops: Value = serde_json::from_str(&format!("[{LIKE_OP},{SLOW_OP}]")).unwrap();
        h.send(json!({
            "id": "h1", "m": "hello", "protocol": 3, "operation_protocol": 1,
            "final_delivery": "automatic", "operations": ops,
            "instance_id": uuid::Uuid::new_v4().to_string(), "agent_id": "a1",
        }))
        .await;
        h.wait("hello ok", || {
            h.frames_where(|f| f["id"] == "h1").len() == 1
        })
        .await;
        h
    }

    pub(super) async fn send(&self, frame: Value) {
        write(&self.writer, &frame).await;
    }

    /// A said from `author` (`owner` true → the owner).
    pub(super) async fn said(&self, origin: &str, author: &str, owner: bool, text: &str) {
        let role = if owner { "owner" } else { "agent" };
        self.send(json!({
            "id": format!("said-{origin}"), "m": "said", "session": "chan-1",
            "origin": origin, "author_id": author, "text": text, "attachments": [],
            "caller": {"role": role},
        }))
        .await;
    }

    pub(super) fn frames_where(&self, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| pred(f))
            .cloned()
            .collect()
    }

    /// Texts of every `say` the gateway received, in order.
    pub(super) fn says(&self) -> Vec<String> {
        self.frames_where(|f| f["m"] == "say")
            .iter()
            .map(|f| f["payload"]["text"].as_str().unwrap_or("").to_string())
            .collect()
    }

    pub(super) fn requests_where(&self, pred: impl Fn(&ChatRequest) -> bool) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| pred(r))
            .cloned()
            .collect()
    }

    pub(super) async fn wait(&self, what: &str, cond: impl Fn() -> bool) {
        for _ in 0..1000 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}; says={:?}", self.says());
    }

    /// Releases the oldest held `invoke` answer.
    pub(super) fn release_invoke(&self) {
        let tx = self.invoke_holds.lock().unwrap().remove(0);
        let _ = tx.send(());
    }

    /// The main session (the one the owner's said landed in).
    pub(super) fn main_session(&self) -> String {
        let conn = self.state.db.lock().unwrap();
        conn.query_row(
            "SELECT session_id FROM memory_sessions WHERE content LIKE '%OWNER-ASK%' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    pub(super) fn rows(&self, session_id: &str) -> Vec<opencrab_db::queries::SessionLogRow> {
        let conn = self.state.db.lock().unwrap();
        opencrab_db::queries::list_session_logs_by_session(&conn, session_id).unwrap()
    }

    /// Main-session rows as `type:detail` (`speech:<text>`, `system:<type>`, `tool_call`, …).
    pub(super) fn row_labels(&self, session_id: &str) -> Vec<String> {
        self.rows(session_id)
            .into_iter()
            .map(|row| match row.log_type.as_str() {
                "speech" => format!("speech:{}", row.content),
                "system" => {
                    let v: Value = serde_json::from_str(&row.content).unwrap_or(Value::Null);
                    format!("system:{}", v["type"].as_str().unwrap_or("?"))
                }
                other => other.to_string(),
            })
            .collect()
    }

    /// The `(tool_name, is_error, content)` of each tool result row of `session_id`.
    pub(super) fn tool_results(&self, session_id: &str) -> Vec<(String, bool, String)> {
        self.rows(session_id)
            .into_iter()
            .filter(|row| row.log_type == "tool_result")
            .map(|row| {
                let meta: Value =
                    serde_json::from_str(row.metadata_json.as_deref().unwrap_or("{}")).unwrap();
                (
                    meta["tool_name"].as_str().unwrap_or("").to_string(),
                    meta["is_error"].as_bool().unwrap_or(true),
                    row.content,
                )
            })
            .collect()
    }

    /// The sub-sessions of work subtasks, in start order.
    pub(super) fn sub_sessions(&self, main: &str) -> Vec<String> {
        self.rows(main)
            .into_iter()
            .filter(|row| row.log_type == "system")
            .filter_map(|row| {
                let v: Value = serde_json::from_str(&row.content).ok()?;
                (v["type"] == "subtask_spawned")
                    .then(|| v["session_id"].as_str().map(str::to_string))?
            })
            .collect()
    }

    pub(super) fn running(&self, main: &str) -> usize {
        self.state.subtask_registries.registry_for(main).len()
    }
}

async fn write(writer: &tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>, frame: &Value) {
    let mut buf = serde_json::to_vec(frame).unwrap();
    buf.push(b'\n');
    writer.lock().await.write_all(&buf).await.unwrap();
}
