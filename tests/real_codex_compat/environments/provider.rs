use super::super::*;
use super::MODEL;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

pub(super) struct Exchange {
    pub item: Value,
    pub expected_input: Option<String>,
}

pub(super) struct Provider {
    queue: Arc<Mutex<VecDeque<Exchange>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Provider {
    pub async fn start(paths: &TestPaths) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        fs::write(
            paths.codex_home.join("config.toml"),
            format!(
                "model_provider = 'environment-proof'\nmodel = '{MODEL}'\n\
            review_model = '{MODEL}'\napproval_policy = 'never'\n\
            sandbox_mode = 'danger-full-access'\nweb_search = 'disabled'\n\
            check_for_update_on_startup = false\nmodel_auto_compact_token_limit = 1000000\n\
            [features]\nunified_exec = true\nshell_snapshot = false\n\
            multi_environment_mcp = false\nremote_plugin = false\n\
            [shell_environment_policy]\ninherit = 'all'\n\
            [model_providers.environment-proof]\nname = 'Isolated environment proof'\n\
            base_url = 'http://{address}/v1'\nwire_api = 'responses'\n\
            requires_openai_auth = false\nsupports_websockets = false\n"
            ),
        )?;
        let queue = Arc::new(Mutex::new(VecDeque::<Exchange>::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let exchanges = queue.clone();
        let observations = requests.clone();
        // A moved conversation can use a second provider after restart.
        let instance = uuid::Uuid::new_v4().simple();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await?;
                let mut stream = BufReader::new(stream);
                let request = timeout(Duration::from_secs(10), read_request(&mut stream)).await??;
                let exchange = exchanges
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("unexpected inference request (no scripted reply queued)")?;
                if let Some(expected) = exchange.expected_input {
                    let output = last_output(&request)?;
                    ensure!(
                        output.to_string().contains(&expected),
                        "tool returned unexpected output: expected {expected:?}, received {output}"
                    );
                }
                observations.lock().unwrap().push(request);
                let sequence = observations.lock().unwrap().len();
                write_response(stream, exchange.item, &format!("{instance}-{sequence}")).await?;
            }
        });
        Ok(Self {
            queue,
            requests,
            task,
        })
    }

    pub fn push(&self, item: Value, expected_input: Option<String>) {
        self.queue.lock().unwrap().push_back(Exchange {
            item,
            expected_input,
        });
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    #[cfg(target_os = "linux")]
    pub fn assert_first_request_messages(&self, expected: &[(&str, &str)]) -> Result<()> {
        let requests = self.requests.lock().unwrap();
        let input = requests
            .first()
            .and_then(|request| request["input"].as_array())
            .context("fixture received no model input")?;
        for (role, text) in expected {
            ensure!(
                input.iter().any(|item| {
                    item["type"] == "message"
                        && item["role"] == *role
                        && item["content"]
                            .as_array()
                            .is_some_and(|parts| parts.iter().any(|part| part["text"] == *text))
                }),
                "first request is missing historical {role} message {text:?}"
            );
        }
        Ok(())
    }

    pub async fn watch<T>(
        &mut self,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            result = future => result,
            result = &mut self.task => {
                result??;
                bail!("environment provider unexpectedly stopped");
            }
        }
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            self.queue.lock().unwrap().is_empty(),
            "scripted provider replies were not consumed"
        );
        ensure!(
            !self.task.is_finished(),
            "scripted provider stopped unexpectedly"
        );
        Ok(())
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> Result<Value> {
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    ensure!(
        line.starts_with("POST /v1/responses "),
        "unexpected provider endpoint"
    );
    let mut length = None;
    let mut header_bytes = line.len();
    loop {
        line.clear();
        ensure!(
            stream.read_line(&mut line).await? != 0,
            "truncated HTTP request"
        );
        header_bytes += line.len();
        ensure!(header_bytes < 16384, "oversized HTTP headers");
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.context("missing request length")?;
    ensure!(length < 2 * 1024 * 1024, "oversized provider request");
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    let body: Value = serde_json::from_slice(&body)?;
    ensure!(body["model"] == MODEL, "unexpected fixture model");
    Ok(body)
}

fn last_output(request: &Value) -> Result<&Value> {
    request["input"]
        .as_array()
        .context("provider request has no input")?
        .iter()
        .rev()
        .find(|item| {
            matches!(
                item["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            )
        })
        .context("provider request has no tool result")
}

async fn write_response(
    mut stream: BufReader<TcpStream>,
    mut item: Value,
    sequence: &str,
) -> Result<()> {
    item["id"] = json!(format!("env-item-{sequence}"));
    if item.get("call_id").is_some() {
        item["call_id"] = json!(format!("env-call-{sequence}"));
    }
    let response = format!("env-response-{sequence}");
    let events = [
        json!({"type": "response.created", "response": {"id": response, "status": "in_progress", "output": []}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": response, "status": "completed", "output": [item],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
    ];
    let body = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    stream.get_mut().write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
    ).as_bytes()).await?;
    stream.get_mut().shutdown().await?;
    Ok(())
}

pub(super) fn text(message: &str) -> Value {
    json!({"type": "message", "id": "env-message", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": message, "annotations": []}]})
}

pub(super) fn command(command: &str) -> Value {
    command_with_yield(command, 10000)
}

pub(super) fn command_with_yield(command: &str, yield_time_ms: u64) -> Value {
    json!({"type": "function_call", "id": "env-command", "call_id": "env-command-call",
        "name": "exec_command", "arguments": json!({"cmd": command, "yield_time_ms": yield_time_ms}).to_string(), "status": "completed"})
}

#[test]
fn tool_checks_use_the_latest_result_not_arguments_or_previous_success() -> Result<()> {
    let request = json!({"input": [
        {"type": "function_call_output", "output": "actor:executor-a"},
        {"type": "custom_tool_call", "input": "actor:executor-a"},
        {"type": "custom_tool_call_output", "output": "unsupported tool"},
    ]});
    ensure!(last_output(&request)?["output"] == "unsupported tool");
    Ok(())
}

#[test]
fn missing_tool_results_cannot_pass_from_matching_call_arguments() {
    let request = json!({"input": [{"type": "function_call", "arguments": "actor:executor-a"}]});
    assert!(last_output(&request).is_err());
}
